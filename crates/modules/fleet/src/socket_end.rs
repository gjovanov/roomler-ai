// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #3517 — how an agent socket ended, named for the line that says it did.
//!
//! Until #3517 the agent socket's disconnect line carried the agent id and
//! nothing else, so a device that said goodbye, one whose TCP leg was reset,
//! one the receive deadline reaped and one the Hub cancelled all read the same
//! `remote-control agent WS disconnected`. Every exit of the read loop now
//! breaks with a [`SocketEnd`], so a new exit does not compile until it names
//! its cause, and the line carries it as fields: `cause`, then `code` and
//! `reason` for a close frame, `kind` and `error` for a failed read,
//! `elapsed_s` for a reap and `by` for a cancel. A field that does not apply is
//! left off the line.
//!
//! Server-side only: nothing here reaches the wire, and nothing logs per frame.
//! The grep that reads the line is in `docs/real-time.md` § How an agent
//! socket ended.

use axum::extract::ws::CloseFrame;
use bson::oid::ObjectId;
use roomler_ai_remote_control::ws_close::UNUSED_HANDOVER_PROBE;
use roomler_core::ws::writer::WriteEnd;
use tracing::{debug, warn};

use crate::hub::CancelReason;

/// The target of the two lines [`SocketEnd::log_before_hello`] writes: the
/// socket module's. The warning was written there until FR-22 P5a, and a
/// filter set on that module must go on reading it.
const BEFORE_HELLO_TARGET: &str = concat!(env!("CARGO_CRATE_NAME"), "::socket");

/// How one agent socket's read loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SocketEnd {
    /// The Hub's cancel fired, with the trigger it recorded
    /// ([`crate::hub::AgentCancel`]). `None` reads `by=unknown`.
    Cancelled(Option<CancelReason>),
    /// No frame for longer than the receive deadline: a half-open socket,
    /// reaped (Phase A-1).
    LivenessDeadline { elapsed_s: u64 },
    /// The stream ended with neither a frame nor an error. tokio-tungstenite
    /// ends it that way only after a close handshake or an error, and the loop
    /// leaves on both first, so this is not expected. It is an exit, so it is
    /// named.
    StreamEnd,
    /// The device said it is going to sleep (FR-55 P4).
    Sleep,
    /// A close frame with a status code. The reason is the peer's text, at
    /// most 123 bytes (a control frame's bound, which tungstenite enforces).
    Close { code: u16, reason: String },
    /// A close frame with no status code. The daemon's own clean stop sends
    /// this (`agents/roomlerd/src/signaling.rs`).
    CloseNoFrame,
    /// The read failed: [`error_kind`]'s word for it, and the error's text.
    Error { kind: &'static str, detail: String },
    /// FR-22 P5a — the socket said no hello in the time it has for one
    /// (`HELLO_WAIT` in the socket module), and did not end either. Nothing
    /// was registered for it, so only the line before a hello ever says this.
    NoHello { waited_s: u64 },
    /// #4675 — the socket's writer ended, with its end: a write that failed
    /// or did not complete within its send deadline (each a lost link), a
    /// full queue, the server's end or a closed queue. `None` if the writer
    /// panicked. The agent socket's queue drops a message that does not fit,
    /// so a full queue does not end it.
    Writer(Option<WriteEnd>),
    /// #4685 — the registration's read of the device's row, after its admit,
    /// found the row removed, quarantined or gone. The connection's own entry
    /// left the Hub, its writer was given the typed goodbye and the close
    /// frame, and the read loop never ran.
    Refused,
    /// FR-162 P1 — the socket budget ended it: its device held more sockets
    /// that had said no hello than its number, and this was the oldest of
    /// them. Only a socket before its hello ends so, and nothing was
    /// registered for it, so only the line before a hello ever says this.
    Budget,
}

impl SocketEnd {
    /// A close frame, as the read loop received it.
    pub(crate) fn of_close(frame: Option<CloseFrame>) -> Self {
        match frame {
            Some(frame) => SocketEnd::Close {
                code: frame.code,
                reason: frame.reason.to_string(),
            },
            None => SocketEnd::CloseNoFrame,
        }
    }

    /// A failed read.
    pub(crate) fn of_error(e: &axum::Error) -> Self {
        SocketEnd::Error {
            kind: error_kind(e),
            detail: e.to_string(),
        }
    }

    /// The `cause` field: one word per exit.
    pub(crate) fn cause(&self) -> &'static str {
        match self {
            SocketEnd::Cancelled(_) => "cancelled",
            SocketEnd::LivenessDeadline { .. } => "liveness_deadline",
            SocketEnd::StreamEnd => "stream_end",
            SocketEnd::Sleep => "sleep",
            SocketEnd::Close { .. } => "close",
            SocketEnd::CloseNoFrame => "close_no_frame",
            SocketEnd::Error { .. } => "error",
            SocketEnd::NoHello { .. } => "no_hello",
            SocketEnd::Writer(Some(WriteEnd::Lost { timed_out: false })) => "write_error",
            SocketEnd::Writer(Some(WriteEnd::Lost { timed_out: true })) => "send_deadline",
            SocketEnd::Writer(Some(WriteEnd::Full)) => "queue_full",
            SocketEnd::Writer(Some(WriteEnd::Ended)) => "writer_ended",
            SocketEnd::Writer(Some(WriteEnd::QueueClosed)) => "queue_closed",
            SocketEnd::Writer(None) => "writer_panicked",
            SocketEnd::Refused => "refused",
            SocketEnd::Budget => "budget",
        }
    }

    /// `code`: a close frame's status code.
    pub(crate) fn code(&self) -> Option<u16> {
        match self {
            SocketEnd::Close { code, .. } => Some(*code),
            _ => None,
        }
    }

    /// `reason`: a close frame's text.
    pub(crate) fn reason(&self) -> Option<&str> {
        match self {
            SocketEnd::Close { reason, .. } => Some(reason),
            _ => None,
        }
    }

    /// `kind`: a failed read's one word.
    pub(crate) fn kind(&self) -> Option<&'static str> {
        match self {
            SocketEnd::Error { kind, .. } => Some(kind),
            _ => None,
        }
    }

    /// `error`: a failed read's text.
    pub(crate) fn error(&self) -> Option<&str> {
        match self {
            SocketEnd::Error { detail, .. } => Some(detail),
            _ => None,
        }
    }

    /// `elapsed_s`: how long the reaped socket had been silent, or how long
    /// one that said no hello was given to say it.
    pub(crate) fn elapsed_s(&self) -> Option<u64> {
        match self {
            SocketEnd::LivenessDeadline { elapsed_s } => Some(*elapsed_s),
            SocketEnd::NoHello { waited_s } => Some(*waited_s),
            _ => None,
        }
    }

    /// `by`: which of the Hub's triggers cancelled the loop.
    pub(crate) fn by(&self) -> Option<&'static str> {
        match self {
            SocketEnd::Cancelled(reason) => Some(reason.map_or("unknown", CancelReason::label)),
            _ => None,
        }
    }

    /// FR-22 P5a — a close frame with the reason of a hand-over probe the
    /// device did not use. Equality, never a prefix: any other text is some
    /// other end.
    pub(crate) fn is_unused_handover_probe(&self) -> bool {
        self.reason() == Some(UNUSED_HANDOVER_PROBE)
    }

    /// The line for a socket that ended before its `rc:agent.hello` (#3517).
    /// Nothing registered for it, so no disconnect line follows, and this one
    /// says how it ended, with the same fields.
    ///
    /// FR-22 P5a — one such end is expected: a hand-over probe the device did
    /// not need, which every device sends at a network change. It is written
    /// at debug. Every other end is the warning it has been, byte for byte,
    /// and a socket that ran out its time for a hello adds `elapsed_s` to it.
    ///
    /// FR-162 P1 — a socket the socket budget ended is at debug too. That end
    /// is the server's own doing, and the table has said and counted it: its
    /// line names the device at the 1st, 2nd, 4th, 8th... time in an hour, so
    /// a device that stays over its number does not fill the log with
    /// warnings. A warning here for each socket would undo that.
    pub(crate) fn log_before_hello(&self, agent_id: ObjectId) {
        if matches!(self, SocketEnd::Budget) {
            debug!(
                target: BEFORE_HELLO_TARGET,
                %agent_id,
                cause = %self.cause(),
                "agent WS closed before its hello: ended by the socket budget"
            );
            return;
        }
        if self.is_unused_handover_probe() {
            debug!(
                target: BEFORE_HELLO_TARGET,
                %agent_id,
                cause = %self.cause(),
                code = self.code(),
                reason = self.reason(),
                "agent WS closed before its hello: an unused hand-over probe"
            );
            return;
        }
        warn!(
            target: BEFORE_HELLO_TARGET,
            %agent_id,
            cause = %self.cause(),
            code = self.code(),
            reason = self.reason(),
            kind = self.kind().map(tracing::field::display),
            error = self.error(),
            elapsed_s = self.elapsed_s(),
            "agent opened WS without rc:agent.hello — closing"
        );
    }
}

/// A failed read in one word: what the transport under the socket said.
///
/// axum hands back the error tungstenite returned, boxed (`axum::Error::new`),
/// so this reads it through `source()`. ⚠️ The downcast names the tungstenite
/// this crate pins, which must be the one axum links: if axum moves and the pin
/// does not, every error reads `other`. The loopback test
/// `a_dropped_tcp_leg_reads_eof` in `socket.rs` fails first.
pub(crate) fn error_kind(e: &axum::Error) -> &'static str {
    use std::io::ErrorKind;
    use tungstenite::error::ProtocolError;
    let Some(e) = std::error::Error::source(e).and_then(|s| s.downcast_ref::<tungstenite::Error>())
    else {
        return "other";
    };
    match e {
        tungstenite::Error::Io(io) => match io.kind() {
            ErrorKind::ConnectionReset => "reset",
            ErrorKind::ConnectionAborted => "aborted",
            ErrorKind::TimedOut => "timeout",
            ErrorKind::UnexpectedEof => "eof",
            ErrorKind::BrokenPipe => "broken_pipe",
            _ => "io",
        },
        // The TCP leg ended with no close frame: the device's process went
        // away, or the hop in front of the pod closed its side.
        tungstenite::Error::Protocol(ProtocolError::ResetWithoutClosingHandshake) => "eof",
        // A frame the protocol forbids, invalid UTF-8 in a text frame among
        // them (RFC 6455 fails the connection for both).
        tungstenite::Error::Protocol(_) | tungstenite::Error::Utf8(_) => "protocol",
        // A frame over `MAX_WS_MESSAGE_BYTES`.
        tungstenite::Error::Capacity(_) => "capacity",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use tungstenite::error::{CapacityError, ProtocolError};

    fn kind_of(e: tungstenite::Error) -> &'static str {
        error_kind(&axum::Error::new(e))
    }

    /// Each end carries its cause and its own fields, and no other end's:
    /// the line leaves an absent field off, so a stray `Some` would print a
    /// field that means nothing for that end.
    #[test]
    fn every_end_names_its_cause_and_only_its_own_fields() {
        let ends = [
            SocketEnd::Cancelled(Some(CancelReason::Replaced)),
            SocketEnd::LivenessDeadline { elapsed_s: 93 },
            SocketEnd::StreamEnd,
            SocketEnd::Sleep,
            SocketEnd::Close {
                code: 1000,
                reason: "bye".into(),
            },
            SocketEnd::CloseNoFrame,
            SocketEnd::Error {
                kind: "reset",
                detail: "IO error: Connection reset by peer (os error 104)".into(),
            },
            SocketEnd::NoHello { waited_s: 120 },
            SocketEnd::Writer(Some(WriteEnd::Lost { timed_out: false })),
            SocketEnd::Writer(Some(WriteEnd::Lost { timed_out: true })),
            SocketEnd::Writer(Some(WriteEnd::Full)),
            SocketEnd::Writer(Some(WriteEnd::Ended)),
            SocketEnd::Writer(Some(WriteEnd::QueueClosed)),
            SocketEnd::Writer(None),
            SocketEnd::Refused,
            SocketEnd::Budget,
        ];
        let rendered: Vec<String> = ends.iter().map(fields).collect();
        assert_eq!(
            rendered,
            [
                "cause=cancelled by=replaced",
                "cause=liveness_deadline elapsed_s=93",
                "cause=stream_end",
                "cause=sleep",
                "cause=close code=1000 reason=\"bye\"",
                "cause=close_no_frame",
                "cause=error kind=reset error=\"IO error: Connection reset by peer (os error 104)\"",
                "cause=no_hello elapsed_s=120",
                "cause=write_error",
                "cause=send_deadline",
                "cause=queue_full",
                "cause=writer_ended",
                "cause=queue_closed",
                "cause=writer_panicked",
                "cause=refused",
                "cause=budget",
            ]
        );
    }

    /// The fields in the order and shape the disconnect line prints them.
    fn fields(end: &SocketEnd) -> String {
        let mut out = format!("cause={}", end.cause());
        if let Some(code) = end.code() {
            out += &format!(" code={code}");
        }
        if let Some(reason) = end.reason() {
            out += &format!(" reason={reason:?}");
        }
        if let Some(kind) = end.kind() {
            out += &format!(" kind={kind}");
        }
        if let Some(error) = end.error() {
            out += &format!(" error={error:?}");
        }
        if let Some(elapsed_s) = end.elapsed_s() {
            out += &format!(" elapsed_s={elapsed_s}");
        }
        if let Some(by) = end.by() {
            out += &format!(" by={by}");
        }
        out
    }

    /// Every trigger has its own word, and a cancel with none recorded still
    /// reads as a cancel.
    #[test]
    fn a_cancel_names_its_trigger_or_unknown() {
        let by = |reason| SocketEnd::Cancelled(reason).by();
        assert_eq!(by(Some(CancelReason::Replaced)), Some("replaced"));
        assert_eq!(by(Some(CancelReason::IdleNudge)), Some("idle_nudge"));
        assert_eq!(by(Some(CancelReason::Renumber)), Some("renumber"));
        assert_eq!(by(Some(CancelReason::Shutdown)), Some("shutdown"));
        assert_eq!(by(Some(CancelReason::Rotated)), Some("rotated"));
        assert_eq!(by(Some(CancelReason::Removed)), Some("removed"));
        assert_eq!(by(Some(CancelReason::Quarantined)), Some("quarantined"));
        assert_eq!(by(None), Some("unknown"));
    }

    #[test]
    fn a_close_frame_keeps_its_code_and_reason() {
        let frame = CloseFrame {
            code: 4003,
            reason: "agent_deleted".into(),
        };
        assert_eq!(
            SocketEnd::of_close(Some(frame)),
            SocketEnd::Close {
                code: 4003,
                reason: "agent_deleted".into(),
            }
        );
        assert_eq!(SocketEnd::of_close(None), SocketEnd::CloseNoFrame);
    }

    #[test]
    fn an_io_error_reads_as_its_kind() {
        let io = |kind| kind_of(tungstenite::Error::Io(io::Error::from(kind)));
        assert_eq!(io(io::ErrorKind::ConnectionReset), "reset");
        assert_eq!(io(io::ErrorKind::ConnectionAborted), "aborted");
        assert_eq!(io(io::ErrorKind::TimedOut), "timeout");
        assert_eq!(io(io::ErrorKind::UnexpectedEof), "eof");
        assert_eq!(io(io::ErrorKind::BrokenPipe), "broken_pipe");
        assert_eq!(io(io::ErrorKind::PermissionDenied), "io");
    }

    #[test]
    fn a_protocol_error_reads_eof_only_for_a_missing_close() {
        assert_eq!(
            kind_of(tungstenite::Error::Protocol(
                ProtocolError::ResetWithoutClosingHandshake
            )),
            "eof"
        );
        assert_eq!(
            kind_of(tungstenite::Error::Protocol(
                ProtocolError::UnmaskedFrameFromClient
            )),
            "protocol"
        );
        assert_eq!(
            kind_of(tungstenite::Error::Utf8("invalid".into())),
            "protocol"
        );
        assert_eq!(
            kind_of(tungstenite::Error::Capacity(
                CapacityError::MessageTooLong {
                    size: 2,
                    max_size: 1
                }
            )),
            "capacity"
        );
        assert_eq!(kind_of(tungstenite::Error::AttackAttempt), "other");
    }

    /// An error that is not tungstenite's (axum wraps nothing else today)
    /// reads `other` and keeps its text.
    #[test]
    fn a_foreign_error_reads_other() {
        let e = axum::Error::new(io::Error::from(io::ErrorKind::ConnectionReset));
        assert_eq!(
            SocketEnd::of_error(&e),
            SocketEnd::Error {
                kind: "other",
                detail: e.to_string(),
            }
        );
    }

    /// FR-22 P5a — the probe is told by its reason, whole. A reason that only
    /// starts like it, a close with no frame and a stream's end are other ends.
    #[test]
    fn an_unused_handover_probe_is_told_by_its_whole_reason() {
        let close = |reason: &str| {
            SocketEnd::of_close(Some(CloseFrame {
                code: 1000,
                reason: reason.into(),
            }))
        };
        assert!(close(UNUSED_HANDOVER_PROBE).is_unused_handover_probe());
        for other in [
            String::new(),
            format!("{UNUSED_HANDOVER_PROBE}-x"),
            UNUSED_HANDOVER_PROBE[..UNUSED_HANDOVER_PROBE.len() - 1].to_owned(),
            UNUSED_HANDOVER_PROBE.to_uppercase(),
        ] {
            assert!(!close(&other).is_unused_handover_probe(), "{other:?}");
        }
        assert!(!SocketEnd::of_close(None).is_unused_handover_probe());
        assert!(!SocketEnd::StreamEnd.is_unused_handover_probe());
    }

    /// The two lines before a hello keep the socket module's target.
    #[test]
    fn the_lines_before_a_hello_keep_the_socket_modules_target() {
        assert_eq!(format!("{BEFORE_HELLO_TARGET}_end::tests"), module_path!());
    }
}
