// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-155 P3b (D2) — every write root's daemon makes to its config takes the
//! one-row lock ([`super::ONE_ROW_LOCK`]) first, then the daemon's config
//! write lock (`config::WriteLock`), and lets go of them in the other order.
//! While a conversion or a `--revert` holds the one-row lock, nothing the
//! daemon writes reaches root's file: each writer waits, defers or refuses by
//! its own rule (`docs/fr/FR-155-one-row-new-credentials.md`, "The one-row
//! lock").
//!
//! A [`Gate`] is made once a run. Only the writers' entry points take a
//! [`WritePermit`] from it; every function that writes is handed one and never
//! takes again, since `flock` belongs to an open file description and a second
//! take in the same process is refused like any other.
//!
//! | Where | The gate |
//! |---|---|
//! | root's daemon on a Mac, `ROOMLERD_ONE_ROW_WRITE_LOCK` on (the default) | the one-row lock, tried without waiting at each try |
//! | the switch at `0`, a person's daemon, a GUI worker, Linux, Windows | off: every take gives a permit at once and opens nothing |
//! | a lock file that cannot be used (not "held") | the permit without the lock, one warning a run: no conversion or revert can take that file either |

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use roomler_node_core::http::Bound;

use super::{ONE_ROW_LOCK, WritePermit};

/// The start's writes (W1-W9) and their settle.
pub mod start;

/// The kill switch's name after the `ROOMLERD_` prefix, read once at start:
/// at `0` every write takes the config write lock alone, as before P3b.
pub const SWITCH: &str = "ONE_ROW_WRITE_LOCK";
/// How often a deferred write tries the lock again (the renewal's save, the
/// start's saves, the clean-run promotion, a waiting key order or push).
pub const RETRY_EVERY: Duration = Duration::from_secs(5);
/// How long a local change (a LocalAPI writer) waits for the lock before it
/// is refused with nothing changed.
pub const INTERACTIVE_WITHIN: Duration = Duration::from_secs(10);
/// Between two tries of a local change's wait.
pub const INTERACTIVE_EVERY: Duration = Duration::from_millis(100);
/// How long a pushed join waits for the lock before its exchange: well inside
/// the enrollment token's 600 s.
pub const JOIN_WITHIN: Duration = Duration::from_secs(300);
/// Between two tries of a join's wait.
pub const JOIN_EVERY: Duration = Duration::from_secs(1);
/// The bound on a pushed join's exchange while it holds the lock: 30 s for
/// the request, and 15 s for its connect phase. The request's own bound
/// (#4865), so the join's words can tell a request that was sent, whose token
/// the server may have used, from one that never was.
pub const JOIN_EXCHANGE: Bound = Bound::new(Duration::from_secs(30), Duration::from_secs(15));

/// What one try of the lock found.
pub enum Tried {
    /// Taken: the lock as it is held, let go as this drops.
    Taken(Box<dyn Send + Sync>),
    /// Held by another open of it, in this process or another.
    Held,
    /// The lock file could not be opened or checked; why.
    Unusable(String),
}

/// The one-row lock, tried once without waiting (`LOCK_NB`). The Mac's
/// `flock` is the production one; a test passes its own.
pub trait Lock: Send + Sync {
    fn try_once(&self) -> Tried;
}

/// Another run holds the one-row lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held;

/// Takes the one-row lock for root's daemon's config writes. Cloned into
/// each writer; one per run, so its warning is said once a run.
#[derive(Clone, Default)]
pub struct Gate {
    lock: Option<Arc<dyn Lock>>,
    warned: Arc<AtomicBool>,
}

/// Hand-written: whether the gate takes a lock, and nothing it holds.
impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gate").field("on", &self.is_on()).finish()
    }
}

impl Gate {
    /// No lock: every take gives a permit at once and opens nothing.
    pub fn off() -> Self {
        Self::default()
    }

    /// The gate of a run: the one-row lock only for root's daemon on a Mac
    /// with the switch on. `switch` is read once, here, and only for root's
    /// daemon on a Mac.
    pub fn new(
        root_daemon_on_a_mac: bool,
        switch: impl FnOnce() -> bool,
        lock: Arc<dyn Lock>,
    ) -> Self {
        if root_daemon_on_a_mac && switch() {
            Self {
                lock: Some(lock),
                warned: Arc::default(),
            }
        } else {
            Self::off()
        }
    }

    /// The gate of root's daemon, with `ROOMLERD_ONE_ROW_WRITE_LOCK` read
    /// once, here. Off a Mac it is off whatever the inputs.
    pub fn for_root_daemon(root_daemon_on_a_mac: bool) -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::new(
                root_daemon_on_a_mac,
                || tunnel_core::env::flag(SWITCH, true),
                Arc::new(super::OneRowFlock),
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = root_daemon_on_a_mac;
            Self::off()
        }
    }

    /// Whether a take tries the one-row lock.
    pub fn is_on(&self) -> bool {
        self.lock.is_some()
    }

    /// One try, without waiting.
    pub fn try_take(&self) -> Result<WritePermit, Held> {
        let Some(lock) = &self.lock else {
            return Ok(WritePermit::unlocked());
        };
        match lock.try_once() {
            Tried::Taken(held) => Ok(WritePermit { _held: held }),
            Tried::Held => Err(Held),
            Tried::Unusable(why) => {
                // Fails open: a lock file that fails the open's checks fails
                // them for a conversion and a revert too. Said once a run.
                if !self.warned.swap(true, Ordering::SeqCst) {
                    tracing::warn!(
                        lock = ONE_ROW_LOCK,
                        error = %why,
                        "FR-155 P3b: the one-row lock cannot be used; this run's writes to \
                         root's config take the config write lock alone"
                    );
                }
                Ok(WritePermit::unlocked())
            }
        }
    }

    /// Tries every `every` for `bound` at most; `Err` once `bound` has passed,
    /// or as soon as `shutdown` turns true.
    pub async fn take_within(
        &self,
        bound: Duration,
        every: Duration,
        shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Result<WritePermit, Held> {
        let mut shutdown = shutdown;
        let start = tokio::time::Instant::now();
        loop {
            if shutdown.as_ref().is_some_and(|stop| *stop.borrow()) {
                return Err(Held);
            }
            if let Ok(permit) = self.try_take() {
                return Ok(permit);
            }
            // Never `start + bound`: a wait with no end passes `Duration::MAX`.
            let waited = start.elapsed();
            if waited >= bound {
                return Err(Held);
            }
            let pause = every.min(bound - waited);
            match shutdown.as_mut() {
                Some(stop) => {
                    tokio::select! {
                        _ = tokio::time::sleep(pause) => {}
                        changed = stop.changed() => {
                            // A stop, or no daemon left to send one.
                            if changed.is_err() || *stop.borrow() {
                                return Err(Held);
                            }
                        }
                    }
                }
                None => tokio::time::sleep(pause).await,
            }
        }
    }

    /// [`Gate::take_within`] on a thread of its own, for a writer that is not
    /// on the runtime (`run_end`'s mark).
    pub fn take_within_blocking(
        &self,
        bound: Duration,
        every: Duration,
    ) -> Result<WritePermit, Held> {
        let start = std::time::Instant::now();
        loop {
            if let Ok(permit) = self.try_take() {
                return Ok(permit);
            }
            let waited = start.elapsed();
            if waited >= bound {
                return Err(Held);
            }
            std::thread::sleep(every.min(bound - waited));
        }
    }
}

/// The ticks of a deferred write's tries: the first [`RETRY_EVERY`] from now,
/// and none bunched up after a stall.
pub fn retry_interval() -> tokio::time::Interval {
    let mut every =
        tokio::time::interval_at(tokio::time::Instant::now() + RETRY_EVERY, RETRY_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    every
}

/// An order kept while another run holds the one-row lock (a key order): its
/// id, the newest in place of an older one, until the lock is free. Every
/// clone is the same loop's.
#[derive(Clone, Default, Debug)]
pub struct Kept(Arc<std::sync::Mutex<Option<String>>>);

impl Kept {
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keep `id` until the lock is free, in place of any order kept before.
    pub fn keep(&self, id: &str) {
        *self.slot() = Some(id.to_string());
    }

    /// The kept order's id.
    pub fn kept(&self) -> Option<String> {
        self.slot().clone()
    }

    /// An order was taken up with the lock in hand (carried out or
    /// answered), or handed to the live-work look: the server delivers only
    /// its current order, so whatever was kept before is kept no longer.
    pub fn clear(&self) {
        *self.slot() = None;
    }
}

/// The line a local change is refused with while the lock is held elsewhere.
/// `not_done` says what did not happen, as "the device's name was not
/// changed" or "the external-access password was not cleared".
pub fn refused_line(not_done: &str) -> String {
    format!(
        "{not_done}: {ONE_ROW_LOCK} is held by a `roomlerd one-row` run or its `--revert`, by a \
         root `roomlerd` verb, or by another write of root's daemon; waited {} s for it. Nothing \
         has changed: run this again once it is free",
        INTERACTIVE_WITHIN.as_secs()
    )
}

/// Stand-ins for the cells: a lock that can be held elsewhere or be
/// unusable, and counts its opens.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::{Lock, Tried};

    /// One event of a [`FakeLock`]'s, in order: `take`, `held`, `unusable`,
    /// `let go`.
    #[derive(Debug, Default)]
    pub(crate) struct FakeLock {
        /// Another run holds it.
        pub(crate) elsewhere: AtomicBool,
        /// Each try's open.
        pub(crate) opens: AtomicUsize,
        /// Permits of this process alive: a second take is refused, as a
        /// second open's `flock` is.
        pub(crate) alive: Arc<AtomicUsize>,
        /// `Some(why)`: the file cannot be used.
        pub(crate) unusable: Mutex<Option<String>>,
        /// Every event, in order, shared with a writer's own log.
        pub(crate) log: Arc<Mutex<Vec<String>>>,
    }

    struct Release {
        alive: Arc<AtomicUsize>,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Drop for Release {
        fn drop(&mut self) {
            self.alive.fetch_sub(1, Ordering::SeqCst);
            self.log.lock().unwrap().push("let go".into());
        }
    }

    impl FakeLock {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        /// Held by another run from now on (or let go of, with `false`).
        pub(crate) fn hold_elsewhere(&self, held: bool) {
            self.elsewhere.store(held, Ordering::SeqCst);
        }

        pub(crate) fn opens(&self) -> usize {
            self.opens.load(Ordering::SeqCst)
        }

        pub(crate) fn events(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    impl Lock for FakeLock {
        fn try_once(&self) -> Tried {
            self.opens.fetch_add(1, Ordering::SeqCst);
            if let Some(why) = self.unusable.lock().unwrap().clone() {
                self.log.lock().unwrap().push("unusable".into());
                return Tried::Unusable(why);
            }
            if self.elsewhere.load(Ordering::SeqCst) || self.alive.load(Ordering::SeqCst) > 0 {
                self.log.lock().unwrap().push("held".into());
                return Tried::Held;
            }
            self.alive.fetch_add(1, Ordering::SeqCst);
            self.log.lock().unwrap().push("take".into());
            Tried::Taken(Box::new(Release {
                alive: self.alive.clone(),
                log: self.log.clone(),
            }))
        }
    }

    /// The gate of root's daemon on a Mac with the switch on, over `lock`.
    pub(crate) fn gate(lock: &Arc<FakeLock>) -> super::Gate {
        super::Gate::new(true, || true, lock.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::testing::{FakeLock, gate};
    use super::*;

    /// M70 — off a Mac's root daemon, or with the switch at 0, a take opens
    /// nothing and gives a permit at once; on it, the lock is tried.
    #[test]
    fn off_a_macs_root_daemon_no_write_takes_the_lock() {
        let lock = FakeLock::new();
        lock.hold_elsewhere(true);
        for (root_daemon_on_a_mac, switch_on) in [(false, true), (false, false), (true, false)] {
            let off = Gate::new(root_daemon_on_a_mac, || switch_on, lock.clone());
            assert!(!off.is_on());
            assert!(off.try_take().is_ok(), "{root_daemon_on_a_mac} {switch_on}");
        }
        assert_eq!(lock.opens(), 0, "an off gate opens nothing");
        #[cfg(not(target_os = "macos"))]
        assert!(
            !Gate::for_root_daemon(true).is_on(),
            "off a Mac the gate is off whatever the inputs"
        );
        let on = gate(&lock);
        assert!(on.is_on());
        assert_eq!(
            on.try_take().err(),
            Some(Held),
            "on: the lock held elsewhere is held"
        );
        assert_eq!(lock.opens(), 1);
    }

    /// M72 — the kill switch `ROOMLERD_ONE_ROW_WRITE_LOCK`: read once, as
    /// the run's gate is made, and only on root's daemon on a Mac. At 0,
    /// every write's take gives its permit at once while another run holds
    /// the lock, so the write goes on under the config write lock alone, as
    /// before P3b; at 1, the same take finds the lock held.
    #[test]
    fn the_switch_off_writes_under_the_config_lock_alone() {
        use std::sync::atomic::AtomicUsize;
        let lock = FakeLock::new();
        lock.hold_elsewhere(true);
        let reads = AtomicUsize::new(0);
        let read = |at: bool| {
            reads.fetch_add(1, Ordering::SeqCst);
            at
        };
        let off = Gate::new(true, || read(false), lock.clone());
        for _ in 0..3 {
            assert!(off.try_take().is_ok(), "at 0: the write goes on");
        }
        assert_eq!(lock.opens(), 0, "at 0: the lock is not tried");
        let on = Gate::new(true, || read(true), lock.clone());
        assert_eq!(on.try_take().err(), Some(Held), "at 1: held is held");
        assert_eq!(on.try_take().err(), Some(Held));
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "read once a gate, never a take"
        );
        let _ = Gate::new(false, || read(true), lock.clone());
        assert_eq!(
            reads.load(Ordering::SeqCst),
            2,
            "not read off a Mac's root daemon"
        );
    }

    /// The lock held elsewhere refuses a take; free, a take holds it until
    /// its permit drops, and a second take in this process is refused
    /// meanwhile, as a second open's `flock` is.
    #[test]
    fn a_take_holds_the_lock_until_its_permit_drops() {
        let lock = FakeLock::new();
        let on = gate(&lock);
        lock.hold_elsewhere(true);
        assert_eq!(on.try_take().err(), Some(Held));
        lock.hold_elsewhere(false);
        let permit = on.try_take().expect("free");
        assert_eq!(
            on.try_take().err(),
            Some(Held),
            "a second take in the same process"
        );
        drop(permit);
        assert!(on.try_take().is_ok());
        assert_eq!(
            lock.events(),
            ["held", "take", "held", "let go", "take", "let go"]
        );
    }

    /// An unusable lock file fails open, with one warning a run: every take
    /// gives a permit without the lock, and the gate keeps trying.
    #[test]
    fn an_unusable_lock_file_fails_open_with_one_warning_a_run() {
        let lock = FakeLock::new();
        *lock.unusable.lock().unwrap() = Some("a FIFO at the path".into());
        let on = gate(&lock);
        assert!(on.try_take().is_ok());
        assert!(on.try_take().is_ok());
        assert_eq!(lock.opens(), 2, "each take tries the file");
        assert!(
            on.warned.load(Ordering::SeqCst),
            "the run's one warning is said"
        );
        let again = on.clone();
        assert!(
            again.warned.load(Ordering::SeqCst),
            "a clone is the same run"
        );
        *lock.unusable.lock().unwrap() = None;
        lock.hold_elsewhere(true);
        assert_eq!(
            on.try_take().err(),
            Some(Held),
            "usable again: held is held"
        );
    }

    /// M69, the gate's part — a wait tries every `every` for `bound` at most,
    /// takes the lock as soon as it is free, and ends at once when the daemon
    /// stops, the lock still held.
    #[tokio::test(start_paused = true)]
    async fn every_wait_for_the_lock_ends_with_the_daemon() {
        let lock = FakeLock::new();
        let on = gate(&lock);
        lock.hold_elsewhere(true);
        let start = tokio::time::Instant::now();
        let refused = on
            .take_within(INTERACTIVE_WITHIN, INTERACTIVE_EVERY, None)
            .await;
        assert_eq!(refused.err(), Some(Held));
        assert_eq!(start.elapsed(), INTERACTIVE_WITHIN, "refused at its bound");
        assert_eq!(lock.opens(), 101, "a try every 100 ms, the first at once");

        let (stop, stopping) = tokio::sync::watch::channel(false);
        let waiting = {
            let on = on.clone();
            tokio::spawn(async move {
                on.take_within(JOIN_WITHIN, JOIN_EVERY, Some(stopping))
                    .await
            })
        };
        tokio::time::sleep(Duration::from_secs(3)).await;
        let at = tokio::time::Instant::now();
        stop.send(true).unwrap();
        let ended = waiting.await.unwrap();
        assert_eq!(ended.err(), Some(Held), "the stop ends the wait");
        assert!(at.elapsed() < JOIN_EVERY, "within one try of the stop");

        let opened = lock.opens();
        let freed = {
            let on = on.clone();
            tokio::spawn(async move { on.take_within(JOIN_WITHIN, JOIN_EVERY, None).await })
        };
        tokio::time::sleep(Duration::from_millis(2500)).await;
        lock.hold_elsewhere(false);
        let taken = freed.await.unwrap();
        assert!(taken.is_ok(), "taken once free");
        assert_eq!(lock.opens() - opened, 4, "at 0, 1, 2 and 3 s");
    }

    /// M42, on a Mac's own lock — the one-row lock as root's daemon takes it
    /// (`flock` through an open of its own, here on a file of the test's):
    /// a take holds it until its permit drops, and a second take in this
    /// process is refused meanwhile, as another run's is. So the look's save
    /// takes nothing again: handed the look's permit, it lands.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn on_a_mac_a_take_holds_the_lock_until_its_permit_drops() {
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        let lock = crate::one_row::FlockAt::new(dir.path().join("one-row.lock"), euid);
        let on = Gate::new(true, || true, std::sync::Arc::new(lock));
        let looks = on.try_take().expect("free: taken");
        assert_eq!(
            on.try_take().err(),
            Some(Held),
            "a second open of it in this process"
        );

        let path = dir.path().join("config.toml");
        let cfg = crate::config::test_fixture();
        crate::config::save(&path, &cfg).unwrap();
        let svc = crate::remote_config::RemoteConfigServices::new(
            path.clone(),
            std::sync::Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        )
        .with_write_gate(on.clone());
        let saved = svc
            .persist_rotated_token(
                &looks,
                &cfg.server_url,
                &cfg.tenant_id,
                &cfg.agent_id,
                "rotated-token-0123456789".into(),
            )
            .await;
        assert!(saved.is_ok(), "{saved:?}");
        assert_eq!(
            crate::config::load(&path).unwrap().agent_token,
            "rotated-token-0123456789"
        );
        assert_eq!(on.try_take().err(), Some(Held), "still the look's");
        drop(looks);
        assert!(on.try_take().is_ok(), "let go as its permit dropped");
    }

    /// The blocking wait: the same bound, on a thread of its own.
    #[test]
    fn a_blocking_wait_is_refused_at_its_bound() {
        let lock = FakeLock::new();
        let on = gate(&lock);
        lock.hold_elsewhere(true);
        let start = std::time::Instant::now();
        let refused =
            on.take_within_blocking(Duration::from_millis(300), Duration::from_millis(50));
        assert_eq!(refused.err(), Some(Held));
        assert!(start.elapsed() >= Duration::from_millis(300));
        assert!(lock.opens() >= 2, "it tried more than once");
    }

    /// M82 — a local change refused for the one-row lock (the device's name,
    /// a config key, the external-access password, a route) names every kind
    /// of run that takes it: a `roomlerd one-row` run or its `--revert`, a
    /// root `roomlerd` verb, and another write of root's daemon. It keeps
    /// what did not happen, says that nothing has changed, and to run it
    /// again once the lock is free.
    #[test]
    fn a_local_change_refused_for_the_lock_names_every_kind_of_run_that_takes_it() {
        assert_eq!(
            refused_line("the external-access password was not cleared"),
            format!(
                "the external-access password was not cleared: {ONE_ROW_LOCK} is held by a \
                 `roomlerd one-row` run or its `--revert`, by a root `roomlerd` verb, or by \
                 another write of root's daemon; waited 10 s for it. Nothing has changed: run \
                 this again once it is free"
            )
        );
    }

    /// What M41 counts: each call that writes root's config, or reads it and
    /// may restore it ([`crate::config::load`], and the loads of `re-enroll`
    /// and the `org` verbs that write), and the reads that write nothing.
    const SITES: [&str; 9] = [
        "config::save(",
        "config::save_fresh(",
        "config::load(",
        "config::load_without_writing(",
        "config::load_without_restore(",
        "config::load_existing_as_found(",
        "config::load_as_found(",
        "config::load_as_found_without_writing(",
        "startup_writes.save(",
    ];

    /// `text` without its test modules: each `#[cfg(test)]` (or
    /// `#[cfg(all(test, ..))]`) module, to the closing brace at its indent.
    fn outside_tests(text: &str) -> String {
        let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
        let mut out = String::new();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            let at = line.trim_start();
            if at.starts_with("#[cfg(test)]") || at.starts_with("#[cfg(all(test") {
                let indent = &line[..line.len() - at.len()];
                let mut j = i + 1;
                while j < lines.len() && lines[j].trim_start().starts_with("#[") {
                    j += 1;
                }
                let item = lines.get(j).map(|l| l.trim_start()).unwrap_or_default();
                let is_mod = ["mod ", "pub mod ", "pub(crate) mod "]
                    .iter()
                    .any(|p| item.starts_with(p));
                if is_mod && item.ends_with('{') {
                    let close = format!("{indent}}}");
                    let mut k = j + 1;
                    while k < lines.len() && lines[k] != close {
                        k += 1;
                    }
                    i = k + 1;
                    continue;
                }
            }
            out.push_str(line);
            out.push('\n');
            i += 1;
        }
        out
    }

    /// Every `.rs` file under `dir`, by its path from `root`.
    fn sources(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(String, String)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                sources(root, &path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((name, std::fs::read_to_string(&path).unwrap()));
            }
        }
    }

    /// M41 — every write root's daemon makes to root's config is a listed
    /// site, and each takes the one-row lock or is handed a permit: the
    /// daemon's writers (`remote_config.rs`, `localapi_state.rs`, the routes,
    /// the join, the start and its settle, the clean run, the stop, the
    /// deliberate end) under a permit from their entry point; the root verbs
    /// in `app.rs` under [`crate::one_row::root_verb::RootVerb`]; every read
    /// through the load that writes nothing. A call added, moved or removed
    /// turns this red until it is listed here with how it takes its permit,
    /// or why it needs none.
    #[test]
    fn every_root_config_write_takes_the_one_row_lock() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        sources(&root, &root, &mut files);
        let mut found = std::collections::BTreeMap::new();
        for (name, text) in &files {
            let text = outside_tests(text);
            for site in SITES {
                let n = text.matches(site).count();
                if n > 0 {
                    found.insert(format!("{name} {site}"), n);
                }
            }
        }
        let listed: std::collections::BTreeMap<String, usize> = [
            // W1: the restore only with a permit; held, the copy's values.
            ("app/config_at_start.rs config::load(", 1),
            ("app/config_at_start.rs config::load_without_restore(", 2),
            ("app/config_at_start.rs config::load_without_writing(", 1),
            // The root verbs (enroll, adopt-enrollment, re-enroll, org) under
            // their `RootVerb`; the person's blank file (not root's); the
            // clean run (W10) and the stop (W11) under a permit, the stop's
            // read without one when held; the join closure's read and
            // `org ls`'s (W22).
            ("app.rs config::save(", 7),
            ("app.rs config::save_fresh(", 2),
            ("app.rs config::load(", 2),
            ("app.rs config::load_without_writing(", 2),
            ("app.rs config::load_existing_as_found(", 1),
            ("app.rs config::load_as_found(", 1),
            ("app.rs config::load_as_found_without_writing(", 1),
            // W2-W9, each through `StartSaves`.
            ("app.rs startup_writes.save(", 8),
            // W17-W20 under a permit; the reads (W22); the stale per-user
            // copy's load (not root's file).
            ("localapi_state.rs config::save(", 4),
            ("localapi_state.rs config::load(", 5),
            ("localapi_state.rs config::load_without_writing(", 4),
            // The conversion's own host: the lock's taker.
            ("one_row.rs config::save(", 1),
            ("one_row.rs config::load(", 1),
            // The start's settle, under a permit; a file that no longer loads
            // is left to the next start, so it is read without a restore.
            ("one_row/write/start.rs config::save(", 1),
            ("one_row/write/start.rs config::load_without_restore(", 1),
            // W16 under the join's permit.
            ("org_join.rs config::save(", 1),
            ("org_join.rs config::load(", 1),
            // W23, W22.
            ("recording/child.rs config::load_without_writing(", 1),
            ("recording/manager.rs config::load_without_writing(", 1),
            // W13, W14, W15, W24 under a permit; the reads and a held push's
            // plan (W22, W13).
            ("remote_config.rs config::save(", 4),
            ("remote_config.rs config::load(", 4),
            ("remote_config.rs config::load_without_writing(", 5),
            // W12 under its permit.
            ("run_end.rs config::save(", 1),
            // #4690's cells, a module only tests build: a config file in their
            // temporary folder, not root's.
            ("session_setup_cells.rs config::save(", 1),
            // W21 under a permit.
            ("tunnel/route_reconciler.rs config::save(", 1),
            ("tunnel/route_reconciler.rs config::load(", 1),
        ]
        .into_iter()
        .map(|(k, n)| (k.to_string(), n))
        .collect();
        assert_eq!(
            found, listed,
            "a write or a load of the config was added, moved or removed"
        );
    }
}
