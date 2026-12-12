// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4639 — a tunnel session's refusal that cannot heal, told apart from one
//! that can.
//!
//! The server refuses a tunnel open in two typed ways: the `rc:tunnel.revoked`
//! goodbye, and an `rc:error` that answers the `rc:tunnel.open` with a `code`.
//! The session driver ([`crate::driver::establish_tunnel_session`]) carries
//! either as an [`OpenRefusal`] in its error, and [`refused_for_good`] finds
//! one in the error's chain and compares its code with `==`. It never reads
//! an error's text: a TLS error that says `Revoked`, or a message that holds a
//! code, is a failure like any other, and is retried.
//!
//! Both tunnel clients ask it, so the two cannot drift apart: `roomler
//! forward` / `roomler socks5` (`roomler-cli`'s reconnect loop) and
//! `roomlerd`'s flow supervisor. Every code it does not name is retried, so a
//! server that answers with a code this build does not know never stops a
//! client.

use std::fmt;

/// The `rc:error` code that refuses an open because the originator's own row
/// refuses it: deleted, quarantined, unenrolled, or holding a token from
/// before a removal (the tunnel-client admission rule, #4574).
pub const CODE_ORIGIN_REVOKED: &str = "origin_revoked";

/// The `rc:error` code that refuses an open whose target device belongs to
/// another org than the originator.
pub const CODE_CROSS_TENANT: &str = "cross_tenant";

/// A server's typed answer that refused a tunnel open, as the driver met it.
///
/// Its `Display` is the text the driver's error has always had, so logs,
/// `route ls` and the Routes page read as before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenRefusal {
    /// `rc:tunnel.revoked`: the server's goodbye to this client's credential.
    Revoked { reason: String },
    /// `rc:error` answering the `rc:tunnel.open`, with its code.
    Error { code: String, message: String },
}

impl fmt::Display for OpenRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Revoked { reason } => {
                write!(f, "tunnel revoked by server during open: {reason}")
            }
            Self::Error { code, message } => {
                write!(f, "server error during tunnel.open: {code}: {message}")
            }
        }
    }
}

impl std::error::Error for OpenRefusal {}

/// What a refusal that cannot heal refused. It tells a client what can bring
/// it back, and so what it does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The client's own row: `rc:tunnel.revoked`, or `origin_revoked`. A
    /// change to that row heals it (a re-enrolment, a lifted quarantine), and
    /// no retry does.
    Origin,
    /// The open's target: `cross_tenant`. Only another target heals it.
    Target,
}

impl OpenRefusal {
    /// Whether this refusal cannot heal, and what it refused. `None`: a
    /// refusal its client retries, as it retries a lost link.
    pub fn refused(&self) -> Option<Refused> {
        match self {
            Self::Revoked { .. } => Some(Refused::Origin),
            Self::Error { code, .. } if code.as_str() == CODE_ORIGIN_REVOKED => {
                Some(Refused::Origin)
            }
            Self::Error { code, .. } if code.as_str() == CODE_CROSS_TENANT => Some(Refused::Target),
            Self::Error { .. } => None,
        }
    }
}

/// #4639 — whether a tunnel session's error is a refusal that cannot heal:
/// the first [`OpenRefusal`] in its chain, whatever context its callers
/// wrapped it in, sorted by [`OpenRefusal::refused`]. `None` for every other
/// error, which its client retries.
pub fn refused_for_good(e: &anyhow::Error) -> Option<Refused> {
    e.chain()
        .find_map(|cause| cause.downcast_ref::<OpenRefusal>())
        .and_then(OpenRefusal::refused)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revoked(reason: &str) -> anyhow::Error {
        OpenRefusal::Revoked {
            reason: reason.into(),
        }
        .into()
    }

    fn open_error(code: &str, message: &str) -> anyhow::Error {
        OpenRefusal::Error {
            code: code.into(),
            message: message.into(),
        }
        .into()
    }

    /// The contexts the clients wrap a session error in: the daemon's
    /// `drive_attempt` names the flow, and a caller may name the attempt.
    fn as_the_callers_wrap_it(e: anyhow::Error) -> anyhow::Error {
        e.context("waiting for rc:tunnel.opened")
            .context("tunnel session (flow fl-3)")
    }

    #[test]
    fn the_goodbye_and_the_two_codes_are_refusals_that_cannot_heal() {
        let cells = [
            (
                // What the upgrade tells an unenrolled client: the server's
                // `Refusal::reason` (`crates/modules/network/src/tunnel_admission.rs`).
                revoked("tunnel client is unenrolled"),
                Refused::Origin,
            ),
            (
                open_error(CODE_ORIGIN_REVOKED, "tunnel client has been deleted"),
                Refused::Origin,
            ),
            (
                open_error(CODE_CROSS_TENANT, "device belongs to a different tenant"),
                Refused::Target,
            ),
        ];
        for (e, want) in cells {
            let text = format!("{e:#}");
            assert_eq!(refused_for_good(&e), Some(want), "bare: {text}");
            let wrapped = as_the_callers_wrap_it(e);
            assert_eq!(
                refused_for_good(&wrapped),
                Some(want),
                "wrapped: {wrapped:#}"
            );
        }
    }

    #[test]
    fn every_other_code_and_a_lost_link_are_retried() {
        let cells = [
            open_error(
                "origin_unavailable",
                "originating device is quarantined or deleted",
            ),
            open_error("agent_unavailable", "device is quarantined or deleted"),
            open_error(
                "agent_on_other_pod",
                "device is homed on another pod; re-dial and retry",
            ),
            // #4821 — an open whose exit is not connected: retried on the
            // client's backoff, so the retry opens once the exit is back.
            open_error("agent_offline", "device is not connected; retry the open"),
            open_error(
                "origin_lookup_failed",
                "originating tunnel client could not be read; retry the open",
            ),
            open_error("a_code_this_build_does_not_know", "something new"),
            anyhow::anyhow!("WS closed before rc:tunnel.opened"),
            anyhow::anyhow!("deadline has elapsed").context("waiting for rc:tunnel.opened"),
            anyhow::anyhow!("outbound WS channel closed: channel closed")
                .context("send TunnelOpen"),
        ];
        for e in cells {
            assert_eq!(refused_for_good(&e), None, "bare: {e:#}");
            let wrapped = as_the_callers_wrap_it(e);
            assert_eq!(refused_for_good(&wrapped), None, "wrapped: {wrapped:#}");
        }
    }

    /// The text is never read: an error that says `revoked` or `cross_tenant`
    /// without being a typed refusal is retried, even the exact text the
    /// driver's refusals print.
    #[test]
    fn a_text_that_holds_revoked_is_not_a_refusal() {
        let cells = [
            anyhow::anyhow!("invalid peer certificate: Revoked"),
            // The driver's text for a deleted client's goodbye (`Refusal::reason`).
            anyhow::anyhow!("tunnel revoked by server during open: tunnel client has been deleted"),
            anyhow::anyhow!(
                "server error during tunnel.open: origin_revoked: tunnel client has been deleted"
            ),
            anyhow::anyhow!(
                "server error during tunnel.open: cross_tenant: device belongs to a different tenant"
            ),
            // A retried code whose message names a revocation.
            open_error(
                "origin_lookup_failed",
                "the row of a revoked client could not be read",
            ),
        ];
        for e in cells {
            let wrapped = as_the_callers_wrap_it(e);
            assert_eq!(refused_for_good(&wrapped), None, "{wrapped:#}");
        }
    }

    /// Equality, never a prefix or a part: a code that only starts with, ends
    /// with or holds a permanent code is another code, and is retried.
    #[test]
    fn a_code_that_only_starts_with_or_holds_a_permanent_code_is_retried() {
        for code in [
            "origin_revoked_x",
            "x_origin_revoked",
            "origin_revoked ",
            "ORIGIN_REVOKED",
            "origin",
            "cross_tenant_v2",
            "not_cross_tenant",
            "cross",
            "",
        ] {
            let e = as_the_callers_wrap_it(open_error(code, "m"));
            assert_eq!(refused_for_good(&e), None, "code {code:?}");
        }
    }

    /// The text of a refusal is the driver's old `bail!` text, byte for byte,
    /// and the callers' contexts lead it as they always did.
    #[test]
    fn a_refusal_reads_as_the_drivers_error_always_read() {
        assert_eq!(
            revoked("r").to_string(),
            "tunnel revoked by server during open: r"
        );
        assert_eq!(
            open_error("cross_tenant", "device belongs to a different tenant").to_string(),
            "server error during tunnel.open: cross_tenant: device belongs to a different tenant"
        );
        let wrapped = open_error("origin_revoked", "tunnel client has been deleted")
            .context("tunnel session (flow fl-3)");
        assert_eq!(
            format!("{wrapped:#}"),
            "tunnel session (flow fl-3): server error during tunnel.open: origin_revoked: \
             tunnel client has been deleted"
        );
    }
}
