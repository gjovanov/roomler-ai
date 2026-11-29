// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-158 P2 — a live quic-v1 tunnel session kept across the loss of either
//! device's control socket, for a window (`rc.tunnel_resume_secs`, 0 = off).
//!
//! A session is kept only when it is quic-v1, live, opened by a device, and
//! both of its devices hold a tunnel window. A kept session has one record in
//! `tunnel_sessions`. When a device's control socket drops, the halves that
//! connection held are detached (`resume_by = now + window`) and nothing is
//! sent to anyone. A claim in the device's next hello is decided from the
//! record; in P2a every claim is refused. The pod that holds a waiting half
//! ends the session at `resume_by`, and a sweep ends the records no pod holds.
//! Each end the server decides asks the exit to close its connection, and
//! never the client (#4542).

use bson::oid::ObjectId;
use roomler_ai_remote_control::signaling::{CloseReason, KeptRole, KeptTunnel, ServerMsg};

use crate::NetworkState;

/// What decides whether a session is kept.
#[derive(Debug, Clone, Copy)]
pub struct Keepable<'a> {
    /// The negotiated transport.
    pub transport: &'a str,
    /// The exit said `rc:tunnel.quic.ready`: the session is live.
    pub live: bool,
    /// A device opened it (a tunnel client's session is not kept).
    pub opened_by_agent: bool,
    /// The tunnel window each half's connection holds, in seconds.
    pub client_window: u32,
    pub exit_window: u32,
    /// The server ended either half's connection itself.
    pub server_ended: bool,
}

/// Whether a session is kept across its sockets' drops.
pub fn keepable(k: Keepable<'_>) -> bool {
    let _ = k;
    false
}

/// A session's record as a claim reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowView {
    pub tenant_id: ObjectId,
    /// The opener is a device (`client.kind == agent`).
    pub client_is_agent: bool,
    pub client_id: ObjectId,
    pub exit_agent_id: ObjectId,
    pub attach_seq: i64,
    pub ended: bool,
    pub resume_by_ms: Option<i64>,
}

/// How the server answers one claim that a window lets it read. In P2a every
/// claim is refused: it writes nothing, or it ends the record at the number
/// it read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimAnswer {
    /// Refused, and nothing is written.
    Refuse,
    /// Refused, and the record ends at `seq` (`end_source: claim`); its other
    /// half on this pod is told.
    RefuseAndEnd { seq: i64 },
}

/// Decide one claim from its record. `read` is `Err` when the read failed or
/// ran out of time, `Ok(None)` when there is no record.
pub fn decide_claim(
    read: Result<Option<RowView>, ()>,
    claim: KeptTunnel,
    device: ObjectId,
    tenant: ObjectId,
    now_ms: i64,
) -> ClaimAnswer {
    let _ = (read, claim, device, tenant, now_ms);
    ClaimAnswer::Refuse
}

/// The terminate a refused claim is answered with.
pub fn refusal(session_id: ObjectId, role: KeptRole) -> ServerMsg {
    let _ = role;
    client_terminate(session_id)
}

/// The terminate the exit of a session the server ends itself gets.
pub fn exit_end_terminate(session_id: ObjectId) -> ServerMsg {
    client_terminate(session_id)
}

/// The terminate the client of a session the server ends itself gets.
pub fn client_terminate(session_id: ObjectId) -> ServerMsg {
    ServerMsg::TunnelTerminate {
        session_id,
        reason: CloseReason::ServerTerminated,
        close_connection: false,
    }
}

/// A record as a write that matched nothing reads it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowNow {
    /// No record.
    Gone,
    /// The record has ended.
    Ended,
    /// Open, at `seq`; `half_conn` is the connection the writer's half names
    /// now (none while that half is away).
    Open {
        seq: i64,
        half_conn: Option<String>,
        resume_by_ms: Option<i64>,
    },
}

/// What a write that matched nothing does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LostWrite {
    /// The session is over: tell the halves this pod holds, drop the entry.
    Over,
    /// The half still names this connection, and the number moved for the
    /// other half's claim: try once more at `seq`.
    Retry { seq: i64 },
    /// The half moved to another connection, or away: give it up, and keep
    /// the other half if this pod holds it, at `seq` and `resume_by_ms`.
    GiveUp { seq: i64, resume_by_ms: Option<i64> },
}

/// Decide what a write that matched nothing does, from the record as read
/// again and the connection the writer held the half on.
pub fn after_lost_write(now: RowNow, my_conn: &str) -> LostWrite {
    let _ = (now, my_conn);
    LostWrite::Retry { seq: 0 }
}

/// One cycle of the sweep: end the open records past their `resume_by` that
/// no pod ended, each at the number read, and tell the halves this pod holds.
/// How many it ended.
pub async fn run_sweep(state: &NetworkState) -> usize {
    let _ = state;
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept() -> Keepable<'static> {
        Keepable {
            transport: tunnel_core::transport::TRANSPORT_QUIC_V1,
            live: true,
            opened_by_agent: true,
            client_window: 60,
            exit_window: 60,
            server_ended: false,
        }
    }

    #[test]
    fn only_a_live_quic_session_opened_by_a_device_with_both_windows_is_kept() {
        assert!(keepable(kept()), "the one session that is kept");
        let not = [
            (
                "webrtc-dc-v1",
                Keepable {
                    transport: tunnel_core::transport::TRANSPORT_WEBRTC_DC_V1,
                    ..kept()
                },
            ),
            (
                "quic-derp-v1",
                Keepable {
                    transport: tunnel_core::transport::TRANSPORT_QUIC_DERP_V1,
                    ..kept()
                },
            ),
            (
                "still in setup",
                Keepable {
                    live: false,
                    ..kept()
                },
            ),
            (
                "a tunnel client's",
                Keepable {
                    opened_by_agent: false,
                    ..kept()
                },
            ),
            (
                "the client holds no window",
                Keepable {
                    client_window: 0,
                    ..kept()
                },
            ),
            (
                "the exit holds no window",
                Keepable {
                    exit_window: 0,
                    ..kept()
                },
            ),
            (
                "the server ended a half",
                Keepable {
                    server_ended: true,
                    ..kept()
                },
            ),
        ];
        for (case, k) in not {
            assert!(!keepable(k), "{case}: not kept");
        }
    }

    #[test]
    fn a_claim_is_decided_from_its_row_as_the_table_says() {
        let (org, client, exit, other) = (
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
        );
        let sid = ObjectId::new();
        let now = 1_000_000;
        let row = RowView {
            tenant_id: org,
            client_is_agent: true,
            client_id: client,
            exit_agent_id: exit,
            attach_seq: 3,
            ended: false,
            resume_by_ms: None,
        };
        let claim = |role| KeptTunnel {
            session_id: sid,
            role,
        };
        let end = ClaimAnswer::RefuseAndEnd { seq: 3 };
        let cases: [(
            &str,
            Result<Option<RowView>, ()>,
            KeptRole,
            ObjectId,
            ClaimAnswer,
        ); 12] = [
            (
                "a read that failed",
                Err(()),
                KeptRole::Exit,
                exit,
                ClaimAnswer::Refuse,
            ),
            (
                "no record",
                Ok(None),
                KeptRole::Exit,
                exit,
                ClaimAnswer::Refuse,
            ),
            (
                "another org's record",
                Ok(Some(RowView {
                    tenant_id: other,
                    ..row
                })),
                KeptRole::Exit,
                exit,
                ClaimAnswer::Refuse,
            ),
            (
                "a device that is neither half",
                Ok(Some(row)),
                KeptRole::Exit,
                other,
                ClaimAnswer::Refuse,
            ),
            (
                "the client claiming as exit",
                Ok(Some(row)),
                KeptRole::Exit,
                client,
                ClaimAnswer::Refuse,
            ),
            (
                "the exit claiming as client",
                Ok(Some(row)),
                KeptRole::Client,
                exit,
                ClaimAnswer::Refuse,
            ),
            (
                "a tunnel client's record claimed as client",
                Ok(Some(RowView {
                    client_is_agent: false,
                    ..row
                })),
                KeptRole::Client,
                client,
                ClaimAnswer::Refuse,
            ),
            (
                "an unknown role",
                Ok(Some(row)),
                KeptRole::Unknown,
                exit,
                ClaimAnswer::Refuse,
            ),
            (
                "an ended record",
                Ok(Some(RowView { ended: true, ..row })),
                KeptRole::Exit,
                exit,
                ClaimAnswer::Refuse,
            ),
            (
                "past resume_by",
                Ok(Some(RowView {
                    resume_by_ms: Some(now - 1),
                    ..row
                })),
                KeptRole::Exit,
                exit,
                end,
            ),
            (
                "inside resume_by (P2a refuses every claim)",
                Ok(Some(RowView {
                    resume_by_ms: Some(now + 60_000),
                    ..row
                })),
                KeptRole::Client,
                client,
                end,
            ),
            (
                "no resume_by (a row a dead pod left whole)",
                Ok(Some(row)),
                KeptRole::Exit,
                exit,
                end,
            ),
        ];
        for (case, read, role, device, want) in cases {
            assert_eq!(
                decide_claim(read, claim(role), device, org, now),
                want,
                "{case}"
            );
        }
    }

    fn fields(msg: ServerMsg) -> (ObjectId, CloseReason, bool) {
        match msg {
            ServerMsg::TunnelTerminate {
                session_id,
                reason,
                close_connection,
            } => (session_id, reason, close_connection),
            other => panic!("expected rc:tunnel.terminate, got {other:?}"),
        }
    }

    #[test]
    fn a_refused_claim_asks_an_exit_to_close_and_never_a_client() {
        let sid = ObjectId::new();
        let ended = CloseReason::ServerTerminated;
        assert_eq!(fields(refusal(sid, KeptRole::Exit)), (sid, ended, true));
        assert_eq!(fields(refusal(sid, KeptRole::Client)), (sid, ended, false));
        assert_eq!(fields(refusal(sid, KeptRole::Unknown)), (sid, ended, false));
        assert_eq!(fields(exit_end_terminate(sid)), (sid, ended, true));
        assert_eq!(fields(client_terminate(sid)), (sid, ended, false));
    }

    #[test]
    fn a_write_that_matched_nothing_gives_up_only_what_its_connection_held() {
        let mine = "conn-1";
        assert_eq!(after_lost_write(RowNow::Gone, mine), LostWrite::Over);
        assert_eq!(after_lost_write(RowNow::Ended, mine), LostWrite::Over);
        assert_eq!(
            after_lost_write(
                RowNow::Open {
                    seq: 4,
                    half_conn: Some(mine.into()),
                    resume_by_ms: None,
                },
                mine
            ),
            LostWrite::Retry { seq: 4 },
            "the number moved for the other half: retry at the number read"
        );
        assert_eq!(
            after_lost_write(
                RowNow::Open {
                    seq: 5,
                    half_conn: Some("conn-2".into()),
                    resume_by_ms: Some(9),
                },
                mine
            ),
            LostWrite::GiveUp {
                seq: 5,
                resume_by_ms: Some(9)
            },
            "another connection holds the half"
        );
        assert_eq!(
            after_lost_write(
                RowNow::Open {
                    seq: 6,
                    half_conn: None,
                    resume_by_ms: Some(7),
                },
                mine
            ),
            LostWrite::GiveUp {
                seq: 6,
                resume_by_ms: Some(7)
            },
            "the half is away"
        );
    }
}
