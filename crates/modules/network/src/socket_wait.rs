// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-162 P3 — a tunnel client's socket and a device's relay socket under
//! the socket budget, from their upgrade until they carry work.
//!
//! Both are let in waiting ([`SocketBudget::admit`]) and turn to carrying
//! work at one step each ([`SocketWait::working`]): a tunnel client's at its
//! session's entry into the pod's table or once the overlay admits its join,
//! a relay socket's ahead of the write of its registration. Until then the socket's
//! task hears two ends here ([`SocketWait::ended`]): the budget's, raised
//! when a newer socket of its identity is let in over the role's number,
//! and its wait's, once the time its role gives a socket to begin its work
//! has passed with none. A socket either one ends is dropped by its task
//! with nothing written to it: no close frame and no typed answer, so its
//! client reads a lost link and dials again by its own wait.
//!
//! [`SocketBudget::admit`]: roomler_core::ws::budget::SocketBudget::admit

use std::time::Duration;

use roomler_core::ws::budget::Permit;
use tokio::time::Instant;

/// A socket's permit, and the wait for its work.
pub(crate) struct SocketWait {
    /// `None` at level `off`: nothing is counted and nothing ends.
    permit: Option<Permit>,
    /// When the wait runs out. `None` once the table has been asked, and
    /// with no permit.
    until: Option<Instant>,
    /// The role's wait setting is set: the wait ends the socket at `act`.
    /// Unset, it only counts ([`Permit::waited_long`]).
    ends: bool,
}

impl SocketWait {
    /// A socket's wait of `wait`, from now. `ends`: the role's wait setting
    /// is set.
    pub(crate) fn new(permit: Option<Permit>, wait: Duration, ends: bool) -> Self {
        let until = permit.as_ref().map(|_| Instant::now() + wait);
        Self {
            permit,
            until,
            ends,
        }
    }

    /// The step that turns the socket to carrying work ([`Permit::working`]).
    /// `false`: the budget ended it first, and its task drops it. Always
    /// `true` with no permit. A step under the table's lock and no await, so
    /// what it guards follows it with nothing awaited in between.
    #[must_use = "a socket the budget ended is dropped: it carries no work"]
    pub(crate) fn working(&mut self) -> bool {
        let Some(permit) = &self.permit else {
            return true;
        };
        let goes_on = permit.working();
        if goes_on {
            self.until = None;
        }
        goes_on
    }

    /// The budget has ended this socket.
    pub(crate) fn is_ended(&self) -> bool {
        self.permit.as_ref().is_some_and(Permit::is_ended)
    }

    /// Resolves once the socket is to be dropped: the budget ended it, or
    /// its wait ran out and the table ended it there. A wait that runs out
    /// where the table keeps the socket (at `shadow`, with the role's wait
    /// unset, or for a socket at work) is asked once, and from then on only
    /// the budget's end is heard. Never resolves with no permit.
    ///
    /// Each poll runs to its next await with no await between the table's
    /// answer and what is kept of it, so a `select!` may drop it at any
    /// point.
    pub(crate) async fn ended(&mut self) {
        let Some(permit) = &self.permit else {
            return std::future::pending().await;
        };
        loop {
            let Some(until) = self.until else {
                return permit.ended().await;
            };
            tokio::select! {
                biased;
                () = permit.ended() => return,
                () = tokio::time::sleep_until(until) => {
                    self.until = None;
                    if permit.waited_long(self.ends) {
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::oid::ObjectId;
    use roomler_core::ws::budget::{Level, Policy, Role, SocketBudget};

    fn wait_of(budget: &SocketBudget, role: Role, wait: Duration, ends: bool) -> SocketWait {
        SocketWait::new(
            budget.admit(role, ObjectId::new(), Policy::COUNTED),
            wait,
            ends,
        )
    }

    /// Whether `ended` resolves within `within`.
    async fn ends_within(waits: &mut SocketWait, within: Duration) -> bool {
        tokio::time::timeout(within, waits.ended()).await.is_ok()
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[tokio::test]
    async fn at_act_a_socket_whose_wait_ran_out_is_ended_when_its_wait_is_set() {
        let budget = SocketBudget::new(Level::Act);
        let mut waits = wait_of(&budget, Role::TunnelClient, ms(1000), true);
        assert!(
            !ends_within(&mut waits, ms(200)).await,
            "its wait has not run out"
        );
        assert!(ends_within(&mut waits, ms(5000)).await);
        assert!(waits.is_ended());
        assert!(!waits.working(), "its work, had it come, is refused");
        let now = budget.gauges(Role::TunnelClient);
        assert_eq!(
            (
                now.waited_out_total,
                now.waited_out_ended_total,
                now.waited_out_then_worked_total,
                now.ended_total
            ),
            (1, 1, 1, 0),
            "the wait's own counts: {now:?}"
        );
    }

    #[tokio::test]
    async fn a_wait_that_only_counts_or_runs_at_shadow_ends_nothing() {
        for (level, ends) in [
            (Level::Act, false),
            (Level::Shadow, true),
            (Level::Shadow, false),
        ] {
            let budget = SocketBudget::new(level);
            let mut waits = wait_of(&budget, Role::Relay, ms(50), ends);
            assert!(!ends_within(&mut waits, ms(400)).await, "{level:?} {ends}");
            assert!(!waits.is_ended(), "{level:?} {ends}");
            assert!(waits.working(), "{level:?} {ends}");
            let now = budget.gauges(Role::Relay);
            assert_eq!(
                (
                    now.waited_out_total,
                    now.waited_out_ended_total,
                    now.waited_out_then_worked_total
                ),
                (1, 0, 1),
                "{level:?} {ends}: the wait counted once"
            );
            assert_eq!(
                (
                    now.would_end_total,
                    now.would_end_then_worked_total,
                    now.ended_total
                ),
                (0, 0, 0),
                "{level:?} {ends}: and the number nothing"
            );
        }
    }

    #[tokio::test]
    async fn a_socket_at_work_is_not_ended_by_its_wait() {
        let budget = SocketBudget::new(Level::Act);
        let mut waits = wait_of(&budget, Role::TunnelClient, ms(50), true);
        assert!(waits.working());
        assert!(!ends_within(&mut waits, ms(400)).await);
        let now = budget.gauges(Role::TunnelClient);
        assert_eq!(
            (
                now.waited_out_total,
                now.waited_out_ended_total,
                now.would_end_total,
                now.ended_total
            ),
            (0, 0, 0, 0)
        );
    }

    #[tokio::test]
    async fn a_waiting_socket_hears_the_budget_end_it_before_its_wait_runs_out() {
        let budget = SocketBudget::new(Level::Act);
        let client = ObjectId::new();
        let policy = Policy::waiting_at_most(1);
        let wait = Duration::from_secs(30);
        let mut first = SocketWait::new(
            budget.admit(Role::TunnelClient, client, policy),
            wait,
            false,
        );
        assert!(!ends_within(&mut first, ms(50)).await);
        let mut second = SocketWait::new(
            budget.admit(Role::TunnelClient, client, policy),
            wait,
            false,
        );
        assert!(ends_within(&mut first, ms(5000)).await);
        assert!(first.is_ended() && !second.is_ended());
        assert!(second.working(), "the newest goes on to its work");
    }

    #[tokio::test]
    async fn at_off_nothing_waits_and_nothing_ends() {
        let budget = SocketBudget::new(Level::Off);
        let mut waits = wait_of(&budget, Role::TunnelClient, ms(1), true);
        assert!(!ends_within(&mut waits, ms(100)).await);
        assert!(!waits.is_ended());
        assert!(waits.working());
    }
}
