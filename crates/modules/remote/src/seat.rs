// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-162 P2 — a person's seat that carries a remote-control session is never
//! the seat the socket budget ends (`roomler_core::ws::budget`).
//!
//! The mark is set on the pod that holds the viewer's connection, by the frame
//! that makes the seat busy (`rc:session.request`, `rc:session.rejoin`,
//! `rc:extauth.session`), before the session is made, rejoined or relayed. Set
//! early and cleared late: a mark a seat keeps a little longer keeps that seat
//! busy until its socket ends, while a seat with a live session and no mark
//! could be the one told.
//!
//! | Where the session is | Who holds the mark | When it goes |
//! |---|---|---|
//! | this pod's hub | the hub, with the session (`Hub::keep_mark`) | the session's end, the connection's end, a rejoin that keeps another connection's mark |
//! | another pod's hub, over the relay | this module, one for the connection ([`RelayMarks`]) | the connection's end (`relay::forward_conn_closed`) |
//!
//! A connection the budget ended first is answered nothing: its socket is
//! closing, and nothing the frame asks is done on it.

use bson::oid::ObjectId;
use dashmap::DashMap;
use roomler_core::ws::budget::{Mark, Marked, SocketBudget};

/// Connection id → the mark it carries for the sessions it has on other pods.
pub type RelayMarks = DashMap<String, Mark>;

/// What a frame that makes a seat busy finds of that seat.
#[derive(Debug)]
pub enum Seat {
    /// The frame goes on, with the mark its session keeps. `None`: this pod's
    /// table holds no such connection (the budget is off), so there is no
    /// seat to mark.
    Busy(Option<Mark>),
    /// The budget ended the connection first: nothing the frame asks is done.
    Ended,
}

/// Mark `user_id`'s connection `connection_id` as carrying a session.
pub fn take(budget: &SocketBudget, user_id: ObjectId, connection_id: &str) -> Seat {
    match budget.mark(user_id, connection_id) {
        Marked::Carries(mark) => Seat::Busy(Some(mark)),
        Marked::Unknown => Seat::Busy(None),
        Marked::Ended => Seat::Ended,
    }
}

/// Keep `mark` for the sessions `connection_id` has on other pods, until its
/// socket ends. One for the connection: a later one takes its place.
pub fn keep_relayed(marks: &RelayMarks, connection_id: &str, mark: Mark) {
    // The mark it replaces drops here, with no guard of the map held.
    let replaced = marks.insert(connection_id.to_string(), mark);
    drop(replaced);
}

/// `connection_id`'s socket ended: the mark it kept for other pods goes.
pub fn connection_closed(marks: &RelayMarks, connection_id: &str) {
    drop(marks.remove(connection_id));
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomler_core::ws::budget::{Admit, Level, Permit, PersonPolicy};

    /// A seat of `who` on `page`, its socket named `conn`, at a ceiling of two.
    fn seat(budget: &SocketBudget, who: ObjectId, page: &str, conn: &str) -> Permit {
        let policy = PersonPolicy {
            seats_at_most: Some(2),
        };
        match budget.admit_person(who, Some(page), policy) {
            Admit::In(Some(permit)) => {
                permit.connection(conn);
                permit
            }
            other => panic!("not let in: {other:?}"),
        }
    }

    #[test]
    fn a_seat_the_budget_ended_first_takes_no_session_and_a_live_one_is_marked() {
        let budget = SocketBudget::new(Level::Act);
        let who = ObjectId::new();
        let a = seat(&budget, who, "a", "conn-a");
        let b = seat(&budget, who, "b", "conn-b");
        let _c = seat(&budget, who, "c", "conn-c");
        assert!(a.is_ended(), "the idle seat open longest is told");
        assert!(
            matches!(take(&budget, who, "conn-a"), Seat::Ended),
            "nothing is done on a connection the budget ended"
        );
        assert!(matches!(take(&budget, who, "conn-b"), Seat::Busy(Some(_))));
        assert!(!b.is_ended());
        assert!(
            matches!(take(&budget, who, "conn-elsewhere"), Seat::Busy(None)),
            "a connection this table does not hold goes on unmarked"
        );
        let off = SocketBudget::new(Level::Off);
        assert!(matches!(take(&off, who, "conn-a"), Seat::Busy(None)));
    }

    #[test]
    fn a_relayed_sessions_mark_is_kept_until_its_connection_ends() {
        let budget = SocketBudget::new(Level::Act);
        let marks = RelayMarks::new();
        let who = ObjectId::new();
        let a = seat(&budget, who, "a", "conn-a");
        let b = seat(&budget, who, "b", "conn-b");
        for _ in 0..2 {
            let Seat::Busy(Some(mark)) = take(&budget, who, "conn-a") else {
                panic!("the connection is held here");
            };
            keep_relayed(&marks, "conn-a", mark);
        }
        assert_eq!(marks.len(), 1, "one for the connection, never stacked");
        let _c = seat(&budget, who, "c", "conn-c");
        assert!(
            b.is_ended() && !a.is_ended(),
            "the seat with the session is spared"
        );
        connection_closed(&marks, "conn-a");
        assert!(marks.is_empty());
        let _d = seat(&budget, who, "d", "conn-d");
        assert!(
            a.is_ended(),
            "with the mark gone, it is the idle seat open longest"
        );
    }
}
