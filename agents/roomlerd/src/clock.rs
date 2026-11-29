// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Monotonic-clock helpers.
//!
//! `Instant` counts from an origin the OS sets near boot. On Windows (QPC) it
//! cannot go below that origin, so `Instant::now() - d` PANICS when the
//! machine has been up for less than `d` ("overflow when subtracting duration
//! from instant"). Linux and macOS keep a signed timespec in std, and there the
//! same subtraction reaches before the origin instead (#4637). Seeding a timer
//! "d ago so the first event fires at once" is a common idiom in the media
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
//! Since #4637 the helper is `roomler_ai_remote_control::clock::instant_before`,
//! the seed form beside its twin for age cutoffs (`cutoff_before`), so
//! tunnel-core and the server reach the same one. This module keeps the
//! agent's name for it.

pub use roomler_ai_remote_control::clock::instant_before;

// The helper's own cells live in remote_control, whose tests CI runs on Linux
// only. CI's Windows lane runs this crate's lib tests, so these two are the
// helper's coverage on the OS whose `Instant` stops at its origin.
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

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
}
