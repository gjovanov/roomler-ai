// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! What a control socket's close frame says, for the ends that are told apart
//! by its reason. Each is written by one side, and compared whole.
//!
//! FR-22 P5a — a hand-over probe that was not used. At a network change a
//! device opens a second control socket beside the one it has, up to the
//! upgrade's answer, and says no hello on it. The server registers a device
//! at its hello and not before, so that socket registers nothing. When the
//! device does not need it, because the socket it already had answered first,
//! it closes the second one with this reason. The server then reads that end
//! as the expected one it is, and not as a device that opened a socket and
//! never spoke. The agent writes it and the server reads it.
//! FR-162 P1 — a socket the socket budget ended: [`SOCKET_BUDGET`], below.

/// The close frame's reason. A control frame carries at most 125 bytes, two of
/// them the status code, which leaves 123 for a reason.
pub const UNUSED_HANDOVER_PROBE: &str = "handover-probe-unused";

/// FR-162 P1 — the reason of the close frame the server writes on a device's
/// control socket that the socket budget ended.
///
/// A device's socket that has said no hello is a waiting one. When a device
/// holds more of them on a pod than its number, the newest is let in and the
/// oldest is ended: an attempt its daemon gave up when it dialed again. No
/// typed goodbye goes in front of the close, so a daemon of any version reads
/// it as one failed attempt. No released daemon reads a close frame's code or
/// its reason: they say why to whoever reads a capture, and to the tests.
///
/// The server writes it.
pub const SOCKET_BUDGET: &str = "socket-budget";

/// The status code of the close frame that carries [`SOCKET_BUDGET`]. It is
/// in the range private use owns (4000 to 4999), as the code of the server's
/// other close of a control socket is (4003, a refused row).
pub const SOCKET_BUDGET_CODE: u16 = 4029;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reason_fits_a_close_frame() {
        for reason in [UNUSED_HANDOVER_PROBE, SOCKET_BUDGET] {
            assert!(reason.len() <= 123, "{reason}");
            assert!(reason.is_ascii(), "{reason}");
        }
    }

    #[test]
    fn the_reasons_differ_and_the_budgets_code_is_private_use() {
        assert_ne!(UNUSED_HANDOVER_PROBE, SOCKET_BUDGET);
        assert!((4000..=4999).contains(&SOCKET_BUDGET_CODE));
    }
}
