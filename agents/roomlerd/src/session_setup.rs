// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4690 — a remote-control session's setup, kept for the session's life.
//!
//! `rc:session.request` resolves everything a session's peer is built from:
//! the codec and transport picks, chroma, chunk framing, audio, the grant
//! after the device's session policy, and the session's meta (the
//! controller's name, input mode, idle limit, lock ask and the rest). Its
//! offer can reach the device on a later control connection than the
//! request did: the server keeps a session that is still being set up
//! through a replaced control connection, for any reason.
//! So the setup lives here, in state the org loop owns across its
//! connections (`signaling::run`), keyed by session id:
//!
//! - an offer reads it and leaves it ([`SessionSetups::for_offer`]), so a
//!   second offer for the same session is built from the same setup;
//! - an offer for a session the device holds no setup for is refused and
//!   builds no peer (the caller does that, in `signaling.rs`);
//! - the session's end removes it ([`SessionSetups::end`]); they are all
//!   cleared ([`SessionSetups::clear`]) only where the device's standing ends
//!   or where this store's clock cannot be trusted (a sleep);
//! - a setup whose offer never came is dropped at its deadline, and one whose
//!   offer came is dropped once no peer of the device holds its session
//!   ([`SessionSetups::sweep`]), so an end the device never heard cannot
//!   keep one for ever.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use bson::oid::ObjectId;

/// How long past its consent window a setup waits for its offer. The server
/// forwards a session's offer only within its negotiating window, 30 s from
/// the consent, and waits for the consent at most the window it announced
/// plus a 5 s grace. 120 s past the window covers both, four times over.
pub(crate) const OFFER_WAIT: Duration = Duration::from_secs(120);

/// The longest consent window a request is taken at its word for: one hour.
/// The server's windows are minutes (300 s for every mode today).
pub(crate) const CONSENT_WINDOW_CAP: Duration = Duration::from_secs(3600);

/// How long a setup stored now waits for its offer: its request's consent
/// window, at most [`CONSENT_WINDOW_CAP`], then [`OFFER_WAIT`].
pub(crate) fn offer_wait_after(consent_window: Duration) -> Duration {
    consent_window.min(CONSENT_WINDOW_CAP) + OFFER_WAIT
}

struct Entry<S> {
    setup: S,
    /// The deadline for its offer. `None` once an offer has read it: from then
    /// on the session's end removes it.
    offer_by: Option<Instant>,
}

/// The setups of one org loop's sessions, by session id. Owned by
/// `signaling::run` and lent to each connection.
pub(crate) struct SessionSetups<S> {
    entries: HashMap<ObjectId, Entry<S>>,
}

impl<S> Default for SessionSetups<S> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }
}

impl<S: Clone> SessionSetups<S> {
    /// Keeps `setup` for `session`, its offer due within `wait` of `now`. It
    /// replaces any setup the session had: a request the server sends again
    /// (a session still awaiting consent when the device registers again)
    /// starts the wait over.
    pub(crate) fn store(&mut self, session: ObjectId, setup: S, wait: Duration, now: Instant) {
        self.entries.insert(
            session,
            Entry {
                setup,
                offer_by: Some(now + wait),
            },
        );
    }

    /// The setup an offer for `session` builds its peer from, left in place
    /// for the session's life. `None` when the device holds none for it, or
    /// its offer came after the deadline, which drops it.
    pub(crate) fn for_offer(&mut self, session: &ObjectId, now: Instant) -> Option<S> {
        let late = self
            .entries
            .get(session)?
            .offer_by
            .is_some_and(|by| now >= by);
        if late {
            self.entries.remove(session);
            tracing::info!(
                session_id = %session,
                "rc session setup dropped: its offer came after the wait"
            );
            return None;
        }
        let entry = self.entries.get_mut(session)?;
        entry.offer_by = None;
        Some(entry.setup.clone())
    }

    /// An offer for `session` went to a process that builds the peer from its
    /// own copy of the setup (a GUI worker): this one counts as read, as
    /// [`Self::for_offer`] reads it, and stays while the session is held.
    /// Whether there was one.
    pub(crate) fn mark_read(&mut self, session: &ObjectId, now: Instant) -> bool {
        self.for_offer(session, now).is_some()
    }

    /// The session ended: its setup goes. Whether there was one.
    pub(crate) fn end(&mut self, session: &ObjectId) -> bool {
        self.entries.remove(session).is_some()
    }

    /// Every setup goes at once: an exit where the device's standing ends, or
    /// one after which this store's deadlines cannot be trusted (a sleep).
    pub(crate) fn clear(&mut self) {
        if !self.entries.is_empty() {
            tracing::info!(
                count = self.entries.len(),
                "rc session setups cleared: every session ended"
            );
        }
        self.entries.clear();
    }

    /// Drops what no offer can use any more: a setup whose offer has not come
    /// by its deadline, and one whose offer came whose session no peer holds
    /// now (`holds`). How many it dropped.
    pub(crate) fn sweep(&mut self, now: Instant, holds: impl Fn(&ObjectId) -> bool) -> usize {
        let before = self.entries.len();
        self.entries.retain(|session, entry| {
            let keep = match entry.offer_by {
                Some(by) => now < by,
                None => holds(session),
            };
            if !keep {
                tracing::info!(
                    session_id = %session,
                    why = if entry.offer_by.is_some() { "no_offer" } else { "no_peer" },
                    "rc session setup dropped"
                );
            }
            keep
        });
        before - self.entries.len()
    }

    /// How many sessions have a setup here.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether `session` has a setup here.
    #[cfg(test)]
    pub(crate) fn holds(&self, session: &ObjectId) -> bool {
        self.entries.contains_key(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(420);

    fn stored(setup: &str, at: Instant) -> (SessionSetups<String>, ObjectId) {
        let mut setups = SessionSetups::default();
        let session = ObjectId::new();
        setups.store(session, setup.to_string(), WAIT, at);
        (setups, session)
    }

    /// C1 (the store's half) — a setup outlives the connection that stored
    /// it: the sweep at that connection's end keeps a setup whose offer has
    /// not come, and the offer on the next connection reads it whole.
    #[test]
    fn a_setup_outlives_the_connection_that_stored_it() {
        let t0 = Instant::now();
        let (mut setups, session) = stored("the request's setup", t0);
        let at_the_end = t0 + Duration::from_secs(2);
        assert_eq!(setups.sweep(at_the_end, |_| false), 0, "kept for its offer");
        assert_eq!(
            setups
                .for_offer(&session, at_the_end + Duration::from_secs(1))
                .as_deref(),
            Some("the request's setup")
        );
    }

    /// C2 (the store's half) — an offer for a session with no setup here
    /// reads nothing, and leaves nothing behind.
    #[test]
    fn an_offer_for_a_session_with_no_setup_reads_nothing() {
        let (mut setups, _other) = stored("another session's", Instant::now());
        assert_eq!(setups.for_offer(&ObjectId::new(), Instant::now()), None);
        assert_eq!(setups.len(), 1, "the other session's is untouched");
    }

    /// C3 (the store's half) — an offer reads the setup and leaves it: a
    /// second offer for the same session reads the same setup, and no deadline
    /// applies to it any more.
    #[test]
    fn a_second_offer_reads_the_same_setup() {
        let t0 = Instant::now();
        let (mut setups, session) = stored("the setup", t0);
        let first = setups.for_offer(&session, t0);
        let later = t0 + WAIT + Duration::from_secs(60);
        assert_eq!(
            setups.sweep(later, |s| *s == session),
            0,
            "its peer holds it"
        );
        let second = setups.for_offer(&session, later);
        assert_eq!(first.as_deref(), Some("the setup"));
        assert_eq!(second, first);
    }

    /// C4 (the store's half) — each way a session ends removes its setup: its
    /// own end, an exit that clears them all, and, once an offer read it, a
    /// sweep that finds no peer holding the session.
    #[test]
    fn each_end_of_a_session_removes_its_setup() {
        let t0 = Instant::now();
        let (mut setups, session) = stored("ended", t0);
        assert!(setups.end(&session));
        assert!(!setups.holds(&session));
        assert!(!setups.end(&session), "nothing left to end");

        let (mut setups, a) = stored("a", t0);
        let b = ObjectId::new();
        setups.store(b, "b".to_string(), WAIT, t0);
        setups.clear();
        assert_eq!(setups.len(), 0, "an exit that clears them all");
        assert_eq!(setups.for_offer(&a, t0), None);

        let (mut setups, offered) = stored("offered", t0);
        let waiting = ObjectId::new();
        setups.store(waiting, "waiting".to_string(), WAIT, t0);
        assert!(setups.for_offer(&offered, t0).is_some());
        assert_eq!(setups.sweep(t0, |_| true), 0, "a peer holds it");
        assert_eq!(setups.sweep(t0, |_| false), 1, "its peer is gone");
        assert!(!setups.holds(&offered));
        assert!(
            setups.holds(&waiting),
            "a setup still waiting for its offer stays"
        );
    }

    /// C5 — a setup whose offer never came is dropped at its deadline, and an
    /// offer after it reads nothing. A request sent again starts the wait over.
    #[test]
    fn the_time_limit_drops_a_setup_whose_offer_never_came() {
        let t0 = Instant::now();
        let (mut setups, session) = stored("waiting", t0);
        let just_before = t0 + WAIT - Duration::from_millis(1);
        assert_eq!(setups.sweep(just_before, |_| false), 0);
        assert!(setups.holds(&session));
        assert_eq!(setups.sweep(t0 + WAIT, |_| true), 1, "past its wait");
        assert!(!setups.holds(&session));

        let (mut setups, late) = stored("late", t0);
        assert_eq!(
            setups.for_offer(&late, t0 + WAIT),
            None,
            "an offer past the wait"
        );
        assert!(!setups.holds(&late), "and it is gone");

        let (mut setups, again) = stored("first", t0);
        let resent = t0 + Duration::from_secs(200);
        setups.store(again, "again".to_string(), WAIT, resent);
        assert_eq!(
            setups.for_offer(&again, t0 + WAIT).as_deref(),
            Some("again"),
            "the request sent again waits from its own arrival"
        );
    }

    /// An offer handed to another process marks the setup read: no deadline
    /// applies to it any more, and it stays while its session is held.
    #[test]
    fn a_setup_marked_read_stays_while_its_session_is_held() {
        let t0 = Instant::now();
        let (mut setups, session) = stored("crossed", t0);
        assert!(setups.mark_read(&session, t0));
        let later = t0 + WAIT + Duration::from_secs(60);
        assert_eq!(setups.sweep(later, |s| *s == session), 0, "held");
        assert!(setups.holds(&session));
        assert_eq!(setups.sweep(later, |_| false), 1, "no longer held");
        assert!(!setups.mark_read(&ObjectId::new(), t0), "none to mark");
    }

    /// The wait is the request's consent window, at most an hour, then
    /// [`OFFER_WAIT`]: never shorter than the server's negotiating window.
    #[test]
    fn the_wait_is_the_consent_window_then_the_offer_wait() {
        assert_eq!(
            offer_wait_after(Duration::from_secs(300)),
            Duration::from_secs(420)
        );
        assert_eq!(offer_wait_after(Duration::ZERO), OFFER_WAIT);
        assert_eq!(
            offer_wait_after(Duration::from_secs(u64::from(u32::MAX))),
            CONSENT_WINDOW_CAP + OFFER_WAIT
        );
        assert!(
            OFFER_WAIT >= Duration::from_secs(30),
            "the negotiating window"
        );
    }
}
