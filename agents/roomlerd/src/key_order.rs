// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-155 P3-3 — a key order (FR-40's `rc:agent.key_rotate`) on an `[[orgs]]`
//! entry of root's daemon on a Mac waits while the entry's overlay is off and
//! the host holds live work, and is carried out when that work ends
//! (`docs/fr/FR-155-one-row-new-credentials.md`, "The key order counts as
//! part of the re-key"; `docs/overlay-key-rotation.md`).
//!
//! The order's reconnect is terminal (`ConnExit::KeyRotated`): it closes
//! every session the connection holds, kept ones included. So on such an
//! entry:
//!
//! | The order finds | It is |
//! |---|---|
//! | the overlay on | carried out at once, as FR-40 carries it out |
//! | the overlay off, and no live work | carried out at once |
//! | the overlay off, and live work | kept (its id only), and carried out when the work ends: the connection's look feeds it through the same arm every [`LOOK_EVERY`] |
//! | the id this loop carried out last | answered again with the same report, and not carried out again |
//!
//! - **Live work** is FR-156's ([`crate::busy`]): its counts, process-wide,
//!   with the remote-control sessions raised to what the loop's own session
//!   table holds ([`with_table_sessions`]), the one reading P3-2's re-key
//!   makes too. On a one-row Mac the GUI worker serves the screen, so root's
//!   registry holds none of its sessions, while the terminal exit closes each
//!   one the table keeps a record of. There is no budget: the order waits as
//!   long as the work lasts.
//! - **While kept**, nothing is minted, saved or reported. The server's row
//!   holds the order, delivered and unanswered, so after a stop the
//!   reconcile at connect delivers it again.
//! - **Everywhere else** the handle is inert ([`KeyOrders::inert`]): the
//!   primary, every other daemon, and every loop with
//!   `ROOMLERD_CREDENTIAL_ROTATION=0`, P3-2's switch, read once
//!   ([`crate::credential_rotation::Settings::enabled`]). An inert handle
//!   reads nothing and keeps nothing, and the order runs as FR-40 runs it.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use tracing::{debug, info};

use crate::busy::Busy;

/// How often a kept key order looks at live work again, and how long after a
/// connection opens it looks first.
pub const LOOK_EVERY: Duration = Duration::from_secs(10);

/// When a key order is carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// Now, on FR-40's path.
    Now,
    /// When the host's live work ends.
    AfterLiveWork,
}

/// The decision on an active handle, pure: an order waits only while the
/// entry's overlay is off and the host holds work a reconnect would cut.
pub fn when(overlay_on: bool, live_work: Busy) -> When {
    if !overlay_on && live_work.cuttable() {
        When::AfterLiveWork
    } else {
        When::Now
    }
}

/// Live work with its remote-control sessions raised to `table_sessions`,
/// the sessions the loop's own table holds (`SessionTable::len`: attached,
/// kept, and the GUI worker's records).
pub fn with_table_sessions(live_work: Busy, table_sessions: usize) -> Busy {
    Busy {
        rc_sessions: live_work.rc_sessions.max(table_sessions),
        ..live_work
    }
}

/// The look's interval: its first tick [`LOOK_EVERY`] from now, then one
/// every [`LOOK_EVERY`]. A late tick is not made up.
pub fn look_interval() -> tokio::time::Interval {
    let mut look = tokio::time::interval_at(tokio::time::Instant::now() + LOOK_EVERY, LOOK_EVERY);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    look
}

/// What the loop reported for the last key order it carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
    pub request_id: String,
    pub old_public_key: Option<String>,
    pub new_public_key: String,
    pub key_epoch: u32,
}

/// One loop's key orders: inert by default, and every clone is the same
/// loop's.
#[derive(Clone, Default)]
pub struct KeyOrders(Option<Arc<Loop>>);

#[derive(Default)]
struct Loop {
    rc_sessions: OnceLock<crate::rc_sessions::RcSessionRegistry>,
    /// The kept order's id: the newest order that found live work.
    kept: Mutex<Option<String>>,
    /// What the loop reported for the last order it carried out.
    carried: Mutex<Option<Carried>>,
}

/// The value behind `m`, whether or not a thread panicked while holding the
/// lock: each write here sets its value in one assignment.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl KeyOrders {
    /// Every key order runs at once, as FR-40 runs it.
    pub fn inert() -> Self {
        Self(None)
    }

    /// The handle of one `[[orgs]]` loop: active where the loop carries the
    /// re-key (`run_cmd`'s `carries_rekey`, root's daemon on a Mac) with the
    /// switch on (`rekey_enabled`, P3-2's
    /// [`crate::credential_rotation::Settings::enabled`]), inert otherwise.
    pub fn for_orgs_entry(carries_rekey: bool, rekey_enabled: bool) -> Self {
        if carries_rekey && rekey_enabled {
            Self(Some(Arc::default()))
        } else {
            Self::inert()
        }
    }

    /// Whether this loop's key orders can wait.
    pub fn active(&self) -> bool {
        self.0.is_some()
    }

    /// The registry live work is read from: the daemon's own, which `run()`
    /// holds.
    pub fn bind(&self, rc_sessions: crate::rc_sessions::RcSessionRegistry) {
        if let Some(l) = &self.0 {
            // `run()` binds once per run; the daemon has one registry, so a
            // later bind finds the same one already set.
            let _ = l.rc_sessions.set(rc_sessions);
        }
    }

    /// FR-156's live work now, process-wide. Before [`Self::bind`], with no
    /// remote-control sessions.
    pub fn live_work(&self) -> Busy {
        match self.0.as_ref().and_then(|l| l.rc_sessions.get()) {
            Some(sessions) => crate::busy::now(sessions),
            None => crate::busy::now(&crate::rc_sessions::RcSessionRegistry::new()),
        }
    }

    /// A key order arrived, or a kept one is looked at again: when it is
    /// carried out. `table_sessions`: the sessions the loop's own table
    /// holds, which raise the remote-control count ([`with_table_sessions`]).
    pub fn arrived(
        &self,
        request_id: &str,
        overlay_on: bool,
        table_sessions: usize,
        live_work: impl FnOnce() -> Busy,
    ) -> When {
        let Some(l) = &self.0 else {
            return When::Now;
        };
        // With the overlay on, live work is not read: the order runs at once.
        let busy = if overlay_on {
            Busy::IDLE
        } else {
            with_table_sessions(live_work(), table_sessions)
        };
        let decision = when(overlay_on, busy);
        let mut kept = lock(&l.kept);
        match decision {
            When::AfterLiveWork => match kept.replace(request_id.to_string()) {
                Some(before) if before == request_id => {
                    debug!(%request_id, ?busy, "rc:agent.key_rotate — still kept: the host holds live work");
                }
                Some(before) => info!(
                    %request_id,
                    kept_before = %before,
                    ?busy,
                    "rc:agent.key_rotate — kept in place of the order kept before it: the entry's overlay is off and the host holds live work (FR-155 P3-3)"
                ),
                None => info!(
                    %request_id,
                    ?busy,
                    "rc:agent.key_rotate — kept: the entry's overlay is off and the host holds live work; it is carried out when that work ends (FR-155 P3-3)"
                ),
            },
            When::Now => match kept.take() {
                Some(before) if before == request_id => info!(
                    %request_id,
                    "rc:agent.key_rotate — the host's live work has ended: the kept order runs now (FR-155 P3-3)"
                ),
                Some(before) => info!(
                    %request_id,
                    kept_before = %before,
                    "rc:agent.key_rotate — a newer order runs now, in place of the kept one (FR-155 P3-3)"
                ),
                None => {}
            },
        }
        decision
    }

    /// The kept order's id, for the look.
    pub fn kept(&self) -> Option<String> {
        self.0.as_ref().and_then(|l| lock(&l.kept).clone())
    }

    /// Note what the loop reported for an order it carried out.
    pub fn note_carried(&self, carried: Carried) {
        if let Some(l) = &self.0 {
            *lock(&l.carried) = Some(carried);
        }
    }

    /// What the loop reported for `request_id`, when it carried that order
    /// out last.
    pub fn carried(&self, request_id: &str) -> Option<Carried> {
        self.0.as_ref().and_then(|l| {
            lock(&l.carried)
                .as_ref()
                .filter(|c| c.request_id == request_id)
                .cloned()
        })
    }
}

#[cfg(test)]
mod tests {
    //! FR-155 P3-3 — the handle's pure parts (M43's gate, M46's cadence, M49).
    use super::*;

    /// M43 — a key order can wait only on the `[[orgs]]` loops of root's
    /// daemon on a Mac with the switch on; every other handle is inert.
    #[test]
    fn a_key_order_waits_only_on_the_orgs_entries_of_roots_daemon_on_a_mac() {
        assert!(KeyOrders::for_orgs_entry(true, true).active());
        assert!(
            !KeyOrders::for_orgs_entry(true, false).active(),
            "switch off"
        );
        assert!(
            !KeyOrders::for_orgs_entry(false, true).active(),
            "another daemon"
        );
        assert!(!KeyOrders::for_orgs_entry(false, false).active());
        assert!(!KeyOrders::inert().active(), "the primary");
        assert!(!KeyOrders::default().active());
        // One handle per loop: a second loop's handle shares nothing.
        let a = KeyOrders::for_orgs_entry(true, true);
        let b = KeyOrders::for_orgs_entry(true, true);
        assert_eq!(
            a.arrived("ko-m43-a", false, 0, || Busy {
                exec_runs: 1,
                ..Busy::IDLE
            }),
            When::AfterLiveWork
        );
        assert_eq!(a.kept().as_deref(), Some("ko-m43-a"));
        assert_eq!(b.kept(), None, "the other loop keeps nothing");
        assert_eq!(
            a.clone().kept().as_deref(),
            Some("ko-m43-a"),
            "a clone is the same loop's"
        );
    }

    /// M46 — the look: its first tick [`LOOK_EVERY`] after the connection
    /// opens, then one every [`LOOK_EVERY`].
    #[tokio::test(start_paused = true)]
    async fn a_kept_key_order_is_looked_at_every_ten_seconds() {
        assert_eq!(LOOK_EVERY, Duration::from_secs(10));
        let opened = tokio::time::Instant::now();
        let mut look = look_interval();
        look.tick().await;
        assert_eq!(opened.elapsed(), LOOK_EVERY, "the first look");
        look.tick().await;
        assert_eq!(opened.elapsed(), LOOK_EVERY * 2, "the next one");
    }

    /// M49 — live work counts the remote-control sessions the loop's own
    /// table holds: on a one-row Mac those are the GUI worker's, which the
    /// daemon's registry does not hold. A key order reads them where it is
    /// decided (step 3), and its arm hands it that count.
    #[test]
    fn live_work_counts_the_sessions_the_loops_table_holds() {
        assert!(with_table_sessions(Busy::IDLE, 1).cuttable());
        assert_eq!(with_table_sessions(Busy::IDLE, 0), Busy::IDLE);
        let registry = Busy {
            rc_sessions: 2,
            ..Busy::IDLE
        };
        assert_eq!(with_table_sessions(registry, 1).rc_sessions, 2);
        assert_eq!(with_table_sessions(Busy::IDLE, 3).rc_sessions, 3);
        // The other counts pass through.
        let ssh = Busy {
            ssh_connections: 1,
            ..Busy::IDLE
        };
        assert_eq!(with_table_sessions(ssh, 0), ssh);
        // And the decision reads the table: overlay off, one session there.
        assert_eq!(
            when(false, with_table_sessions(Busy::IDLE, 1)),
            When::AfterLiveWork
        );
        assert_eq!(when(true, with_table_sessions(Busy::IDLE, 1)), When::Now);
        assert_eq!(when(false, Busy::IDLE), When::Now);

        // Step 3, on an active handle: one session in the loop's table and
        // none in root's registry keeps the order while the overlay is off.
        let orders = KeyOrders::for_orgs_entry(true, true);
        assert_eq!(
            orders.arrived("ko-m49", false, 1, || Busy::IDLE),
            When::AfterLiveWork,
            "a session in the loop's table"
        );
        assert_eq!(orders.kept().as_deref(), Some("ko-m49"));
        assert_eq!(
            orders.arrived("ko-m49", false, 0, || Busy::IDLE),
            When::Now,
            "the session gone"
        );
        assert_eq!(orders.kept(), None);
        assert_eq!(
            orders.arrived("ko-m49-on", true, 1, || Busy::IDLE),
            When::Now,
            "the overlay on"
        );
        assert_eq!(orders.kept(), None);

        // The key order's arm hands step 3 the count of the loop's table.
        let signaling: String = include_str!("signaling.rs")
            .split("\nmod tests {")
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        assert_eq!(
            signaling
                .matches("outbound_tx,peers.len(),||ctx.key_orders.live_work(),")
                .count(),
            1,
            "the arm passes the table's count"
        );
    }
}
