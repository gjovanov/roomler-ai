// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! An `Instant` some time before now, without the panic (#4637).
//!
//! `Instant` counts from an origin the OS sets near boot. What lies below that
//! origin depends on the OS (std's source, and a probe on Rust 1.95, #4637):
//!
//! | OS | std's `Instant` | `now - d`, `d` longer than the uptime |
//! |---|---|---|
//! | Windows | an unsigned count from the performance counter's origin | **panics** ("overflow when subtracting duration from instant"); `checked_sub` is `None` |
//! | Linux, macOS | a signed timespec | an instant before the origin; only a `d` past `i64` seconds overflows |
//!
//! So a Windows host, whose service starts at boot, cannot reach back further
//! than it has been up. Code that reaches back from `now` takes one of the two
//! forms below, chosen by what the instant is FOR, never by the arithmetic:
//!
//! | form | the instant is | where the clock cannot reach back |
//! |---|---|---|
//! | [`seed_before`] | a timer's last event, seeded "`d` ago" so the first one is due at once | `now`: the first event waits up to `d` after boot |
//! | [`cutoff_before`] | an age cutoff: what is older than `d` goes | `None`: nothing this clock gave is older, so keep everything |
//!
//! ⚠️ Never saturate a cutoff at `now`: `retain(at > now)` drops every entry
//! the sweep was meant to keep. That is the trap in reusing the seed form for
//! a cutoff.
//!
//! Both forms were paid for. The seed: three remote-control sessions that
//! started within a minute of a Windows laptop's reboot panicked at their media
//! pump's `Instant::now() - 60 s` on 2026-09-02 (the account is in `roomlerd`'s
//! `clock` module). The cutoff: tunnel-core's disco bound computed
//! `Instant::now() - 120 s` once 512 rounds were pending (#4637).

use std::time::{Duration, Instant};

/// A seed: `now - d`, or `now` itself where the clock cannot reach `d` back.
///
/// For a timer seeded "`d` ago" so that its first event is due at once. The
/// saturated value loses that for at most `d` after boot (a first keyframe
/// request or bitrate apply deferred by its own gap), which is the trade this
/// exists for: the alternative was a dead session.
///
/// This form is the bridge, not the destination. "Never happened" is an
/// `Option<Instant>` (`docs/plans/rate-control-architecture.md`, "Invariants in
/// types"), and new code holds one instead of seeding. The agent's six seeds hold
/// one since FR-148's AC34: the seed form has no product caller left (tests still use it).
pub fn seed_before(now: Instant, d: Duration) -> Instant {
    now.checked_sub(d).unwrap_or(now)
}

/// [`seed_before`] from the current instant.
pub fn instant_before(d: Duration) -> Instant {
    seed_before(Instant::now(), d)
}

/// A cutoff: `now - d`, or `None` where the clock cannot reach `d` back.
///
/// For a sweep that drops what is older than `d`. `None` means no instant this
/// clock has given can be older than `d`: every one of them came after the
/// clock's origin, and the origin is less than `d` ago. So the sweep keeps
/// everything, which is what it would keep if the cutoff could be written
/// down. Skip the sweep; never stand `now` in for the cutoff.
pub fn cutoff_before(now: Instant, d: Duration) -> Option<Instant> {
    now.checked_sub(d)
}

/// The instant of a clock that can reach back exactly `up` and no further: a
/// young clock, for the tests of the cases this module exists for.
///
/// On Windows that is the instant a host reads `up` after boot. Elsewhere the
/// floor of the type lies far before boot, and this is `up` past that floor.
/// Either way, `cutoff_before(young_clock(up), d)` is `None` for every `d`
/// longer than `up`, as on a Windows host that has been up for `up`. Test
/// support only: production code reads the real clock.
pub fn young_clock(up: Duration) -> Instant {
    let now = Instant::now();
    // The largest span this clock can subtract from `now`, to the nanosecond.
    // `Duration::MAX` overflows every OS's `Instant` (unix keeps `i64`
    // seconds), so it bounds the search from above.
    let (mut can, mut cannot) = (Duration::ZERO, Duration::MAX);
    while cannot.saturating_sub(can) > Duration::from_nanos(1) {
        let mid = can.saturating_add(cannot.saturating_sub(can) / 2);
        if now.checked_sub(mid).is_some() {
            can = mid;
        } else {
            cannot = mid;
        }
    }
    let floor = now.checked_sub(can).unwrap_or(now);
    floor
        .checked_add(up)
        .expect("a young clock's uptime fits its Instant")
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn up(secs: u64) -> Instant {
        young_clock(Duration::from_secs(secs))
    }

    /// The seed saturates at `now` where the clock cannot reach back, and
    /// subtracts exactly where it can.
    #[test]
    fn a_seed_saturates_at_now_on_a_young_clock() {
        assert_eq!(
            seed_before(up(30), MINUTE),
            up(30),
            "up 30 s: 60 s back is not there"
        );
        assert_eq!(seed_before(up(90), MINUTE), up(30), "up 90 s: 60 s back is");
        // The real clock: the field's 60 s, and the extreme.
        assert!(instant_before(MINUTE) <= Instant::now());
        assert!(instant_before(Duration::MAX) <= Instant::now());
    }

    /// The cutoff is `None` where the clock cannot reach back, never `now`, and
    /// exact where it can.
    #[test]
    fn a_cutoff_is_none_on_a_young_clock_never_now() {
        assert_eq!(
            cutoff_before(up(30), 2 * MINUTE),
            None,
            "up 30 s: nothing is 120 s old"
        );
        assert_eq!(
            cutoff_before(up(200), 2 * MINUTE),
            Some(up(80)),
            "up 200 s: 120 s back is"
        );
        assert_eq!(cutoff_before(Instant::now(), Duration::MAX), None);
    }

    /// A young clock reaches back exactly its uptime, to the nanosecond.
    #[test]
    fn a_young_clock_reaches_back_exactly_its_uptime() {
        let uptime = Duration::from_secs(45);
        let t = young_clock(uptime);
        assert!(t.checked_sub(uptime).is_some());
        assert!(t.checked_sub(uptime + Duration::from_nanos(1)).is_none());
    }

    /// The platform split this module rests on (#4637, Rust 1.95). Ten years is
    /// longer than any uptime, so on Windows it reaches below the origin.
    #[test]
    fn only_windows_stops_at_its_origin() {
        let ten_years = Duration::from_secs(10 * 365 * 86_400);
        let back = Instant::now().checked_sub(ten_years);
        if cfg!(windows) {
            assert_eq!(
                back, None,
                "std's Instant on Windows can now go before its origin: the young-clock \
                 cases may no longer arise there; re-read this module's table (#4637)"
            );
        } else {
            assert!(
                back.is_some(),
                "std's Instant on this OS no longer goes before its origin, so `now - d` can \
                 panic here too: re-sweep the server, derp-relay and the Linux/macOS-only \
                 code (#4637)"
            );
        }
    }
}
