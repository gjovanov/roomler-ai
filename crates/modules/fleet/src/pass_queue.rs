// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 — the passes an access end runs at a change: **at most one per key
//! at a time on this pod, and none lost**. It is the network module's
//! `RefanQueue` (`crates/modules/network/src/membership.rs`) for a key of any
//! kind. It lives in fleet, which the remote module is built on, so fleet's
//! pass over Fleet RPC calls and the remote module's pass over sessions use
//! the one queue (the remote module re-exports it).
//!
//! The first request for a key starts a worker for it. The worker waits the
//! delay, clears the key's "one more pass" flag and runs the pass. A request
//! that arrives while the worker waits or runs only sets the flag, so any
//! number of requests during a pass cost one more pass after it. The flag is
//! cleared BEFORE the pass reads anything, so every request is followed by a
//! pass that started after it. The worker leaves only when a pass ends with
//! the flag unset, and it removes the key's mark under the same lock as that
//! check, so a request after that point starts a new worker.
//!
//! ⚠️ The mutex is held for one map operation at a time, never across an
//! await. A worker that panics or is cancelled clears its key's mark in a drop
//! guard ([`WorkerMark`]), so the next request starts a new worker instead of
//! finding the key stuck behind a dead one.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// How long a change waits before its pass starts: the network module's
/// re-fan waits as long, so a burst of changes joins one pass.
pub const PASS_DELAY: Duration = Duration::from_millis(750);

/// The passes asked for per key: at most one at a time, and none lost.
#[derive(Clone)]
pub struct PassQueue<K> {
    /// key → "one more pass is owed". A key is present while its worker lives.
    keys: Arc<Mutex<HashMap<K, bool>>>,
    delay: Duration,
}

impl<K> PassQueue<K>
where
    K: Eq + Hash + Clone + Send + 'static,
{
    pub fn new(delay: Duration) -> Self {
        Self {
            keys: Arc::default(),
            delay,
        }
    }

    fn keys(&self) -> MutexGuard<'_, HashMap<K, bool>> {
        self.keys.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ask for a run of `pass` for `key`; returns at once. The pass starts
    /// after the delay, and never while another pass for `key` runs.
    pub fn request<F, Fut>(&self, key: K, pass: F)
    where
        F: Fn(K) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        {
            let mut keys = self.keys();
            if let Some(owed) = keys.get_mut(&key) {
                *owed = true;
                return;
            }
            keys.insert(key.clone(), false);
        }
        let queue = self.clone();
        tokio::spawn(async move {
            let mut mark = WorkerMark {
                keys: queue.keys.clone(),
                key: key.clone(),
                left: false,
            };
            loop {
                tokio::time::sleep(queue.delay).await;
                queue.keys().insert(key.clone(), false);
                pass(key.clone()).await;
                let again = {
                    let mut keys = queue.keys();
                    let owed = keys.get(&key).copied().unwrap_or(false);
                    if !owed {
                        keys.remove(&key);
                    }
                    owed
                };
                if !again {
                    mark.left = true;
                    return;
                }
            }
        });
    }

    /// Whether `key` has a worker (waiting or running).
    #[cfg(test)]
    fn busy(&self, key: &K) -> bool {
        self.keys().contains_key(key)
    }
}

/// Removes a key's mark when its worker ends without leaving itself (a pass
/// that panicked, or a task the runtime dropped): the next request for the
/// key then starts a new worker.
struct WorkerMark<K: Eq + Hash> {
    keys: Arc<Mutex<HashMap<K, bool>>>,
    key: K,
    /// Set by the worker when it removed its own mark.
    left: bool,
}

impl<K: Eq + Hash> Drop for WorkerMark<K> {
    fn drop(&mut self) {
        if !self.left {
            self.keys
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    //! [`PassQueue`] with a probe pass: it counts its runs and the most that
    //! ran at once, and can be held until released. The cells of the network
    //! module's `RefanQueue`, and the two FR-163's review asks for.

    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bson::oid::ObjectId;
    use tokio::sync::watch;

    use super::*;

    type Run = Pin<Box<dyn Future<Output = ()> + Send>>;

    #[derive(Clone)]
    struct Probe {
        runs: Arc<AtomicUsize>,
        running: Arc<AtomicUsize>,
        most_at_once: Arc<AtomicUsize>,
        /// A pass waits here until this reads `true`.
        gate: Arc<watch::Sender<bool>>,
    }

    impl Probe {
        fn new(open: bool) -> Self {
            Self {
                runs: Arc::default(),
                running: Arc::default(),
                most_at_once: Arc::default(),
                gate: Arc::new(watch::channel(open).0),
            }
        }

        fn open(&self) {
            self.gate.send_replace(true);
        }

        fn runs(&self) -> usize {
            self.runs.load(Ordering::SeqCst)
        }

        fn pass<K>(&self) -> impl Fn(K) -> Run + Send + 'static {
            let p = self.clone();
            move |_key| {
                let p = p.clone();
                Box::pin(async move {
                    p.runs.fetch_add(1, Ordering::SeqCst);
                    let now = p.running.fetch_add(1, Ordering::SeqCst) + 1;
                    p.most_at_once.fetch_max(now, Ordering::SeqCst);
                    let mut gate = p.gate.subscribe();
                    let _ = gate.wait_for(|open| *open).await;
                    p.running.fetch_sub(1, Ordering::SeqCst);
                })
            }
        }
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for: {what}");
    }

    /// FR-163's review: a change that lands during a pass gets exactly one
    /// more pass after it, and two passes for one key never overlap.
    #[tokio::test]
    async fn a_change_during_a_pass_gets_exactly_one_more() {
        let queue = PassQueue::new(Duration::from_millis(5));
        let org = ObjectId::new();
        let probe = Probe::new(false);
        queue.request(org, probe.pass());
        until("the first pass starts", || probe.runs() == 1).await;
        queue.request(org, probe.pass());
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(probe.runs(), 1, "no second pass while the first is held");
        probe.open();
        until("the org is idle", || !queue.busy(&org)).await;
        assert_eq!(probe.runs(), 2, "a change during a pass costs one more");
        assert_eq!(probe.most_at_once.load(Ordering::SeqCst), 1);
    }

    /// FR-163's review: a burst of N changes to one key, some during the
    /// wait and the rest during the pass, runs at most two passes. The key
    /// is the one a pod's bus request is queued under: org, person, cause.
    #[tokio::test]
    async fn a_burst_of_changes_to_one_key_runs_at_most_two_passes() {
        let queue = PassQueue::new(Duration::from_millis(50));
        let key = (ObjectId::new(), Some(ObjectId::new()), 1u8);
        let probe = Probe::new(false);
        for _ in 0..25 {
            queue.request(key, probe.pass());
        }
        until("the first pass starts", || probe.runs() == 1).await;
        for _ in 0..25 {
            queue.request(key, probe.pass());
        }
        probe.open();
        until("the key is idle", || !queue.busy(&key)).await;
        assert_eq!(probe.runs(), 2, "fifty changes cost two passes");
        assert_eq!(probe.most_at_once.load(Ordering::SeqCst), 1);
    }

    /// Changes that arrive during the wait join the pass it starts.
    #[tokio::test]
    async fn changes_during_the_wait_join_one_pass() {
        let queue = PassQueue::new(Duration::from_millis(50));
        let org = ObjectId::new();
        let probe = Probe::new(true);
        for _ in 0..20 {
            queue.request(org, probe.pass());
        }
        until("the org is idle", || !queue.busy(&org)).await;
        assert_eq!(probe.runs(), 1);
    }

    /// A change after the worker left starts a new one: nothing is missed.
    #[tokio::test]
    async fn a_change_after_a_pass_ended_starts_a_new_pass() {
        let queue = PassQueue::new(Duration::from_millis(5));
        let org = ObjectId::new();
        let probe = Probe::new(true);
        queue.request(org, probe.pass());
        until("the first pass ends", || !queue.busy(&org)).await;
        queue.request(org, probe.pass());
        until("the second pass ends", || !queue.busy(&org)).await;
        assert_eq!(probe.runs(), 2);
    }

    /// Two keys do not wait for each other.
    #[tokio::test]
    async fn two_keys_run_side_by_side() {
        let queue = PassQueue::new(Duration::from_millis(5));
        let (a, b) = (ObjectId::new(), ObjectId::new());
        let held = Probe::new(false);
        let free = Probe::new(true);
        queue.request(a, held.pass());
        until("key a's pass starts", || held.runs() == 1).await;
        queue.request(b, free.pass());
        until("key b's pass ends", || !queue.busy(&b)).await;
        assert_eq!(free.runs(), 1, "key b ran while key a's pass was held");
        assert!(queue.busy(&a));
        held.open();
        until("key a is idle", || !queue.busy(&a)).await;
    }

    fn a_pass_that_panics() {
        panic!("a pass that panics (expected in this test)");
    }

    /// A pass that panics does not leave the key stuck: the next change runs.
    #[tokio::test]
    async fn a_pass_that_panics_leaves_the_key_free() {
        let queue = PassQueue::new(Duration::from_millis(5));
        let org = ObjectId::new();
        queue.request(org, |_org| -> Run {
            Box::pin(async { a_pass_that_panics() })
        });
        until("the panicked worker clears its mark", || !queue.busy(&org)).await;
        let probe = Probe::new(true);
        queue.request(org, probe.pass());
        until("the org is idle", || !queue.busy(&org)).await;
        assert_eq!(probe.runs(), 1);
    }
}
