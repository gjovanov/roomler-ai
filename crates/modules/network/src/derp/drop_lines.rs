// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4805 — the central relay's drop-line books. For each cause of a drop on
//! the `/derp` forward path (`forward_frame`), a book holds when each key last
//! had a line, and [`drop_log_due`] says when its next line is due. A book
//! decides lines only: the counts move whatever it holds.
//!
//! The regional relay keeps this rule, with these constants, in a copy of its
//! own (`DropLines` and `drop_log_due` in `crates/derp-relay/src/main.rs`), as
//! it is a standalone binary. The two copies hold one rule, and each holds it
//! with the same two cells.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use dashmap::DashMap;

use super::DerpKey;

/// One drop line per key per this long.
pub(super) const DROP_LOG_EVERY: Duration = Duration::from_secs(30);
/// The most keys one cause's book holds (a race can add one more per thread in
/// flight). Past it the counts still move, and a new key's line waits for the
/// next sweep, which runs at most once per [`DROP_LOG_EVERY`] and removes the
/// keys whose last line is older than that.
pub(super) const DROP_LOG_KEYS: usize = 4096;

/// When each key last had a drop line, for one cause. A frame with no
/// registration for its destination, or one a full destination queue refused,
/// is keyed on (network, destination); one the allowance, the tunnel shaper or
/// the overlay ACL drops, on (network, source).
#[derive(Default)]
pub(super) struct DropLines {
    at: DashMap<DerpKey, Instant>,
    /// When a full book was last swept.
    swept: Mutex<Option<Instant>>,
}

/// `true` at most once per [`DROP_LOG_EVERY`] per `key`, and books the slot
/// when it is. A key not yet in a full book waits for a sweep, which frees the
/// keys whose window has passed and runs at most once per window. The caller
/// reads the clock once and passes it as `now`.
pub(super) fn drop_log_due(lines: &DropLines, key: &DerpKey, now: Instant) -> bool {
    // Copied out, so no shard guard is held across the calls below.
    let booked = lines.at.get(key).map(|at| *at);
    match booked {
        Some(at) if now.duration_since(at) < DROP_LOG_EVERY => return false,
        Some(_) => {}
        None if lines.at.len() >= DROP_LOG_KEYS => {
            let mut swept = lines.swept.lock().unwrap_or_else(|p| p.into_inner());
            if swept.is_some_and(|at| now.duration_since(at) < DROP_LOG_EVERY) {
                return false;
            }
            *swept = Some(now);
            lines
                .at
                .retain(|_, at| now.duration_since(*at) < DROP_LOG_EVERY);
            if lines.at.len() >= DROP_LOG_KEYS {
                return false;
            }
        }
        None => {}
    }
    lines.at.insert(*key, now);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::oid::ObjectId;

    /// #4805 — a drop line is due once per window per network and
    /// destination: the next inside the window is not, while another
    /// destination, or the same key in another network, has its own window.
    /// The regional relay's cell of this name holds its copy of the rule.
    #[test]
    fn a_drop_line_is_due_once_per_window_per_network_and_destination() {
        let lines = DropLines::default();
        let t0 = Instant::now();
        let (net_a, net_b) = (ObjectId::new(), ObjectId::new());
        let a1 = (net_a, [1u8; 32]);
        let a2 = (net_a, [2u8; 32]);
        let b1 = (net_b, [1u8; 32]);
        let soon = t0 + Duration::from_secs(1);
        assert!(
            drop_log_due(&lines, &a1, t0),
            "a pair's first drop is logged"
        );
        assert!(
            !drop_log_due(&lines, &a1, soon),
            "the next, inside the window, is not"
        );
        assert!(
            drop_log_due(&lines, &a2, soon),
            "another destination has its own window"
        );
        assert!(
            drop_log_due(&lines, &b1, soon),
            "and so does the same key in another network"
        );
        assert!(
            !drop_log_due(&lines, &a1, t0 + DROP_LOG_EVERY - Duration::from_millis(1)),
            "the window holds to its end"
        );
        assert!(
            drop_log_due(&lines, &a1, t0 + DROP_LOG_EVERY),
            "and the pair is due again once it has passed"
        );
    }

    /// #4805 — a full line book takes no new key until a sweep frees a slot,
    /// and sweeps at most once a window. The regional relay's cell of this
    /// name holds its copy of the rule.
    #[test]
    fn a_full_drop_line_book_sweeps_once_a_window() {
        let lines = DropLines::default();
        let t0 = Instant::now();
        let net = ObjectId::new();
        for k in 0..DROP_LOG_KEYS {
            let mut dst = [0u8; 32];
            dst[..8].copy_from_slice(&(k as u64).to_le_bytes());
            assert!(drop_log_due(&lines, &(net, dst), t0));
        }
        let late = (net, [0xEE; 32]);
        let swept_at = t0 + Duration::from_secs(1);
        assert!(
            !drop_log_due(&lines, &late, swept_at),
            "a book full of fresh keys has no slot"
        );
        assert!(
            !drop_log_due(&lines, &late, t0 + DROP_LOG_EVERY),
            "and is not swept again inside the window"
        );
        assert!(
            drop_log_due(&lines, &late, swept_at + DROP_LOG_EVERY),
            "a sweep a window later frees the keys whose window passed"
        );
        assert_eq!(lines.at.len(), 1);
    }
}
