// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Monotonic-clock helpers.
//!
//! `Instant` counts from an origin the OS sets near boot. On Windows (QPC) it
//! cannot go below that origin, so `Instant::now() - d` PANICS when the
//! machine has been up for less than `d` ("overflow when subtracting duration
//! from instant"). Linux and macOS keep a signed timespec in std, and there the
//! same subtraction reaches before the origin instead (#4637). Seeding a timer
//! "d ago so the first event fires at once" was a common idiom in the media
//! pumps, and it is exactly the shape that dies on a Windows host whose
//! session starts within seconds of boot.
//!
//! Field 2026-09-02, CORPLAP-1: the laptop hard-rebooted at 14:11:15 UTC,
//! the daemon was up 23 s later, the viewer's reconnect storm started three
//! sessions 34–52 s after boot, and every one of them panicked at the
//! FFmpeg pump's `Instant::now() - Duration::from_secs(60)` seed. The one
//! that started at +66 s ran fine. Three dead sessions, a crash-recorder
//! strike, and an attempted rollback — from an idiom that is only wrong for
//! the first minute of uptime.
//!
//! Since #4637 the seed form is `roomler_ai_remote_control::clock::instant_before`,
//! beside its twin for age cutoffs (`cutoff_before`), so tunnel-core and the
//! server reach the same one. This module keeps the agent's name for it, which
//! only tests still call.
//!
//! Since FR-148's AC34 the agent's six seeds hold an `Option<Instant>`
//! instead: `None` until the timer's first event ("never happened"), and
//! `Some(now)` at each one. Their due checks are [`gap_passed`]: `None` is due
//! at once at any uptime, and none of them reaches back from `now`.

pub use roomler_ai_remote_control::clock::instant_before;

use std::time::{Duration, Instant};

/// The due check of a timer whose last event was `last`: `None` ("never
/// happened") is due at once, at any uptime, and `Some(t)` once `gap` has
/// passed since `t`. A `now` before `t` has not passed a gap longer than zero.
pub fn gap_passed(last: Option<Instant>, now: Instant, gap: Duration) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= gap)
}

/// [`gap_passed`] at the current instant: the due check that was
/// `last.elapsed() >= gap`.
pub fn gap_passed_now(last: Option<Instant>, gap: Duration) -> bool {
    gap_passed(last, Instant::now(), gap)
}

// `instant_before`'s own cells live in remote_control, whose tests CI runs on
// Linux only. CI's Windows lane runs this crate's lib tests, so the first two
// below are its coverage on the OS whose `Instant` stops at its origin, and the
// rest are `gap_passed`'s there.
#[cfg(test)]
mod tests {
    use super::*;
    use roomler_ai_remote_control::clock::{seed_before, young_clock};

    #[test]
    fn never_panics_and_never_exceeds_now() {
        let before = instant_before(Duration::from_secs(60));
        assert!(before <= Instant::now());
        // The value the field panic came from — plus the extreme.
        let huge = instant_before(Duration::MAX);
        assert!(huge <= Instant::now());
    }

    #[test]
    fn subtracts_when_it_can() {
        // A few milliseconds is always subtractable from a running process
        // (the test itself has been alive longer than that by now).
        let d = Duration::from_millis(1);
        let before = instant_before(d);
        assert!(Instant::now().duration_since(before) >= d);
    }

    const GAP: Duration = Duration::from_millis(500);

    /// FR-148 AC34: a timer that never fired is due at once, whatever its gap.
    #[test]
    fn never_happened_is_due_at_once() {
        let now = Instant::now();
        for gap in [Duration::ZERO, GAP, Duration::from_secs(60), Duration::MAX] {
            assert!(gap_passed(None, now, gap), "gap {gap:?}");
            assert!(gap_passed_now(None, gap), "gap {gap:?}, now");
        }
    }

    /// After one event the gap is what it was: not due before `t + gap`, due
    /// at `t + gap`.
    #[test]
    fn after_an_event_the_gap_holds() {
        let t = Instant::now();
        let at = |d: Duration| t.checked_add(d).expect("an instant past now");
        let short = GAP - Duration::from_nanos(1);
        assert!(!gap_passed(Some(t), t, GAP), "at the event");
        assert!(!gap_passed(Some(t), at(short), GAP), "a nanosecond short");
        assert!(gap_passed(Some(t), at(GAP), GAP), "at t + gap");
        assert!(gap_passed(Some(t), at(3 * GAP), GAP), "past it");
        assert!(!gap_passed(Some(at(GAP)), t, GAP), "a now before the event");
        assert!(gap_passed(Some(t), t, Duration::ZERO), "a zero gap");
        // At the current instant: an hour has not passed since a moment ago.
        let hour = Duration::from_secs(3600);
        assert!(!gap_passed_now(Some(Instant::now()), hour));
        assert!(gap_passed_now(Some(t), Duration::ZERO));
    }

    /// On a young clock (a Windows host up for less than the gap) `None` is
    /// due at once. The seed it replaces was `now` there, and held the first
    /// event for the whole gap. After the first event, the gap is what it was.
    #[test]
    fn on_a_young_clock_never_happened_is_due_at_once() {
        let (up, gap) = (Duration::from_secs(30), Duration::from_secs(60));
        let now = young_clock(up);
        assert!(gap_passed(None, now, gap), "up 30 s, gap 60 s: due at once");
        let seed = seed_before(now, gap);
        assert_eq!(seed, now, "up 30 s: 60 s back is not there");
        assert!(!gap_passed(Some(seed), now, gap), "the seed waited");
        let at = |d: Duration| now.checked_add(d).expect("a young clock's later instant");
        let short = gap - Duration::from_nanos(1);
        assert!(!gap_passed(Some(now), at(short), gap), "a nanosecond short");
        assert!(gap_passed(Some(now), at(gap), gap), "at the event + gap");
    }
}
