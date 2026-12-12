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
//! record (P2b): one that passes every check commits at the next
//! `attach_seq`, the pod rebuilds what it holds of the session, and the
//! device hears `rc:tunnel.resumed`; any other is refused. A forward request
//! that comes while the exit is away waits for the exit's claim. The hello's
//! registration read ends the records naming the device that it did not
//! claim. The pod that holds a waiting half ends the session at `resume_by`,
//! and a sweep ends the records no pod holds. Each end the server decides
//! asks the exit to close its connection, and never the client (#4542).
//!
//! **What a pod holds.** One [`Kept`] entry per kept session it holds a half
//! of ([`NetworkState::tunnel_kept`]), each half named by the connection that
//! holds it. Every change to an entry is synchronous, under its one guard; no
//! guard is held across an `.await` (R4: read owned values out first, a guard
//! inside an `Option` or a tuple included). A guard here may be held while
//! touching `tunnel_clients_by_session` and the by-target and by-origin
//! indexes, never the reverse. A teardown never waits on MongoDB: its record
//! write is spawned. The hello's claims await theirs: they decide the answer.
//!
//! **Fencing.** Every write a pod decides carries the `attach_seq` it holds,
//! and a write on a half the connection that held it, so a late write from an
//! older connection or pod matches nothing. A write that matched nothing reads
//! the record again ([`after_lost_write`]) and gives up only what its
//! connection held.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bson::{DateTime, oid::ObjectId};
use futures::StreamExt;
use roomler_ai_remote_control::models::{
    OsKind, RelayMode, TunnelAuditEvent, TunnelAuditKind, TunnelEndSource, TunnelOpenerKind,
    TunnelSessionClient, TunnelSessionExit, TunnelSessionRecord,
};
use roomler_ai_remote_control::signaling::{
    ClientMsg, CloseReason, KeptRole, KeptTunnel, ServerMsg,
};
use roomler_ai_services::dao::tunnel_session::{EndFence, HalfKey};
use roomler_core::{AgentCtx, ServerEnded, SocketQueue, TunnelWindow};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use tunnel_core::policy::{Principal, ProtocolKind};
use tunnel_core::transport::TRANSPORT_QUIC_V1;

use crate::NetworkState;
use crate::agent_socket::ClientSessions;
use crate::tunnel::{OriginQueue, Originator, Pushed, TunnelSession, unindex_session_target};

/// The most records one sweep cycle ends; the next cycle reads on.
const SWEEP_LIMIT: i64 = 200;
/// The most of a removed device's open records a removal reads, per half.
const REMOVED_LIMIT: i64 = 256;
/// R2 — one deadline for all of a hello's tunnel claims, which hold the read
/// loop until they are answered. FR-138's claims take no deadline (`remote`'s
/// `on_hello` awaits each in turn); these do, so a slow read adds at most
/// this much to a hello: a claim not answered by then is refused there. A
/// device's first keepalive ping goes 25 s after its hello and may wait 20 s
/// for its pong, so this trips no timer of the device.
pub const CLAIM_DEADLINE: Duration = Duration::from_secs(5);
/// How many of a hello's claims read their records at once.
pub const CLAIMS_AT_ONCE: usize = 8;
/// How long a device's removal waits on ending its kept sessions
/// ([`end_removed`]).
pub const REMOVAL_BUDGET: Duration = Duration::from_secs(5);
/// P2b — how long past [`CLAIM_DEADLINE`] a hello waits for the commits its
/// claims started. A commit still running then answers its own claim.
pub const ANSWER_GRACE: Duration = Duration::from_secs(2);
/// The most open records one hello's registration read ends.
const REGISTRATION_LIMIT: i64 = 256;
/// How long the newest-connection gate waits on the device's presence.
const PRESENCE_READ_BUDGET: Duration = Duration::from_millis(250);
/// O2 — the claims on this pod that found the session's other half attached
/// on another pod.
static SPLIT_CLAIMS: AtomicU64 = AtomicU64::new(0);

/// O2's counter: the claims on this pod that found the session's other half
/// attached on another pod.
pub fn split_claims() -> u64 {
    SPLIT_CLAIMS.load(Ordering::Relaxed)
}

/// One half of a kept session, as this pod holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Half {
    pub agent_id: ObjectId,
    /// The connection (`AgentCtx::conn_id`) that holds the half on this
    /// pod; none while it is away.
    pub conn: Option<String>,
}

/// What this pod holds for one kept session. A candidate (`live` false)
/// from the open until its record is inserted; a candidate that never goes
/// live is not kept, and goes with its session.
#[derive(Debug, Clone)]
pub struct Kept {
    pub tenant_id: ObjectId,
    pub owner_user_id: ObjectId,
    /// The opening device.
    pub client: Half,
    /// The target device.
    pub exit: Half,
    /// The record exists.
    pub live: bool,
    /// The `attach_seq` this pod last wrote or read.
    pub seq: i64,
    /// When the session ends unless claimed (ms), while a half is away.
    pub resume_by_ms: Option<i64>,
    /// When the record's retention runs out while whole (ms, O7 b): the
    /// TTL may have reaped it, so a drop from then on takes today's path.
    pub whole_until_ms: i64,
    /// The opening connection's window and end flag, read when the exit
    /// says ready.
    client_window: TunnelWindow,
    client_ended: ServerEnded,
    /// What the close's audit names when no client half is left to write it.
    client_version: String,
    client_os: OsKind,
    /// The forward requests held while the exit is away (P2b).
    pub held: HeldRequests<HeldForward>,
}

impl Kept {
    /// P2b — the entry a claim makes when this pod holds none for the session
    /// (after a roll, the first claim on the survivor): both halves away
    /// until claimed, at the record's number and `resume_by`, the opener's
    /// version and OS as its device row names them at the claim.
    fn from_row(row: &TunnelSessionRecord, opener: &Opener) -> Self {
        Self {
            tenant_id: row.tenant_id,
            owner_user_id: row.owner_user_id,
            client: Half {
                agent_id: row.client.id,
                conn: None,
            },
            exit: Half {
                agent_id: row.exit.agent_id,
                conn: None,
            },
            live: true,
            seq: row.attach_seq,
            resume_by_ms: row.resume_by.map(|d| d.timestamp_millis()),
            whole_until_ms: i64::MAX,
            client_window: TunnelWindow::default(),
            client_ended: ServerEnded::default(),
            client_version: opener.version.clone(),
            client_os: opener.os,
            held: HeldRequests::default(),
        }
    }
}

/// The opener's device as its row reads at a claim: the subject's owner, and
/// what the close's audit names.
#[derive(Debug, Clone)]
struct Opener {
    owner: ObjectId,
    version: String,
    os: OsKind,
}

/// FR-158 P2b — a forward request a kept session holds while its exit is
/// away: what the forward path needs to decide it again once the exit's claim
/// is in ([`crate::tunnel::replay_forward`]).
#[derive(Clone)]
pub struct HeldForward {
    pub proto: ProtocolKind,
    pub flow_id: u32,
    pub dst_host: String,
    pub dst_port: u16,
    /// The originator as the request found it on its connection (owned).
    pub orig: Originator,
    pub session: TunnelSession,
}

impl std::fmt::Debug for HeldForward {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldForward")
            .field("session", &self.session.tunnel_session_id)
            .field("flow_id", &self.flow_id)
            .field("proto", &self.proto)
            .finish()
    }
}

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
    k.transport == TRANSPORT_QUIC_V1
        && k.live
        && k.opened_by_agent
        && k.client_window > 0
        && k.exit_window > 0
        && !k.server_ended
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

impl RowView {
    fn of(r: &TunnelSessionRecord) -> Self {
        Self {
            tenant_id: r.tenant_id,
            client_is_agent: r.client.kind == TunnelOpenerKind::Agent,
            client_id: r.client.id,
            exit_agent_id: r.exit.agent_id,
            attach_seq: r.attach_seq,
            ended: r.ended_at.is_some(),
            resume_by_ms: r.resume_by.map(|d| d.timestamp_millis()),
        }
    }
}

/// How the server answers one claim that a window lets it read: refused with
/// nothing written, refused with the record ended at the number read, or
/// resumed; or the fact the answer needs next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimAnswer {
    /// Refused, and nothing is written.
    Refuse,
    /// Refused, and the record ends at `seq` (`end_source: claim`); its other
    /// half on this pod is told.
    RefuseAndEnd { seq: i64 },
    /// Resumed: the claim commits at the number after `seq`.
    Resume { seq: i64 },
    /// The answer needs this fact first.
    Need(ClaimFact),
}

/// A fact a claim's answer may need beyond its record, read only once every
/// check before it has passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimFact {
    /// This connection is still the device's newest.
    Newest,
    /// Neither device has been removed.
    Devices,
    /// The exit's org still admits the opener toward the exit.
    Policy,
}

/// The facts read so far for one claim; `None` until read. R3: a fact that
/// cannot be read is read as `false`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClaimFacts {
    pub newest: Option<bool>,
    pub devices_live: Option<bool>,
    pub admitted: Option<bool>,
}

/// Decide one claim from its record. `read` is `Err` when the read failed or
/// ran out of time, `Ok(None)` when there is no record. R3: deny by default
/// at every step; the role the claim names is checked against the record,
/// never trusted.
pub fn decide_claim(
    read: Result<Option<RowView>, ()>,
    claim: KeptTunnel,
    device: ObjectId,
    tenant: ObjectId,
    now_ms: i64,
    facts: &ClaimFacts,
) -> ClaimAnswer {
    let Ok(Some(row)) = read else {
        return ClaimAnswer::Refuse;
    };
    if row.tenant_id != tenant {
        return ClaimAnswer::Refuse;
    }
    let names_this_device = match claim.role {
        KeptRole::Client => row.client_is_agent && row.client_id == device,
        KeptRole::Exit => row.exit_agent_id == device,
        KeptRole::Unknown => false,
    };
    if !names_this_device || row.ended {
        return ClaimAnswer::Refuse;
    }
    let seq = row.attach_seq;
    // The newest-connection gate, before any write: a displaced connection's
    // claims never write. R6: at a hand-over's `act`, the new socket's hello
    // comes while the old socket still holds the half; the new connection is
    // the device's newest, so its claim goes on, and the old socket's later
    // writes carry the old connection and number and lose.
    match facts.newest {
        None => return ClaimAnswer::Need(ClaimFact::Newest),
        Some(false) => return ClaimAnswer::Refuse,
        Some(true) => {}
    }
    if row.resume_by_ms.is_some_and(|by| by <= now_ms) {
        // FR-138's rule: a claim past `resume_by` is refused, and the record
        // ends at the number read.
        return ClaimAnswer::RefuseAndEnd { seq };
    }
    // The open's own checks, again: neither device removed.
    match facts.devices_live {
        None => return ClaimAnswer::Need(ClaimFact::Devices),
        Some(false) => return ClaimAnswer::RefuseAndEnd { seq },
        Some(true) => {}
    }
    // The exit's org still admits the opener toward the exit (O3).
    match facts.admitted {
        None => ClaimAnswer::Need(ClaimFact::Policy),
        Some(false) => ClaimAnswer::RefuseAndEnd { seq },
        Some(true) => ClaimAnswer::Resume { seq },
    }
}

/// The terminate a refused claim is answered with: it asks an exit to close
/// the session's connection, and never a client. The claim names its role,
/// so the flag needs no record.
pub fn refusal(session_id: ObjectId, role: KeptRole) -> ServerMsg {
    ServerMsg::TunnelTerminate {
        session_id,
        reason: CloseReason::ServerTerminated,
        close_connection: role == KeptRole::Exit,
    }
}

/// The terminate the exit of a session the server ends itself gets.
pub fn exit_end_terminate(session_id: ObjectId) -> ServerMsg {
    ServerMsg::TunnelTerminate {
        session_id,
        reason: CloseReason::ServerTerminated,
        close_connection: true,
    }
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
    match now {
        RowNow::Gone | RowNow::Ended => LostWrite::Over,
        RowNow::Open {
            seq,
            half_conn,
            resume_by_ms,
        } => {
            if half_conn.as_deref() == Some(my_conn) {
                LostWrite::Retry { seq }
            } else {
                LostWrite::GiveUp { seq, resume_by_ms }
            }
        }
    }
}

fn now_ms() -> i64 {
    DateTime::now().timestamp_millis()
}

/// The wire word of a close reason, as a record stores it.
fn word(reason: CloseReason) -> String {
    serde_json::to_value(reason)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// How a spawned end is fenced (owned, for the task).
#[derive(Debug, Clone)]
enum Fence {
    Asked,
    Decided {
        seq: i64,
        half: Option<(HalfKey, String)>,
    },
}

/// End a record from a spawned task: a teardown never waits on MongoDB.
fn spawn_end(
    state: &NetworkState,
    session_id: ObjectId,
    fence: Fence,
    reason: Option<CloseReason>,
    source: TunnelEndSource,
) {
    let state = state.clone();
    tokio::spawn(async move {
        let fence = match &fence {
            Fence::Asked => EndFence::Asked,
            Fence::Decided { seq, half } => EndFence::Decided {
                seq: *seq,
                half: half.as_ref().map(|(h, c)| (*h, c.as_str())),
            },
        };
        let reason = reason.map(word);
        if let Err(e) = state
            .tunnel_sessions
            .end(
                session_id,
                fence,
                reason.as_deref(),
                source,
                DateTime::now(),
            )
            .await
        {
            warn!(session = %session_id, %e, source = source.as_str(), "tunnel session end not recorded");
        }
    });
}

/// At the open (`handle_tunnel_open`, right after the by-target index): a
/// candidate entry for a session that may be kept, quic-v1 and opened by a
/// device whose connection holds a window. It is kept once its exit says
/// ready ([`on_quic_ready`]).
pub fn track_open(
    state: &NetworkState,
    orig: &Originator,
    session_id: ObjectId,
    exit: ObjectId,
    transport: &str,
) {
    let Principal::Agent(client) = orig.principal else {
        return;
    };
    if transport != TRANSPORT_QUIC_V1 || orig.tunnel_window.get() == 0 || orig.server_ended.get() {
        return;
    }
    state.tunnel_kept.insert(
        session_id,
        Kept {
            tenant_id: orig.tenant_id,
            owner_user_id: orig.owner_user_id,
            client: Half {
                agent_id: client,
                conn: Some(orig.conn_id.clone()),
            },
            exit: Half {
                agent_id: exit,
                conn: None,
            },
            live: false,
            seq: 0,
            resume_by_ms: None,
            whole_until_ms: i64::MAX,
            client_window: orig.tunnel_window.clone(),
            client_ended: orig.server_ended.clone(),
            client_version: orig.client_version.clone(),
            client_os: orig.client_os,
            held: HeldRequests::default(),
        },
    );
}

/// The exit said `rc:tunnel.quic.ready`: the session is live. When `ctx` is
/// the candidate's exit and both connections hold a window, the record's
/// insert is spawned (the exit's handler runs under its connection's lock and
/// must not wait on MongoDB) and the caller relays the frame at once. A
/// candidate that is not kept goes, and its session takes today's path.
pub fn on_quic_ready(state: &NetworkState, ctx: &AgentCtx, session_id: ObjectId) {
    let row = {
        let Some(mut k) = state.tunnel_kept.get_mut(&session_id) else {
            return;
        };
        if k.live || k.exit.conn.is_some() || k.exit.agent_id != ctx.agent_id {
            return;
        }
        let kept = keepable(Keepable {
            transport: TRANSPORT_QUIC_V1,
            live: true,
            opened_by_agent: true,
            client_window: k.client_window.get(),
            exit_window: ctx.tunnel.window.get(),
            server_ended: ctx.server_ended.get() || k.client_ended.get(),
        });
        if !kept {
            drop(k);
            state.tunnel_kept.remove_if(&session_id, |_, k| !k.live);
            return;
        }
        k.exit.conn = Some(ctx.conn_id.clone());
        let now = DateTime::now();
        k.whole_until_ms = now.timestamp_millis() + TunnelSessionRecord::WHOLE_RETENTION_MS;
        let pod = state.pod.pod_id.clone();
        TunnelSessionRecord {
            id: session_id,
            tenant_id: k.tenant_id,
            client: TunnelSessionClient {
                kind: TunnelOpenerKind::Agent,
                id: k.client.agent_id,
                conn: k.client.conn.clone(),
                pod: Some(pod.clone()),
                attached_at: now,
                detached_at: None,
            },
            exit: TunnelSessionExit {
                agent_id: k.exit.agent_id,
                conn: Some(ctx.conn_id.clone()),
                pod: Some(pod),
                attached_at: now,
                detached_at: None,
            },
            owner_user_id: k.owner_user_id,
            transport: TRANSPORT_QUIC_V1.to_string(),
            attach_seq: 0,
            detached_at: None,
            resume_by: None,
            created_at: now,
            ended_at: None,
            end_reason: None,
            end_source: None,
            expires_at: DateTime::from_millis(k.whole_until_ms),
        }
    };
    let state = state.clone();
    let conn = ctx.conn_id.clone();
    tokio::spawn(async move { inserted(&state, row, conn).await });
}

/// The insert's landing: the candidate becomes kept if its entry is still
/// there. An insert that lands after its entry has gone (the session ended
/// meanwhile) ends the record at once; a failed insert leaves the session on
/// today's path.
async fn inserted(state: &NetworkState, row: TunnelSessionRecord, conn: String) {
    let session_id = row.id;
    match state.tunnel_sessions.insert(&row).await {
        Ok(_) => {
            let gone = match state.tunnel_kept.get_mut(&session_id) {
                None => true,
                Some(mut k) => {
                    if !k.live && k.exit.conn.as_deref() == Some(conn.as_str()) {
                        k.live = true;
                    }
                    false
                }
            };
            if gone
                && let Err(e) = state
                    .tunnel_sessions
                    .end(
                        session_id,
                        EndFence::Decided { seq: 0, half: None },
                        None,
                        TunnelEndSource::Drop,
                        DateTime::now(),
                    )
                    .await
            {
                warn!(session = %session_id, %e, "tunnel session record of an ended session not ended");
            }
        }
        Err(e) => {
            warn!(session = %session_id, %e, "tunnel session record not inserted: the session is not kept");
            state.tunnel_kept.remove_if(&session_id, |_, k| !k.live);
        }
    }
}

/// What a teardown does with one session of its connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Teardown {
    /// Not kept: today's path.
    Today,
    /// Detached: the session goes on, and nothing is sent.
    Detached,
    /// Another connection holds the half: this teardown leaves it alone.
    LeftAlone,
}

/// E6 — the opener's socket teardown, for one session of its connection
/// (`teardown_agent_originated_sessions`). A kept session whose client half
/// this connection holds, with a window and not ended by the server, is
/// detached: the half's connection cleared, `resume_by` set, its reply path
/// and by-origin index dropped (the by-target index stays: the exit is still
/// attached), the record's detach spawned and the timer armed. Nothing is
/// sent. A kept session this connection holds without a window, or that the
/// server ended, ends: its record ends fenced (`drop` or `removed`) and the
/// caller's today's lines tell the exit. One whose record's retention ran out
/// while whole (O7 b) takes today's path and writes nothing. A half another
/// connection holds is left alone, also one it took while this teardown
/// decided ([`end_client_entry`]).
pub fn on_client_teardown(
    state: &NetworkState,
    orig: &Originator,
    session_id: ObjectId,
) -> Teardown {
    client_teardown(
        state,
        orig.tunnel_window.get(),
        orig.server_ended.get(),
        &orig.conn_id,
        session_id,
    )
}

/// [`on_client_teardown`] from the connection's window, end flag and id: a
/// claim whose connection closed before the session reached that
/// connection's map runs it too ([`claimed_conn_gone`]).
fn client_teardown(
    state: &NetworkState,
    window: u32,
    ended: bool,
    conn: &str,
    session_id: ObjectId,
) -> Teardown {
    let now = now_ms();
    let (seq, resume_by) = {
        let Some(mut k) = state.tunnel_kept.get_mut(&session_id) else {
            return Teardown::Today;
        };
        if !k.live {
            drop(k);
            state.tunnel_kept.remove_if(&session_id, |_, k| !k.live);
            return Teardown::Today;
        }
        if k.client.conn.as_deref() != Some(conn) {
            return Teardown::LeftAlone;
        }
        let expired = now >= k.whole_until_ms;
        if window == 0 || ended || expired {
            let seq = k.seq;
            drop(k);
            let (teardown, taken) = end_client_entry(&state.tunnel_kept, session_id, conn);
            if taken && !expired {
                spawn_end(
                    state,
                    session_id,
                    Fence::Decided {
                        seq,
                        half: Some((HalfKey::Client, conn.to_string())),
                    },
                    Some(CloseReason::ClientShutdown),
                    if ended {
                        TunnelEndSource::Removed
                    } else {
                        TunnelEndSource::Drop
                    },
                );
            }
            return teardown;
        }
        k.client.conn = None;
        let by = now + i64::from(window) * 1000;
        let resume_by = k.resume_by_ms.map_or(by, |r| r.min(by));
        k.resume_by_ms = Some(resume_by);
        // P2b: what this connection asked for while the exit was away goes
        // with it; nobody is left to answer.
        k.held.drop_conn(conn);
        state.tunnel_clients_by_session.remove(&session_id);
        unindex_session_target(
            &state.tunnel_sessions_by_origin_agent,
            k.client.agent_id,
            session_id,
        );
        (k.seq, resume_by)
    };
    info!(session = %session_id, resume_by_ms = resume_by, "tunnel session kept: its opener's control socket dropped");
    spawn_detach(
        state,
        session_id,
        HalfKey::Client,
        seq,
        conn.to_string(),
        now,
        now + i64::from(window) * 1000,
    );
    arm_timer(state, session_id, seq, resume_by);
    Teardown::Detached
}

/// The end of an entry whose client half this connection held when its
/// teardown read it, decided in one step under the entry's lock: the entry is
/// taken only while the half still names this connection. An entry whose
/// half another connection took meanwhile is left alone. An entry another end
/// took first is gone, and the session takes today's path. Whether it was
/// taken comes back beside the answer.
fn end_client_entry(
    kept: &dashmap::DashMap<ObjectId, Kept>,
    session_id: ObjectId,
    conn: &str,
) -> (Teardown, bool) {
    use dashmap::mapref::entry::Entry;
    match kept.entry(session_id) {
        Entry::Occupied(e) if e.get().client.conn.as_deref() == Some(conn) => {
            e.remove();
            (Teardown::Today, true)
        }
        Entry::Occupied(_) => (Teardown::LeftAlone, false),
        Entry::Vacant(_) => (Teardown::Today, false),
    }
}

/// E7 — the exit's socket teardown (`terminate_sessions_targeting_agent`),
/// before today's path. The device's set is taken out and each id decided
/// under its own entry's guard: a kept session this connection holds, with a
/// window and not ended by the server, detaches and stays out of the set (a
/// claim puts it back); one another connection holds goes back; one already
/// away stays out. One this connection holds without a window, or that the
/// server ended, loses its entry, its record ends fenced (`drop` or
/// `removed`), and it goes back. Today's path tells only an attached client,
/// so when the session's client half is away its close is audited here, once
/// the ids are back (#4706). One whose record's retention ran out while whole
/// (O7 b) goes back too, writing nothing. Every id that goes back takes
/// today's path, R3's grace included. Nothing changes while this pod keeps no
/// session.
pub fn on_exit_teardown(state: &NetworkState, ctx: &AgentCtx) {
    exit_teardown(
        &state.tunnel_kept,
        &state.tunnel_sessions_by_target_agent,
        state,
        ctx,
    );
}

/// [`on_exit_teardown`] on the pod's kept entries and the devices' by-target
/// sets, starting what it never waits for through `spawns`: the pod's state,
/// or a unit cell's record of it.
fn exit_teardown(
    kept: &dashmap::DashMap<ObjectId, Kept>,
    by_target: &dashmap::DashMap<ObjectId, HashSet<ObjectId>>,
    spawns: &impl Spawns,
    ctx: &AgentCtx,
) {
    if kept.is_empty() {
        return;
    }
    let agent = ctx.agent_id;
    let Some((_, ids)) = by_target.remove(&agent) else {
        return;
    };
    let now = now_ms();
    let window = ctx.tunnel.window.get();
    let ended = ctx.server_ended.get();
    let conn = ctx.conn_id.as_str();
    let mut back = HashSet::new();
    let mut detached = Vec::new();
    let mut today = Vec::new();
    for session_id in ids {
        let Some(mut k) = kept.get_mut(&session_id) else {
            back.insert(session_id);
            continue;
        };
        if !k.live || k.exit.agent_id != agent {
            let candidate = !k.live;
            drop(k);
            if candidate {
                kept.remove_if(&session_id, |_, k| !k.live);
            }
            back.insert(session_id);
            continue;
        }
        match k.exit.conn.as_deref() {
            Some(c) if c == conn => match exit_gone(&mut k, now, window, ended) {
                ExitGone::Detached { seq, by, resume_by } => {
                    detached.push((session_id, seq, by, resume_by));
                }
                ExitGone::Today { seq, expired } => {
                    today.push((session_id, seq, expired));
                    back.insert(session_id);
                }
            },
            Some(_) => {
                back.insert(session_id);
            }
            None => {}
        }
    }
    // The entries go before the ids go back: today's path keeps an id whose
    // entry is still there.
    let mut away = Vec::new();
    for (session_id, seq, expired) in today {
        let removed = kept.remove_if(&session_id, |_, k| k.exit.conn.as_deref() == Some(conn));
        if let Some((_, k)) = removed
            && !expired
        {
            spawns.end(
                session_id,
                Fence::Decided {
                    seq,
                    half: Some((HalfKey::Exit, conn.to_string())),
                },
                Some(CloseReason::ServerTerminated),
                if ended {
                    TunnelEndSource::Removed
                } else {
                    TunnelEndSource::Drop
                },
            );
            // Today's path tells only an attached client, whose own terminate
            // audits the close: with the client half away, the close is
            // audited here (#4706).
            if k.live && k.client.conn.is_none() {
                away.push((session_id, k));
            }
        }
    }
    if !back.is_empty() {
        by_target.entry(agent).or_default().extend(back);
    }
    // The closes are audited once the ids are back, as the detaches below
    // are started.
    for (session_id, k) in away {
        spawn_close_audit(spawns, session_id, &k);
    }
    for (session_id, seq, by, resume_by) in detached {
        info!(session = %session_id, resume_by_ms = resume_by, "tunnel session kept: its exit's control socket dropped");
        spawns.detach(session_id, HalfKey::Exit, seq, conn.to_string(), now, by);
        spawns.timer(session_id, seq, resume_by);
    }
}

/// What an exit's teardown decides, under the entry's guard, for a kept
/// session whose exit half its connection holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitGone {
    /// Detached for the window: the half's connection cleared and
    /// `resume_by` set; the record's detach and the timer follow.
    Detached { seq: i64, by: i64, resume_by: i64 },
    /// No window, the server ended the connection, or the record's retention
    /// ran out while whole: today's path.
    Today { seq: i64, expired: bool },
}

/// [`on_exit_teardown`]'s decision for one session whose exit half the
/// connection holds, made under the entry's guard; an exit's claim whose
/// connection closed meanwhile makes the same one ([`exit_claim_gone`]).
fn exit_gone(k: &mut Kept, now: i64, window: u32, ended: bool) -> ExitGone {
    let expired = now >= k.whole_until_ms;
    if window > 0 && !ended && !expired {
        k.exit.conn = None;
        let by = now + i64::from(window) * 1000;
        let resume_by = k.resume_by_ms.map_or(by, |r| r.min(by));
        k.resume_by_ms = Some(resume_by);
        ExitGone::Detached {
            seq: k.seq,
            by,
            resume_by,
        }
    } else {
        ExitGone::Today {
            seq: k.seq,
            expired,
        }
    }
}

/// What [`exit_claim_gone`] did.
#[derive(Debug)]
enum ClaimGone {
    /// Nothing: no entry, or the half is not that connection's (its
    /// teardown took it, or a newer connection holds it).
    Nothing,
    /// Detached, and its id out of the device's set; the record's detach and
    /// the timer follow.
    Detached { seq: i64, by: i64, resume_by: i64 },
    /// Taken out for today's path; the record's end follows unless
    /// `expired`.
    Taken {
        seq: i64,
        expired: bool,
        kept: Box<Kept>,
    },
}

/// An exit's claim whose connection `conn` has closed since the claim put
/// the half on it and back in the device's set: under the entry's guard,
/// the half is detached compare-and-set on `conn` ([`exit_gone`]), and its id
/// leaves the device's set; with no window, the entry is taken out,
/// compare-and-set on `conn` too. Nothing when the half is not `conn`'s.
/// Never awaits.
fn exit_claim_gone(
    kept: &dashmap::DashMap<ObjectId, Kept>,
    by_target: &dashmap::DashMap<ObjectId, HashSet<ObjectId>>,
    session_id: ObjectId,
    conn: &str,
    now: i64,
    window: u32,
    ended: bool,
) -> ClaimGone {
    let (seq, expired) = {
        let Some(mut k) = kept.get_mut(&session_id) else {
            return ClaimGone::Nothing;
        };
        if !k.live || k.exit.conn.as_deref() != Some(conn) {
            return ClaimGone::Nothing;
        }
        match exit_gone(&mut k, now, window, ended) {
            ExitGone::Detached { seq, by, resume_by } => {
                unindex_session_target(by_target, k.exit.agent_id, session_id);
                return ClaimGone::Detached { seq, by, resume_by };
            }
            ExitGone::Today { seq, expired } => (seq, expired),
        }
    };
    match kept.remove_if(&session_id, |_, k| k.exit.conn.as_deref() == Some(conn)) {
        Some((_, k)) => ClaimGone::Taken {
            seq,
            expired,
            kept: Box::new(k),
        },
        None => ClaimGone::Nothing,
    }
}

/// An exit's claim whose connection had closed when the claim's rebuild put
/// the half on it: what that connection's teardown does for a half it
/// holds, from [`exit_claim_gone`]'s decision. A detached half's record
/// detach is spawned and its timer armed. A half taken out for today's path
/// ends at once: its record fenced (`drop` or `removed`), then what the pod
/// holds of it, as an end the server decides ([`finish_entry`]).
fn exit_conn_gone(state: &NetworkState, who: &Claimant, session_id: ObjectId) {
    let now = now_ms();
    let conn = who.conn_id.as_str();
    let ended = who.ended.get();
    match exit_claim_gone(
        &state.tunnel_kept,
        &state.tunnel_sessions_by_target_agent,
        session_id,
        conn,
        now,
        who.window.get(),
        ended,
    ) {
        ClaimGone::Nothing => {}
        ClaimGone::Detached { seq, by, resume_by } => {
            info!(session = %session_id, resume_by_ms = resume_by, "tunnel session kept: its exit's control socket dropped during its claim");
            spawn_detach(
                state,
                session_id,
                HalfKey::Exit,
                seq,
                conn.to_string(),
                now,
                by,
            );
            arm_timer(state, session_id, seq, resume_by);
        }
        ClaimGone::Taken { seq, expired, kept } => {
            if !expired {
                spawn_end(
                    state,
                    session_id,
                    Fence::Decided {
                        seq,
                        half: Some((HalfKey::Exit, conn.to_string())),
                    },
                    Some(CloseReason::ServerTerminated),
                    if ended {
                        TunnelEndSource::Removed
                    } else {
                        TunnelEndSource::Drop
                    },
                );
            }
            finish_entry(state, session_id, *kept, false);
        }
    }
}

/// `terminate_agent_sessions_now`'s split: the ids with a kept entry stay in
/// the device's set (a late R3 timer never ends or unindexes a kept
/// session); the rest are ended by today's path, a candidate's entry with
/// them.
pub fn split_kept(
    state: &NetworkState,
    ids: HashSet<ObjectId>,
) -> (HashSet<ObjectId>, Vec<ObjectId>) {
    let mut kept = HashSet::new();
    let mut ended = Vec::new();
    for session_id in ids {
        if state.tunnel_kept.get(&session_id).is_some_and(|k| k.live) {
            kept.insert(session_id);
        } else {
            state.tunnel_kept.remove_if(&session_id, |_, k| !k.live);
            ended.push(session_id);
        }
    }
    (kept, ended)
}

/// A device's frame as a tunnel exit, before it is relayed: its
/// `rc:tunnel.quic.ready` keeps the session ([`on_quic_ready`]), and its own
/// terminate ends a kept one ([`asked_end`]). Whether the frame was consumed
/// here: an exit's own end of a kept session whose client is away ends the
/// session here, and with no client to tell, nothing is relayed; one whose
/// exit half is away is told to its attached client there. Every other frame
/// is relayed as today.
pub fn on_exit_frame(state: &NetworkState, ctx: &AgentCtx, msg: &ClientMsg) -> bool {
    match msg {
        ClientMsg::TunnelQuicReady { session_id, .. } => {
            on_quic_ready(state, ctx, *session_id);
            false
        }
        ClientMsg::TunnelTerminate { session_id, reason } => asked_end(
            state,
            *session_id,
            ctx.agent_id,
            TunnelEndSource::Exit,
            *reason,
        ),
        _ => false,
    }
}

/// Whether a device's own end of a kept session ends it where it is decided:
/// an exit's end of a live session whose client is away. No client answers
/// it, and there is no client to relay it to.
fn ends_where_asked(source: TunnelEndSource, k: &Kept) -> bool {
    source == TunnelEndSource::Exit && k.live && k.client.conn.is_none()
}

/// E5 and E10 — an end a session's own device asked for: the opener's
/// terminate (`Client`) or the exit's (`Exit`). A kept session's entry goes
/// and its record ends at any number; the caller's today's lines follow. An
/// exit's end of a kept session whose client is away ends the session here:
/// no client answers it, so its index entry and the close's audit are done
/// here, and with no client to tell, the caller relays nothing. An exit's end
/// of a kept session whose exit half is away while its client is attached
/// here is told to that client here (P2b), and the caller relays nothing
/// either. The held forward requests are refused once the session has ended.
/// Whether the frame was consumed here.
pub fn asked_end(
    state: &NetworkState,
    session_id: ObjectId,
    by: ObjectId,
    source: TunnelEndSource,
    reason: CloseReason,
) -> bool {
    let removed = state
        .tunnel_kept
        .remove_if(&session_id, |_, k| match source {
            TunnelEndSource::Exit => k.exit.agent_id == by,
            _ => k.client.agent_id == by,
        });
    let Some((_, mut k)) = removed else {
        return false;
    };
    if !k.live {
        return false;
    }
    spawn_end(state, session_id, Fence::Asked, Some(reason), source);
    let here = ends_where_asked(source, &k);
    if here {
        unindex_session_target(
            &state.tunnel_sessions_by_target_agent,
            k.exit.agent_id,
            session_id,
        );
        spawn_close_audit(state, session_id, &k);
    }
    let mut consumed = here;
    // P2b: an exit's end of a kept session whose exit half is away, while its
    // client is attached here: the client is told here, with the exit's
    // reason, as an exit's end is told to its client, and nothing is relayed.
    if source == TunnelEndSource::Exit && k.exit.conn.is_none() && k.client.conn.is_some() {
        reply_path_push(
            state,
            session_id,
            ServerMsg::TunnelTerminate {
                session_id,
                reason,
                close_connection: false,
            },
        );
        consumed = true;
    }
    // After the end, the session is gone: what it held is refused as a
    // request for a missing session.
    spawn_refuse_held(k.held.take());
    consumed
}

/// End what this pod holds of a kept session whose entry was taken out, and
/// whose end the server decided: take it out of the exit's set; when
/// `tell_exit`, ask the exit device to close the session's connection,
/// attached here or not (a device back on this pod without a claim is told
/// too); tell an attached client, without that flag; and write the close's
/// audit when no client half is left to write it (an attached client
/// answers with its own terminate, whose path writes it). P2b: then each held
/// forward request is refused as a request for a missing session, after the
/// client's terminate. Never awaits.
fn finish_entry(state: &NetworkState, session_id: ObjectId, mut k: Kept, tell_exit: bool) {
    // FR-163 P2 — the session's flows end with it.
    state.tunnel_flows.end_session(session_id);
    if k.exit.conn.is_some() {
        unindex_session_target(
            &state.tunnel_sessions_by_target_agent,
            k.exit.agent_id,
            session_id,
        );
    }
    if tell_exit {
        let _ = state
            .fleet
            .rc_hub
            .send_to_agent(k.exit.agent_id, exit_end_terminate(session_id));
    }
    if k.client.conn.is_some() {
        reply_path_push(state, session_id, client_terminate(session_id));
    } else if k.live {
        spawn_close_audit(state, session_id, &k);
    }
    spawn_refuse_held(k.held.take());
}

/// The one place P2b inserts a client's reply path: the claiming
/// connection's queue, for the session's frames, as the open inserts it.
fn reply_path_insert(state: &NetworkState, session_id: ObjectId, queue: OriginQueue) {
    state.tunnel_clients_by_session.insert(session_id, queue);
}

/// The one place P2b pushes into a client's reply path. The push returns at
/// once ([`OriginQueue::send`]), so a teardown's path never waits on it;
/// whether it was queued.
fn reply_path_push(state: &NetworkState, session_id: ObjectId, msg: ServerMsg) -> bool {
    let queue = state
        .tunnel_clients_by_session
        .get(&session_id)
        .map(|e| e.value().clone());
    queue.is_some_and(|q| q.send(msg) == Pushed::Queued)
}

/// Refuse held forward requests as requests for a missing session, in order,
/// from a spawned task: queued after whatever the caller queued first (the
/// client's terminate) on the same connection.
fn spawn_refuse_held(held: Vec<HeldForward>) {
    if held.is_empty() {
        return;
    }
    tokio::spawn(async move {
        for h in &held {
            crate::tunnel::refuse_held_forward(h).await;
        }
    });
}

/// P2b — a forward request on a kept session whose exit is away is held in
/// the session's entry until the exit's claim, while `resume_by` is ahead,
/// and only from the connection that holds the client half. Decided under the
/// entry's guard, dropped before any await: the request's connection runs
/// every frame under its lock, so nothing waits here. `false`: the request
/// goes on as today (no entry, the exit attached, the window past, another
/// connection, or the cap reached).
pub fn hold_forward(
    state: &NetworkState,
    orig: &Originator,
    session: &TunnelSession,
    proto: ProtocolKind,
    flow_id: u32,
    dst_host: &str,
    dst_port: u16,
) -> bool {
    let sid = session.tunnel_session_id;
    let Some(mut k) = state.tunnel_kept.get_mut(&sid) else {
        return false;
    };
    let waiting = k.live
        && k.exit.conn.is_none()
        && k.client.conn.as_deref() == Some(orig.conn_id.as_str())
        && k.resume_by_ms.is_some_and(|by| by > now_ms());
    if !waiting {
        return false;
    }
    let held = HeldForward {
        proto,
        flow_id,
        dst_host: dst_host.to_string(),
        dst_port,
        orig: orig.clone(),
        session: session.clone(),
    };
    match k.held.hold(&orig.conn_id, held) {
        Ok(()) => true,
        Err(_) => {
            drop(k);
            info!(session = %sid, %flow_id, "tunnel forward not held: the session holds {MAX_HELD} already");
            false
        }
    }
}

/// The `PeerClose` audit of a kept session that ended while its client half
/// was away.
fn spawn_close_audit(spawns: &impl Spawns, session_id: ObjectId, k: &Kept) {
    spawns.audit(peer_close_event(
        k.tenant_id,
        session_id,
        k.client.agent_id,
        k.exit.agent_id,
        k.owner_user_id,
        k.client_version.clone(),
        k.client_os,
    ));
}

/// The `PeerClose` audit of a claimed client half that no connection's map
/// holds, named as a closing connection's teardown names a session in its
/// map: the claimant as the opener, its owner, version and OS.
fn peer_close(row: &TunnelSessionRecord, who: &Claimant) -> TunnelAuditEvent {
    peer_close_event(
        row.tenant_id,
        row.id,
        who.agent_id,
        row.exit.agent_id,
        who.owner_user_id,
        who.version.clone(),
        who.os,
    )
}

/// A device-opened session's `PeerClose` audit event.
fn peer_close_event(
    tenant_id: ObjectId,
    session_id: ObjectId,
    origin_agent_id: ObjectId,
    agent_id: ObjectId,
    user_id: ObjectId,
    client_version: String,
    client_os: OsKind,
) -> TunnelAuditEvent {
    TunnelAuditEvent {
        id: None,
        tenant_id,
        tunnel_session_id: session_id,
        tunnel_client_id: None,
        origin_agent_id: Some(origin_agent_id),
        agent_id,
        user_id,
        at: DateTime::now(),
        kind: TunnelAuditKind::PeerClose,
        flow_id: None,
        dst_host: None,
        dst_port: None,
        bytes_in: 0,
        bytes_out: 0,
        message_count: 0,
        duration_ms: None,
        relay: RelayMode::Direct,
        client_src_ip: None,
        agent_src_port: None,
        client_version,
        client_os,
        reason: None,
    }
}

/// Append an audit event from a spawned task: a teardown never waits on it.
fn spawn_audit(state: &NetworkState, event: TunnelAuditEvent) {
    let state = state.clone();
    tokio::spawn(async move {
        let _ = state.tunnel_audit.append(&event).await;
    });
}

/// The record's detach, from a spawned task; one that matched nothing reads
/// the record again ([`lost_detach`]).
fn spawn_detach(
    state: &NetworkState,
    session_id: ObjectId,
    half: HalfKey,
    seq: i64,
    conn: String,
    at_ms: i64,
    by_ms: i64,
) {
    let state = state.clone();
    tokio::spawn(async move {
        let (at, by) = (DateTime::from_millis(at_ms), DateTime::from_millis(by_ms));
        match state
            .tunnel_sessions
            .detach(session_id, half, seq, &conn, at, by)
            .await
        {
            Ok(true) => {}
            Ok(false) => lost_detach(&state, session_id, half, seq, &conn, at, by).await,
            Err(e) => {
                warn!(session = %session_id, %e, "tunnel session detach not recorded: the pod's timer still ends it at resume_by");
            }
        }
    });
}

/// What a teardown or an end starts and never waits for, each in a task of
/// its own: a record's end or detach, an audit, and the timer for
/// `resume_by`. The pod's state starts them; a unit cell records them.
trait Spawns {
    /// The record's end ([`spawn_end`]).
    fn end(
        &self,
        session_id: ObjectId,
        fence: Fence,
        reason: Option<CloseReason>,
        source: TunnelEndSource,
    );
    /// An audit event ([`spawn_audit`]).
    fn audit(&self, event: TunnelAuditEvent);
    /// The record's detach ([`spawn_detach`]).
    fn detach(
        &self,
        session_id: ObjectId,
        half: HalfKey,
        seq: i64,
        conn: String,
        at_ms: i64,
        by_ms: i64,
    );
    /// The pod's timer for `resume_by` ([`arm_timer`]).
    fn timer(&self, session_id: ObjectId, seq: i64, resume_by_ms: i64);
}

impl Spawns for NetworkState {
    fn end(
        &self,
        session_id: ObjectId,
        fence: Fence,
        reason: Option<CloseReason>,
        source: TunnelEndSource,
    ) {
        spawn_end(self, session_id, fence, reason, source);
    }

    fn audit(&self, event: TunnelAuditEvent) {
        spawn_audit(self, event);
    }

    fn detach(
        &self,
        session_id: ObjectId,
        half: HalfKey,
        seq: i64,
        conn: String,
        at_ms: i64,
        by_ms: i64,
    ) {
        spawn_detach(self, session_id, half, seq, conn, at_ms, by_ms);
    }

    fn timer(&self, session_id: ObjectId, seq: i64, resume_by_ms: i64) {
        arm_timer(self, session_id, seq, resume_by_ms);
    }
}

/// A detach that matched nothing (§1.7's table): the session is over, or
/// the number moved for the other half's claim (retried once at the number
/// read), or the half moved elsewhere (given up, silently; the other half,
/// when this pod holds it, adopts the record's number and `resume_by`). A
/// give-up takes the entry only by compare-and-set ([`gives_up`]).
async fn lost_detach(
    state: &NetworkState,
    session_id: ObjectId,
    half: HalfKey,
    lost_seq: i64,
    conn: &str,
    at: DateTime,
    by: DateTime,
) {
    let now = match state.tunnel_sessions.get(session_id).await {
        Ok(None) => RowNow::Gone,
        Ok(Some(r)) if r.ended_at.is_some() => RowNow::Ended,
        Ok(Some(r)) => RowNow::Open {
            seq: r.attach_seq,
            half_conn: match half {
                HalfKey::Client => r.client.conn,
                HalfKey::Exit => r.exit.conn,
            },
            resume_by_ms: r.resume_by.map(|d| d.timestamp_millis()),
        },
        Err(e) => {
            warn!(session = %session_id, %e, "tunnel session record unreadable after a lost detach");
            return;
        }
    };
    match after_lost_write(now, conn) {
        LostWrite::Over => {
            if let Some((_, k)) = state.tunnel_kept.remove(&session_id) {
                finish_entry(state, session_id, k, true);
            }
        }
        LostWrite::Retry { seq } => {
            if let Ok(true) = state
                .tunnel_sessions
                .detach(session_id, half, seq, conn, at, by)
                .await
            {
                adopt(state, session_id, seq, None);
            }
        }
        LostWrite::GiveUp { seq, resume_by_ms } => {
            let holds_other = state
                .tunnel_kept
                .get(&session_id)
                .is_some_and(|k| match half {
                    HalfKey::Client => k.exit.conn.is_some(),
                    HalfKey::Exit => k.client.conn.is_some(),
                });
            if holds_other {
                adopt(state, session_id, seq, resume_by_ms);
            } else {
                state
                    .tunnel_kept
                    .remove_if(&session_id, |_, k| gives_up(k, half, lost_seq));
            }
        }
    }
}

/// A lost detach gives its entry up only while the entry is as the detach
/// left it: the half is still away, and the entry's number is no newer than
/// the one the lost write was made at (§1.3). Anything newer on this pod
/// keeps the entry.
fn gives_up(k: &Kept, half: HalfKey, lost_seq: i64) -> bool {
    let h = match half {
        HalfKey::Client => &k.client,
        HalfKey::Exit => &k.exit,
    };
    h.conn.is_none() && k.seq <= lost_seq
}

/// The number and `resume_by` an entry holds once it adopts the record's as
/// a lost write read them: `held` is the entry's, `read` the record's.
pub fn adopted(held: (i64, Option<i64>), read: (i64, Option<i64>)) -> (i64, Option<i64>) {
    // Only upward: a claim on this pod can raise the entry's number between
    // the record's read and this adopt, and that number stands.
    if read.0 < held.0 {
        return held;
    }
    (read.0, read.1.or(held.1))
}

/// The entry takes the record's number (and `resume_by`, when given), and
/// its timer is armed at the number it now holds.
fn adopt(state: &NetworkState, session_id: ObjectId, seq: i64, resume_by_ms: Option<i64>) {
    let due = {
        let Some(mut k) = state.tunnel_kept.get_mut(&session_id) else {
            return;
        };
        (k.seq, k.resume_by_ms) = adopted((k.seq, k.resume_by_ms), (seq, resume_by_ms));
        k.resume_by_ms.map(|by| (k.seq, by))
    };
    if let Some((seq, by)) = due {
        arm_timer(state, session_id, seq, by);
    }
}

/// The most forward requests a kept session holds while its exit is away;
/// past it a request goes on as today: it is relayed when the exit device
/// has a connection, which does not hold the session's half, and answered as
/// an absent device is when it has none.
pub const MAX_HELD: usize = 64;

/// The forward requests a kept session holds while its exit is away, in the
/// order they came, each with the connection that sent it.
#[derive(Debug, Clone)]
pub struct HeldRequests<T> {
    queue: std::collections::VecDeque<(String, T)>,
}

impl<T> Default for HeldRequests<T> {
    fn default() -> Self {
        Self {
            queue: std::collections::VecDeque::new(),
        }
    }
}

impl<T> HeldRequests<T> {
    /// Hold `req`, sent on `conn`. Past [`MAX_HELD`] it comes back, and goes
    /// on as today.
    pub fn hold(&mut self, conn: &str, req: T) -> Result<(), T> {
        if self.queue.len() >= MAX_HELD {
            return Err(req);
        }
        self.queue.push_back((conn.to_string(), req));
        Ok(())
    }

    /// Every held request, in the order they came (the release, or an end).
    pub fn take(&mut self) -> Vec<T> {
        std::mem::take(&mut self.queue)
            .into_iter()
            .map(|(_, req)| req)
            .collect()
    }

    /// Drop what `conn` queued: its socket is gone, and nobody is left to
    /// answer. How many.
    pub fn drop_conn(&mut self, conn: &str) -> usize {
        let before = self.queue.len();
        self.queue.retain(|(c, _)| c != conn);
        before - self.queue.len()
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

/// The pod's timer for a waiting session: a spawned sleep to `resume_by`.
fn arm_timer(state: &NetworkState, session_id: ObjectId, seq: i64, resume_by_ms: i64) {
    let state = state.clone();
    tokio::spawn(async move {
        let wait = u64::try_from(resume_by_ms.saturating_sub(now_ms())).unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(wait)).await;
        on_timer(&state, session_id, seq).await;
    });
}

/// `resume_by` came: nothing unless the entry still holds the number the
/// timer was armed at and is past its `resume_by`. Then the record is read
/// and ended at the number read (`timer`), and the halves on this pod are
/// told, whatever the write says: the timer is the bound a live half hears.
/// A record a claim moved elsewhere gives this pod's halves up silently; one
/// that waits longer re-arms.
async fn on_timer(state: &NetworkState, session_id: ObjectId, armed: i64) {
    let now = now_ms();
    let resume_by = match state.tunnel_kept.get(&session_id) {
        Some(k) if k.seq == armed => k.resume_by_ms,
        _ => return,
    };
    let Some(resume_by) = resume_by else {
        return;
    };
    // The sleep ran on another clock than `resume_by`: one that wakes a
    // moment early sleeps the rest.
    if resume_by > now {
        arm_timer(state, session_id, armed, resume_by);
        return;
    }
    match state.tunnel_sessions.get(session_id).await {
        Ok(Some(r)) if r.ended_at.is_none() => {
            if r.attach_seq != armed {
                state
                    .tunnel_kept
                    .remove_if(&session_id, |_, k| k.seq == armed);
                return;
            }
            if let Some(by) = r.resume_by
                && by.timestamp_millis() > now
            {
                adopt(state, session_id, armed, Some(by.timestamp_millis()));
                return;
            }
            let fence = if r.resume_by.is_some() {
                EndFence::Past { seq: armed }
            } else {
                EndFence::Decided {
                    seq: armed,
                    half: None,
                }
            };
            let reason = word(CloseReason::ServerTerminated);
            if let Err(e) = state
                .tunnel_sessions
                .end(
                    session_id,
                    fence,
                    Some(&reason),
                    TunnelEndSource::Timer,
                    DateTime::from_millis(now),
                )
                .await
            {
                warn!(session = %session_id, %e, "tunnel session end at resume_by not recorded: the sweep ends the record");
            }
        }
        Ok(_) => {}
        Err(e) => {
            warn!(session = %session_id, %e, "tunnel session record unreadable at resume_by: the session ends here, and the sweep ends the record");
        }
    }
    if let Some((_, k)) = state
        .tunnel_kept
        .remove_if(&session_id, |_, k| k.seq == armed)
    {
        info!(session = %session_id, "tunnel session not claimed by resume_by: ended");
        finish_entry(state, session_id, k, true);
    }
}

/// The sweep: every `rc.presence_sweep_secs`, the first cycle a full
/// interval out, one pod a cycle (claimed in Redis, as FR-138's sweep is).
/// Spawned only while the tunnel window is on.
pub fn spawn(state: NetworkState) {
    if roomler_ai_mod_fleet::resume_scope::capped_window(state.settings.rc.tunnel_resume_secs) == 0
    {
        return;
    }
    let every = state.settings.rc.presence_sweep_secs.max(5);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(every)).await;
            if let Some(redis) = &state.redis_pubsub {
                let key = format!("roomler:tunnel-resume-sweep:{}", state.db.name());
                let ttl = every.saturating_sub(5).max(5);
                match redis.try_claim(&key, ttl).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        debug!(%e, "tunnel resume sweep: the cycle's claim failed; skipping it");
                        continue;
                    }
                }
            }
            let ended = run_sweep(&state).await;
            if ended > 0 {
                info!(ended, "tunnel resume sweep ended records nobody claimed");
            }
        }
    });
}

/// One cycle of the sweep: end the open records past their `resume_by` that
/// no pod ended, each at the number read, and tell the halves this pod holds.
/// How many it ended.
pub async fn run_sweep(state: &NetworkState) -> usize {
    let now = DateTime::now();
    let rows = match state.tunnel_sessions.open_past(now, SWEEP_LIMIT).await {
        Ok(rows) => rows,
        Err(e) => {
            warn!(%e, "tunnel resume sweep: the records could not be read");
            return 0;
        }
    };
    let reason = word(CloseReason::ServerTerminated);
    let mut ended = 0;
    for row in rows {
        match state
            .tunnel_sessions
            .end(
                row.id,
                EndFence::Past {
                    seq: row.attach_seq,
                },
                Some(&reason),
                TunnelEndSource::Sweep,
                now,
            )
            .await
        {
            Ok(true) => {
                ended += 1;
                if let Some((_, k)) = state.tunnel_kept.remove(&row.id) {
                    finish_entry(state, row.id, k, true);
                }
            }
            Ok(false) => {}
            Err(e) => warn!(session = %row.id, %e, "tunnel resume sweep: an end not recorded"),
        }
    }
    ended
}

/// Network's lifecycle `hello`, before the read loop: answer each of the
/// hello's tunnel claims exactly once (R2), then the registration read.
///
/// The hello's claims are its first `MAX_TUNNEL_CLAIMS` ids, each once
/// (fleet's `tunnel_claims`); the ids past them are treated as absent, with
/// no answer, and the registration read ends their records. At window 0
/// each claim is refused at once, with nothing read. With a window, each is
/// decided from its record, at most [`CLAIMS_AT_ONCE`] at a time, under one
/// [`CLAIM_DEADLINE`]. A decision only reads, so a claim not decided by then
/// is refused with nothing written. A claim decided to resume, or to end its
/// record, goes on in a task of its own that the deadline never cuts short,
/// and that task answers it; the hello waits for those tasks up to
/// [`ANSWER_GRACE`] past the deadline, so the device's next frames meet its
/// sessions decided. Each answer waits for room in the socket's own queue,
/// with no guard held ([`Claimant::answer`]): it is counted lost only when
/// the socket's writer has made no room for it by the same time.
pub(crate) async fn answer_claims(state: &NetworkState, ctx: &AgentCtx, sessions: &ClientSessions) {
    let who = Claimant::of(ctx, sessions);
    let window = who.window.get();
    let decide_by = tokio::time::Instant::now() + CLAIM_DEADLINE;
    let answer_by = decide_by + ANSWER_GRACE;
    let claims = &ctx.tunnel.claims;
    let read = &claims[..claims
        .len()
        .min(roomler_ai_mod_fleet::resume_scope::MAX_TUNNEL_CLAIMS)];
    let mut lost = 0;
    if window == 0 {
        lost += refuse_each(&who, read, answer_by).await;
        if !claims.is_empty() {
            info!(agent = %ctx.agent_id, claims = claims.len(), lost, "tunnel claims refused: no tunnel window");
        }
        return;
    }
    if !claims.is_empty() {
        let now = now_ms();
        let mut decided: HashSet<ObjectId> = HashSet::new();
        let mut refused: Vec<KeptTunnel> = Vec::new();
        let mut tasks = Vec::new();
        let (mut resumed, mut ended) = (0, 0);
        {
            let who = &who;
            let stream = futures::stream::iter(read.iter().copied())
                .map(|claim| async move { (claim, decide_one(state, who, claim, now).await) })
                .buffer_unordered(CLAIMS_AT_ONCE);
            tokio::pin!(stream);
            let _ = tokio::time::timeout_at(decide_by, async {
                while let Some((claim, decision)) = stream.next().await {
                    decided.insert(claim.session_id);
                    match decision {
                        Decided::Refuse => refused.push(claim),
                        Decided::RefuseAndEnd(seq) => {
                            ended += 1;
                            let (state, who) = (state.clone(), who.clone());
                            tasks.push(tokio::spawn(async move {
                                refuse_and_end(&state, &who, claim, seq, answer_by).await;
                            }));
                        }
                        Decided::Resume(row, seq, opener) => {
                            resumed += 1;
                            tasks.push(tokio::spawn(commit_and_rebuild(
                                state.clone(),
                                who.clone(),
                                claim,
                                *row,
                                seq,
                                opener,
                                answer_by,
                            )));
                        }
                    }
                }
            })
            .await;
        }
        let mut late = 0;
        for claim in read.iter().filter(|c| !decided.contains(&c.session_id)) {
            late += 1;
            refused.push(*claim);
        }
        lost += refuse_each(&who, &refused, answer_by).await;
        let _ = tokio::time::timeout_at(answer_by, futures::future::join_all(tasks)).await;
        info!(
            agent = %ctx.agent_id, claims = claims.len(), resumed, ended,
            refused = refused.len(), late, lost,
            "tunnel claims answered"
        );
    }
    if let Some(before) = ctx.tunnel.registered_at {
        let claimed = read.iter().map(|c| c.session_id).collect();
        spawn_registration_read(state, &who, before, claimed);
    }
}

/// Refuse each of `claims`, in order, each answer waiting for room in the
/// socket's queue until `by`: how many were not queued by then.
async fn refuse_each(who: &Claimant, claims: &[KeptTunnel], by: tokio::time::Instant) -> usize {
    let mut lost = 0;
    for claim in claims {
        if !who.answer(refusal(claim.session_id, claim.role), by).await {
            lost += 1;
        }
    }
    lost
}

/// The claiming connection, owned, for the tasks its claims spawn.
#[derive(Clone)]
struct Claimant {
    agent_id: ObjectId,
    tenant_id: ObjectId,
    owner_user_id: ObjectId,
    conn_id: String,
    tx: mpsc::Sender<ServerMsg>,
    /// The socket's own queue, which the claims' answers wait for room in.
    socket: SocketQueue,
    /// The same connection's queue as the server's other parts reach it, as
    /// the hello's originator holds it: a claimed client half's reply path.
    queue: OriginQueue,
    window: TunnelWindow,
    ended: ServerEnded,
    version: String,
    os: OsKind,
    sessions: ClientSessions,
}

impl Claimant {
    fn of(ctx: &AgentCtx, sessions: &ClientSessions) -> Self {
        Self {
            agent_id: ctx.agent_id,
            tenant_id: ctx.tenant_id,
            owner_user_id: ctx.owner_user_id,
            conn_id: ctx.conn_id.clone(),
            tx: ctx.tx.clone(),
            socket: ctx.socket.clone(),
            queue: OriginQueue::device_origin(ctx.agent_id, ctx.tx.clone()),
            window: ctx.tunnel.window.clone(),
            ended: ctx.server_ended.clone(),
            version: ctx.agent_version.clone(),
            os: ctx.os,
            sessions: sessions.clone(),
        }
    }

    /// Queue `msg` in the claiming socket's own queue by `by`, with no guard
    /// held. It waits for room there, where a message the server's other
    /// parts send would be dropped while the queue is full, so the answers
    /// to a hello's claims are written in order as the writer drains them.
    /// An answer is lost only when the writer has made no room for it by
    /// `by`, or the connection has ended. Whether it was queued.
    async fn answer(&self, msg: ServerMsg, by: tokio::time::Instant) -> bool {
        matches!(
            tokio::time::timeout_at(by, self.socket.send_when_room(&msg)).await,
            Ok(true)
        )
    }
}

/// The answer deadline `by`, or a fresh grace when a commit finished past it.
fn answer_deadline(by: tokio::time::Instant) -> tokio::time::Instant {
    by.max(tokio::time::Instant::now() + ANSWER_GRACE)
}

/// What a claim's read-only decision came to.
enum Decided {
    Refuse,
    RefuseAndEnd(i64),
    Resume(Box<TunnelSessionRecord>, i64, Opener),
}

/// Decide one claim from its record and the facts the table asks for, in
/// order (R3: each fact that cannot be read is `false`). Reads only, so the
/// hello's deadline may cancel it with nothing written.
async fn decide_one(state: &NetworkState, who: &Claimant, claim: KeptTunnel, now: i64) -> Decided {
    let row = state.tunnel_sessions.get(claim.session_id).await.map_err(|e| {
        warn!(session = %claim.session_id, %e, "tunnel claim: the record could not be read; refused");
    });
    let view = row
        .as_ref()
        .map(|r| r.as_ref().map(RowView::of))
        .map_err(|_| ());
    let mut facts = ClaimFacts::default();
    let mut opener = None;
    loop {
        match decide_claim(view, claim, who.agent_id, who.tenant_id, now, &facts) {
            ClaimAnswer::Need(ClaimFact::Newest) => {
                facts.newest = Some(newest_connection(state, who.agent_id, &who.tx).await);
            }
            ClaimAnswer::Need(ClaimFact::Devices) => {
                opener = match &row {
                    Ok(Some(r)) => devices_live(state, r).await,
                    _ => None,
                };
                facts.devices_live = Some(opener.is_some());
            }
            ClaimAnswer::Need(ClaimFact::Policy) => {
                facts.admitted = Some(match (&row, &opener) {
                    (Ok(Some(r)), Some(o)) => admitted(state, r, o.owner).await,
                    _ => false,
                });
            }
            ClaimAnswer::Refuse => return Decided::Refuse,
            ClaimAnswer::RefuseAndEnd { seq } => return Decided::RefuseAndEnd(seq),
            ClaimAnswer::Resume { seq } => {
                return match (row, opener) {
                    (Ok(Some(r)), Some(o)) => Decided::Resume(Box::new(r), seq, o),
                    _ => Decided::Refuse,
                };
            }
        }
    }
}

/// The newest-connection gate (FR-138's `newest_connection`, keyed on the
/// connection): the hub holds `tx` as the device's connection on this pod,
/// and the device's presence names no other pod (a later connection to
/// another pod sets the presence before its hello's claims run). One pod
/// without Redis: no other pod can hold a connection. A presence that cannot
/// be read counts as another pod's.
async fn newest_connection(
    state: &NetworkState,
    agent_id: ObjectId,
    tx: &mpsc::Sender<ServerMsg>,
) -> bool {
    if !state.fleet.rc_hub.is_current_connection(agent_id, tx) {
        return false;
    }
    let Some(redis) = state.redis_pubsub.as_ref() else {
        return true;
    };
    matches!(
        tokio::time::timeout(
            PRESENCE_READ_BUDGET,
            redis.agent_presence_foreign(&agent_id.to_hex()),
        )
        .await,
        Ok(Ok(None))
    )
}

/// Neither device of the session has been removed: both rows read as the
/// agent socket checks them (deleted or quarantined refuses), in the
/// session's org. The opener as its row reads now (its owner is the subject's
/// owner); `None` refuses, an unreadable row included.
async fn devices_live(state: &NetworkState, row: &TunnelSessionRecord) -> Option<Opener> {
    let agents = &state.fleet.agents.base;
    let (client, exit) = tokio::join!(
        agents.find_by_id(row.client.id),
        agents.find_by_id(row.exit.agent_id)
    );
    let (client, exit) = (client.ok()?, exit.ok()?);
    let live = |a: &roomler_ai_remote_control::models::Agent| {
        roomler_ai_mod_fleet::auth_agent::refusal_reason(a).is_none()
            && a.tenant_id == row.tenant_id
    };
    (live(&client) && live(&exit)).then(|| Opener {
        owner: client.owner_user_id,
        version: client.reported_version().unwrap_or_default().to_string(),
        os: client.os,
    })
}

/// O3 — the exit's org still admits the opener toward the exit: some active
/// policy names the subject, built as each forward builds it
/// ([`crate::tunnel::forward_subject`]), and the exit, and allows a
/// destination. A policy read that fails admits nothing.
async fn admitted(state: &NetworkState, row: &TunnelSessionRecord, owner: ObjectId) -> bool {
    let policies = match state
        .tunnel_policies
        .list_active_for_tenant(row.tenant_id)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            warn!(session = %row.id, %e, "tunnel claim: the policies could not be read; refused");
            return false;
        }
    };
    let subject = match crate::tunnel::forward_subject(
        &mut crate::tunnel::GateReads(state),
        &policies,
        row.tenant_id,
        owner,
        Principal::Agent(row.client.id),
    )
    .await
    {
        Ok(subject) => subject,
        Err(e) => {
            warn!(session = %row.id, %e, "tunnel claim: the owner's membership could not be read; refused");
            return false;
        }
    };
    tunnel_core::policy::admits_any(&policies, &subject, row.exit.agent_id)
}

/// A refused claim that ends the record at the number read (`claim`): the
/// end, then the other half's tell on this pod, then the claimant's refusal.
/// From a task of its own, which the hello's deadline never cuts short.
async fn refuse_and_end(
    state: &NetworkState,
    who: &Claimant,
    claim: KeptTunnel,
    seq: i64,
    answer_by: tokio::time::Instant,
) {
    let reason = word(CloseReason::ServerTerminated);
    match state
        .tunnel_sessions
        .end(
            claim.session_id,
            EndFence::Decided { seq, half: None },
            Some(&reason),
            TunnelEndSource::Claim,
            DateTime::now(),
        )
        .await
    {
        Ok(true) => {
            if let Some((_, k)) = state.tunnel_kept.remove(&claim.session_id) {
                // The claimant hears its own refusal; the other half is told
                // here.
                let claimant_is_exit =
                    claim.role == KeptRole::Exit && k.exit.agent_id == who.agent_id;
                finish_entry(state, claim.session_id, k, !claimant_is_exit);
            }
        }
        Ok(false) => {}
        Err(e) => {
            warn!(session = %claim.session_id, %e, "tunnel claim: the record's end not recorded");
        }
    }
    let _ = who
        .answer(
            refusal(claim.session_id, claim.role),
            answer_deadline(answer_by),
        )
        .await;
}

/// The other half, as this pod holds it attached: the claim then makes the
/// session whole here. Never across an await.
fn whole_here(
    state: &NetworkState,
    session_id: ObjectId,
    half: HalfKey,
) -> Option<(HalfKey, String)> {
    let k = state.tunnel_kept.get(&session_id)?;
    if !k.live {
        return None;
    }
    match half {
        HalfKey::Client => k.exit.conn.clone().map(|c| (HalfKey::Exit, c)),
        HalfKey::Exit => k.client.conn.clone().map(|c| (HalfKey::Client, c)),
    }
}

/// A claim decided to resume: its commit at the next `attach_seq`, one re-read
/// when the commit matched nothing, the rebuild and the answer. Spawned and
/// never cancelled, so a commit that reached MongoDB is always followed by its
/// rebuild; it answers its own claim exactly once.
async fn commit_and_rebuild(
    state: NetworkState,
    who: Claimant,
    claim: KeptTunnel,
    row: TunnelSessionRecord,
    seq: i64,
    opener: Opener,
    answer_by: tokio::time::Instant,
) {
    let sid = claim.session_id;
    let half = if claim.role == KeptRole::Client {
        HalfKey::Client
    } else {
        HalfKey::Exit
    };
    let pod = state.pod.pod_id.clone();
    let window_ms = i64::from(who.window.get()) * 1000;
    let (mut row, mut seq, mut retried) = (row, seq, false);
    let committed = loop {
        let at = DateTime::now();
        let whole = whole_here(&state, sid, half);
        let wait_until = DateTime::from_millis(at.timestamp_millis() + window_ms);
        let wrote = state
            .tunnel_sessions
            .commit_claim(
                sid,
                half,
                seq,
                &who.conn_id,
                &pod,
                at,
                whole.as_ref().map(|(h, c)| (*h, c.as_str())),
                wait_until,
            )
            .await;
        match wrote {
            Ok(true) => break Some((seq.saturating_add(1), whole.is_some(), at)),
            Ok(false) if !retried => {
                // One re-read (FR-138's retry): ended or gone refuses with
                // nothing written; past `resume_by` refuses and ends it; else,
                // while this connection is still the device's newest, the
                // claim commits once more at the number read.
                retried = true;
                match state.tunnel_sessions.get(sid).await {
                    Ok(Some(r)) if r.ended_at.is_none() => {
                        if r.resume_by
                            .is_some_and(|by| by.timestamp_millis() <= now_ms())
                        {
                            refuse_and_end(&state, &who, claim, r.attach_seq, answer_by).await;
                            return;
                        }
                        if !newest_connection(&state, who.agent_id, &who.tx).await {
                            break None;
                        }
                        seq = r.attach_seq;
                        row = r;
                    }
                    _ => break None,
                }
            }
            Ok(false) => break None,
            Err(e) => {
                warn!(session = %sid, %e, "tunnel claim: the commit failed; refused");
                break None;
            }
        }
    };
    let Some((seq, committed_whole, at)) = committed else {
        let _ = who
            .answer(refusal(sid, claim.role), answer_deadline(answer_by))
            .await;
        return;
    };
    rebuild(
        &state,
        &who,
        claim,
        &row,
        &opener,
        (seq, committed_whole, at),
        answer_by,
    )
    .await;
}

/// A claimed client half whose connection closed before the session reached
/// that connection's map: what the connection's own teardown does for a
/// session in its map, which it never saw, its `PeerClose` audit included.
/// The session reached no map that teardown reads ([`ClientSessions::adopt`]),
/// so the audit is written here, once.
fn claimed_conn_gone(state: &NetworkState, who: &Claimant, row: &TunnelSessionRecord) {
    let sid = row.id;
    let teardown = client_teardown(state, who.window.get(), who.ended.get(), &who.conn_id, sid);
    if teardown != Teardown::Today {
        return;
    }
    spawn_audit(state, peer_close(row, who));
    state
        .tunnel_clients_by_session
        .remove_if(&sid, |_, queue| queue.same_channel(&who.tx));
    unindex_session_target(
        &state.tunnel_sessions_by_target_agent,
        row.exit.agent_id,
        sid,
    );
    unindex_session_target(&state.tunnel_sessions_by_origin_agent, row.client.id, sid);
    let _ = state.fleet.rc_hub.send_to_agent(
        row.exit.agent_id,
        crate::tunnel::exit_terminate_for(sid, CloseReason::ClientShutdown, who.ended.get()),
    );
}

/// The rebuild after a commit: the pod's entry (made from the record when this
/// pod has none, a roll's first claim), the claimed half's connection and
/// number, its reply path and indexes, all under the entry's guard (§1.3's
/// lock order); then, outside it, a client half's session into its
/// connection's map, the directory record, the timer while the session waits,
/// the answer, and the release of the held requests once the exit is back.
/// `committed` is the number the commit wrote, whether it made the session
/// whole, and when. A commit that made the session whole here, whose entry
/// has gone since, ends the session instead ([`whole_claim_lost`]). An exit
/// half whose connection is no longer open once the half is back in the
/// device's set is detached as that connection's teardown detaches it
/// ([`exit_conn_gone`]), and its held requests go through the forward path
/// again.
async fn rebuild(
    state: &NetworkState,
    who: &Claimant,
    claim: KeptTunnel,
    row: &TunnelSessionRecord,
    opener: &Opener,
    committed: (i64, bool, DateTime),
    answer_by: tokio::time::Instant,
) {
    let (seq, committed_whole, at) = committed;
    let sid = claim.session_id;
    let now = at.timestamp_millis();
    let is_client = claim.role == KeptRole::Client;
    let window_ms = i64::from(who.window.get()) * 1000;
    let entry = claimed_entry(&state.tunnel_kept, sid, committed_whole, || {
        Kept::from_row(row, opener)
    });
    let rebuilt = match entry {
        None => None,
        Some(mut k) => {
            k.live = true;
            let older = if is_client {
                k.client.conn.replace(who.conn_id.clone())
            } else {
                k.exit.conn.replace(who.conn_id.clone())
            };
            k.seq = k.seq.max(seq);
            if is_client {
                // What an older connection of the opener asked for goes with it,
                // as at its detach; the device asks again on this one.
                if let Some(old) = older.as_deref().filter(|o| *o != who.conn_id) {
                    k.held.drop_conn(old);
                }
                reply_path_insert(state, sid, who.queue.for_session(sid));
                state
                    .tunnel_sessions_by_origin_agent
                    .entry(k.client.agent_id)
                    .or_default()
                    .insert(sid);
                k.client_window = who.window.clone();
                k.client_ended = who.ended.clone();
                k.client_version = who.version.clone();
                k.client_os = who.os;
            } else {
                // The claimed exit half is indexed again, as at the open, before
                // its answer is queued.
                state
                    .tunnel_sessions_by_target_agent
                    .entry(k.exit.agent_id)
                    .or_default()
                    .insert(sid);
            }
            let whole = k.client.conn.is_some() && k.exit.conn.is_some();
            let wait = if whole {
                k.resume_by_ms = None;
                k.whole_until_ms = now + TunnelSessionRecord::WHOLE_RETENTION_MS;
                None
            } else {
                let by = [
                    k.resume_by_ms,
                    row.resume_by.map(|d| d.timestamp_millis()),
                    Some(now + window_ms),
                ]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(now + window_ms);
                k.resume_by_ms = Some(by);
                Some(by)
            };
            // The exit is back: what the session held goes to it.
            let released = if is_client { Vec::new() } else { k.held.take() };
            let whole_both = whole.then(|| {
                (
                    k.client.conn.clone().unwrap_or_default(),
                    k.exit.conn.clone().unwrap_or_default(),
                )
            });
            Some((older, released, wait, whole_both, k.seq))
        }
    };
    let Some((older, released, wait, whole_both, held_seq)) = rebuilt else {
        whole_claim_lost(state, who, claim, row, seq, answer_by).await;
        return;
    };
    // An exit half's connection is read once the half is back in the
    // device's set, with no guard held.
    if !is_client && !who.sessions.holds(&who.conn_id) {
        exit_conn_gone(state, who, sid);
        spawn_replay(state, released);
        return;
    }
    if is_client {
        let session =
            TunnelSession::kept(sid, row.exit.agent_id, row.tenant_id, row.transport.clone());
        if !who
            .sessions
            .adopt(&who.conn_id, session, older.as_deref())
            .await
        {
            claimed_conn_gone(state, who, row);
        }
    }
    if let Some(dir) = &state.cluster_directory {
        let token = dir.owner_token(&sid.to_hex());
        if let Err(e) = dir
            .claim_lww(
                &roomler_core::cluster::directory::tunnel_key(&sid.to_hex()),
                &token,
            )
            .await
        {
            // Kept anyway (#3840): the heartbeat re-sets an absent record.
            debug!(session = %sid, %e, "tunnel ownership claim failed");
        }
        state.tunnel_presence_tokens.insert(sid, token);
    }
    if let Some((client_conn, exit_conn)) = whole_both.filter(|_| !committed_whole) {
        spawn_whole_again(state, sid, held_seq, client_conn, exit_conn);
    }
    if let Some(by) = wait {
        arm_timer(state, sid, held_seq, by);
        note_split(state, sid, row, is_client);
    }
    let queued = who
        .answer(
            ServerMsg::TunnelResumed { session_id: sid },
            answer_deadline(answer_by),
        )
        .await;
    info!(session = %sid, role = ?claim.role, attach_seq = held_seq, whole = wait.is_none(), queued, "tunnel session resumed by its claim");
    spawn_replay(state, released);
}

/// The entry a claim's rebuild works on, under its guard: the pod's, or one
/// `make` makes from the record when the pod holds none. `None` when the
/// commit made the session whole here (`committed_whole`) and the entry has
/// gone since: the map is left as it is.
fn claimed_entry(
    kept: &dashmap::DashMap<ObjectId, Kept>,
    session_id: ObjectId,
    committed_whole: bool,
    make: impl FnOnce() -> Kept,
) -> Option<dashmap::mapref::one::RefMut<'_, ObjectId, Kept>> {
    use dashmap::mapref::entry::Entry;
    match kept.entry(session_id) {
        Entry::Occupied(e) => Some(e.into_ref()),
        Entry::Vacant(e) if !committed_whole => Some(e.insert(make())),
        Entry::Vacant(_) => None,
    }
}

/// A claim whose commit made the session whole here, and whose entry went
/// before its rebuild: the record ends at the committed number (`claim`),
/// and both halves are told, whatever the write says, as at `resume_by`: an
/// exit claimant's client through its reply path, a client claimant's exit
/// asked to close its connection; then the claimant hears its refusal. A
/// client claimant's half is in no connection's map, so the close's audit is
/// written here when this end matched.
async fn whole_claim_lost(
    state: &NetworkState,
    who: &Claimant,
    claim: KeptTunnel,
    row: &TunnelSessionRecord,
    seq: i64,
    answer_by: tokio::time::Instant,
) {
    let sid = claim.session_id;
    let reason = word(CloseReason::ServerTerminated);
    let matched = match state
        .tunnel_sessions
        .end(
            sid,
            EndFence::Decided { seq, half: None },
            Some(&reason),
            TunnelEndSource::Claim,
            DateTime::now(),
        )
        .await
    {
        Ok(matched) => matched,
        Err(e) => {
            warn!(session = %sid, %e, "tunnel claim: the record's end not recorded");
            false
        }
    };
    if claim.role == KeptRole::Client {
        unindex_session_target(
            &state.tunnel_sessions_by_target_agent,
            row.exit.agent_id,
            sid,
        );
        let _ = state
            .fleet
            .rc_hub
            .send_to_agent(row.exit.agent_id, exit_end_terminate(sid));
        if matched {
            spawn_audit(state, peer_close(row, who));
        }
    } else {
        reply_path_push(state, sid, client_terminate(sid));
    }
    info!(session = %sid, role = ?claim.role, attach_seq = seq, matched, "tunnel claim: the session's entry went after its commit; ended");
    let _ = who
        .answer(refusal(sid, claim.role), answer_deadline(answer_by))
        .await;
}

/// O2 — a claim that finds the session's other half attached on another pod:
/// counted, and named with both pods. The pod holding the other half learns
/// of the end at `resume_by` only when that half next writes the record.
fn note_split(
    state: &NetworkState,
    session_id: ObjectId,
    row: &TunnelSessionRecord,
    is_client: bool,
) {
    let (conn, pod) = if is_client {
        (&row.exit.conn, &row.exit.pod)
    } else {
        (&row.client.conn, &row.client.pod)
    };
    let here = &state.pod.pod_id;
    if let (Some(_), Some(other)) = (conn, pod)
        && other != here
    {
        SPLIT_CLAIMS.fetch_add(1, Ordering::Relaxed);
        info!(session = %session_id, pod = %here, other_pod = %other, "tunnel claim: the other half is attached on another pod; the session waits until resume_by");
    }
}

/// The session became whole here after its claim committed it waiting.
fn spawn_whole_again(
    state: &NetworkState,
    session_id: ObjectId,
    seq: i64,
    client_conn: String,
    exit_conn: String,
) {
    let state = state.clone();
    tokio::spawn(async move {
        if let Err(e) = state
            .tunnel_sessions
            .whole_again(session_id, seq, &client_conn, &exit_conn, DateTime::now())
            .await
        {
            warn!(session = %session_id, %e, "tunnel session whole again not recorded");
        }
    });
}

/// R1 — the release: the held forward requests replayed in order, in a
/// spawned task, each through the whole forward path, so the server decides
/// every flow again. The replay needs from the originator's connection only
/// what each request carried when it was held (its originator and its
/// session, owned); it reads and changes no state of that connection's map,
/// so it takes no connection lock. A replayed flow may cross a new request
/// from the same originator: flows are independent, each with its own id and
/// its own answer. A request whose originator's channel has closed is skipped;
/// one whose session ended meanwhile is refused as a request for a missing
/// session.
fn spawn_replay(state: &NetworkState, held: Vec<HeldForward>) {
    if held.is_empty() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        for h in &held {
            if h.orig.outbound_tx.is_closed() {
                continue;
            }
            if !state.tunnel_kept.contains_key(&h.session.tunnel_session_id) {
                crate::tunnel::refuse_held_forward(h).await;
                continue;
            }
            crate::tunnel::replay_forward(&state, h).await;
        }
    });
}

/// The registration read (FR-138's model, P2b): while this connection is the
/// device's newest, every open record naming the device that its hello did
/// not claim, created before this registration, ends at the number read
/// (`registration`), oldest first, at most [`REGISTRATION_LIMIT`] a hello;
/// the halves this pod holds are told. From a spawned task, after the claims.
fn spawn_registration_read(
    state: &NetworkState,
    who: &Claimant,
    before: DateTime,
    claimed: Vec<ObjectId>,
) {
    let state = state.clone();
    let who = who.clone();
    tokio::spawn(async move {
        if !newest_connection(&state, who.agent_id, &who.tx).await {
            return;
        }
        let rows = match state
            .tunnel_sessions
            .open_unclaimed_before(
                who.tenant_id,
                who.agent_id,
                before,
                &claimed,
                REGISTRATION_LIMIT,
            )
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                warn!(agent = %who.agent_id, %e, "tunnel registration read failed");
                return;
            }
        };
        let reason = word(CloseReason::ServerTerminated);
        let mut ended = 0;
        for row in rows {
            match state
                .tunnel_sessions
                .end(
                    row.id,
                    EndFence::Decided {
                        seq: row.attach_seq,
                        half: None,
                    },
                    Some(&reason),
                    TunnelEndSource::Registration,
                    DateTime::now(),
                )
                .await
            {
                Ok(true) => {
                    ended += 1;
                    if let Some((_, k)) = state.tunnel_kept.remove(&row.id) {
                        finish_entry(&state, row.id, k, true);
                    }
                }
                Ok(false) => {}
                Err(e) => {
                    warn!(session = %row.id, %e, "tunnel registration read: an end not recorded")
                }
            }
        }
        if ended > 0 {
            info!(agent = %who.agent_id, ended, "tunnel sessions the hello did not claim ended at its registration");
        }
    });
}

/// O7 (a) at window 0: whether a device's removal reads `tunnel_sessions`.
/// Only while the tunnel window is on, as the sweep runs only then
/// ([`spawn`]): at 0 nothing is kept, so a removal reads nothing, and a row
/// an earlier window left runs out at its `expires_at` (O7 b).
pub fn removal_reads(tunnel_resume_secs: u64) -> bool {
    roomler_ai_mod_fleet::resume_scope::capped_window(tunnel_resume_secs) > 0
}

/// O7 (a) — a device is being removed (`NetworkHooks::agent_removed`, before
/// the row delete and the kick): every open record naming it as either half
/// ends (`removed`), connected or not, and the kept sessions this pod holds
/// end like every end the server decides: the exit is asked to close, and the
/// end is audited once. At window 0 it reads nothing ([`removal_reads`]).
///
/// One half is left to the kick: the removed device's client half, when it
/// is attached here. That connection's teardown ends the session as today,
/// with the end flag the kick sets, so the exit is asked to close and the end
/// is audited there. Every other half is finished here (`finish_entry`),
/// which takes the session out of the exit's set, so the kick's teardown of
/// a removed exit finds nothing left to end. Each half is told once, and the
/// end is audited once:
///
/// | Removed, attached here | The other half | Here | The kick's teardown |
/// |---|---|---|---|
/// | the client | attached | the entry goes | the exit asked to close, the end audited |
/// | the client | away | the entry goes | the same: the exit device told if it is on this pod |
/// | the exit | attached | the exit asked to close, the client told (its answer audits the end) | nothing for this session |
/// | the exit | away | the exit asked to close, the end audited | nothing for this session |
pub async fn end_removed(state: &NetworkState, tenant_id: ObjectId, agent_id: ObjectId) {
    if !removal_reads(state.settings.rc.tunnel_resume_secs) {
        return;
    }
    let rows = match state
        .tunnel_sessions
        .open_naming(agent_id, REMOVED_LIMIT)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            warn!(agent = %agent_id, %e, "a removed device's tunnel session records could not be read");
            return;
        }
    };
    let reason = word(CloseReason::ServerTerminated);
    let now = DateTime::now();
    let mut ended = 0;
    for row in rows.into_iter().filter(|r| r.tenant_id == tenant_id) {
        match state
            .tunnel_sessions
            .end(
                row.id,
                EndFence::Asked,
                Some(&reason),
                TunnelEndSource::Removed,
                now,
            )
            .await
        {
            Ok(true) => ended += 1,
            Ok(false) => continue,
            Err(e) => {
                warn!(session = %row.id, %e, "a removed device's tunnel session end not recorded");
                continue;
            }
        }
        if let Some((_, k)) = state.tunnel_kept.remove(&row.id) {
            let left_to_the_kick = k.client.agent_id == agent_id && k.client.conn.is_some();
            if !left_to_the_kick {
                finish_entry(state, row.id, k, true);
            }
        }
    }
    if ended > 0 {
        info!(agent = %agent_id, ended, "tunnel sessions of a removed device ended");
    }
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

    /// One row of the claim table: the case, the read, the role claimed, the
    /// claiming device, and the answer.
    type ClaimCase = (
        &'static str,
        Result<Option<RowView>, ()>,
        KeptRole,
        ObjectId,
        ClaimFacts,
        ClaimAnswer,
    );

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
        let inside = RowView {
            resume_by_ms: Some(now + 60_000),
            ..row
        };
        let past = RowView {
            resume_by_ms: Some(now - 1),
            ..row
        };
        let claim = |role| KeptTunnel {
            session_id: sid,
            role,
        };
        let end = ClaimAnswer::RefuseAndEnd { seq: 3 };
        let resume = ClaimAnswer::Resume { seq: 3 };
        // Every fact read and true; and nothing read yet.
        let all = ClaimFacts {
            newest: Some(true),
            devices_live: Some(true),
            admitted: Some(true),
        };
        let unknown = ClaimFacts::default();
        let refuse = ClaimAnswer::Refuse;
        let (x, c) = (KeptRole::Exit, KeptRole::Client);
        let cases: [ClaimCase; 21] = [
            ("a read that failed", Err(()), x, exit, all, refuse),
            ("no record", Ok(None), x, exit, all, refuse),
            (
                "another org's record",
                Ok(Some(RowView {
                    tenant_id: other,
                    ..row
                })),
                x,
                exit,
                all,
                refuse,
            ),
            (
                "a device that is neither half",
                Ok(Some(row)),
                x,
                other,
                all,
                refuse,
            ),
            (
                "the client claiming as exit",
                Ok(Some(row)),
                x,
                client,
                all,
                refuse,
            ),
            (
                "the exit claiming as client",
                Ok(Some(row)),
                c,
                exit,
                all,
                refuse,
            ),
            (
                "a tunnel client's record claimed as client",
                Ok(Some(RowView {
                    client_is_agent: false,
                    ..row
                })),
                c,
                client,
                all,
                refuse,
            ),
            (
                "an unknown role",
                Ok(Some(row)),
                KeptRole::Unknown,
                exit,
                all,
                refuse,
            ),
            (
                "an ended record",
                Ok(Some(RowView { ended: true, ..row })),
                x,
                exit,
                all,
                refuse,
            ),
            ("past resume_by", Ok(Some(past)), x, exit, all, end),
            (
                "inside resume_by, every check passed",
                Ok(Some(inside)),
                c,
                client,
                all,
                resume,
            ),
            (
                "no resume_by (a row a dead pod left whole)",
                Ok(Some(row)),
                x,
                exit,
                all,
                resume,
            ),
            (
                "not the newest connection",
                Ok(Some(inside)),
                x,
                exit,
                ClaimFacts {
                    newest: Some(false),
                    ..all
                },
                refuse,
            ),
            (
                "past resume_by on a connection that is not the newest",
                Ok(Some(past)),
                x,
                exit,
                ClaimFacts {
                    newest: Some(false),
                    ..all
                },
                refuse,
            ),
            (
                "a removed device",
                Ok(Some(inside)),
                x,
                exit,
                ClaimFacts {
                    devices_live: Some(false),
                    ..all
                },
                end,
            ),
            (
                "the policy no longer admits the opener toward the exit",
                Ok(Some(inside)),
                c,
                client,
                ClaimFacts {
                    admitted: Some(false),
                    ..all
                },
                end,
            ),
            (
                "a row that fails its own checks asks for nothing",
                Ok(Some(RowView { ended: true, ..row })),
                x,
                exit,
                unknown,
                refuse,
            ),
            (
                "the newest connection is asked first",
                Ok(Some(inside)),
                x,
                exit,
                unknown,
                ClaimAnswer::Need(ClaimFact::Newest),
            ),
            (
                "past resume_by is decided once the gate passed",
                Ok(Some(past)),
                x,
                exit,
                ClaimFacts {
                    newest: Some(true),
                    ..unknown
                },
                end,
            ),
            (
                "the devices are asked next",
                Ok(Some(inside)),
                x,
                exit,
                ClaimFacts {
                    newest: Some(true),
                    ..unknown
                },
                ClaimAnswer::Need(ClaimFact::Devices),
            ),
            (
                "the policy is asked last",
                Ok(Some(inside)),
                x,
                exit,
                ClaimFacts {
                    admitted: None,
                    ..all
                },
                ClaimAnswer::Need(ClaimFact::Policy),
            ),
        ];
        for (case, read, role, device, facts, want) in cases {
            assert_eq!(
                decide_claim(read, claim(role), device, org, now, &facts),
                want,
                "{case}"
            );
        }
    }

    /// A lost write's adopt moves the entry's number only upward: a number a
    /// claim raised on this pod between the record's read and the adopt
    /// stands, with its `resume_by`.
    #[test]
    fn adopt_moves_the_entrys_number_only_upward() {
        assert_eq!(
            adopted((2, None), (1, Some(9))),
            (2, None),
            "a claim raised the entry past the number read: it stands"
        );
        assert_eq!(
            adopted((0, Some(5)), (1, Some(9))),
            (1, Some(9)),
            "a newer number read: adopted, with its resume_by"
        );
        assert_eq!(
            adopted((1, Some(5)), (1, None)),
            (1, Some(5)),
            "the same number, no resume_by read: the entry's stays"
        );
        assert_eq!(
            adopted((1, Some(5)), (1, Some(7))),
            (1, Some(7)),
            "the same number: the record's resume_by"
        );
    }

    /// A kept session holds at most [`MAX_HELD`] forward requests, releases
    /// them in the order they came, and a connection's detach drops what that
    /// connection queued.
    #[test]
    fn held_requests_are_capped_released_in_order_and_dropped_with_their_connection() {
        let mut held = HeldRequests::default();
        let cap = u32::try_from(MAX_HELD).unwrap();
        for i in 0..cap {
            assert_eq!(held.hold("conn-1", i), Ok(()), "request {i} is held");
        }
        assert_eq!(held.len(), MAX_HELD);
        assert_eq!(
            held.hold("conn-1", 999),
            Err(999),
            "past the cap it is answered as today"
        );
        assert_eq!(
            held.take(),
            (0..cap).collect::<Vec<_>>(),
            "released in the order they came"
        );
        assert!(held.is_empty(), "nothing is held once released");
        for (conn, i) in [("conn-1", 1), ("conn-2", 2), ("conn-1", 3)] {
            held.hold(conn, i).unwrap();
        }
        assert_eq!(
            held.drop_conn("conn-1"),
            2,
            "a connection's detach drops what it queued"
        );
        assert_eq!(held.take(), vec![2], "and only that");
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

    /// A kept entry whose halves the connections `client` and `exit` hold
    /// (none: the half is away).
    fn entry(client: Option<&str>, exit: Option<&str>, live: bool, seq: i64) -> Kept {
        Kept {
            tenant_id: ObjectId::new(),
            owner_user_id: ObjectId::new(),
            client: Half {
                agent_id: ObjectId::new(),
                conn: client.map(str::to_string),
            },
            exit: Half {
                agent_id: ObjectId::new(),
                conn: exit.map(str::to_string),
            },
            live,
            seq,
            resume_by_ms: None,
            whole_until_ms: i64::MAX,
            client_window: TunnelWindow::new(60),
            client_ended: ServerEnded::default(),
            client_version: String::new(),
            client_os: OsKind::Linux,
            held: HeldRequests::default(),
        }
    }

    /// An exit's own end of a kept session whose client is away ends the
    /// session where it is decided, and with no client to tell, nothing is
    /// relayed. Its end while the client is attached, the opener's own end,
    /// and any end of a session that is not kept are relayed as today.
    #[test]
    fn an_exits_own_end_of_a_kept_session_whose_client_is_away_is_not_relayed() {
        let away = entry(None, Some("exit-conn"), true, 0);
        assert!(
            ends_where_asked(TunnelEndSource::Exit, &away),
            "the exit's end, its client away: ended here, nothing relayed"
        );
        let attached = entry(Some("client-conn"), Some("exit-conn"), true, 0);
        assert!(
            !ends_where_asked(TunnelEndSource::Exit, &attached),
            "the exit's end, its client attached: relayed"
        );
        let candidate = entry(Some("client-conn"), Some("exit-conn"), false, 0);
        assert!(
            !ends_where_asked(TunnelEndSource::Exit, &candidate),
            "a session not kept: relayed"
        );
        assert!(
            !ends_where_asked(TunnelEndSource::Client, &away),
            "the opener's own end: relayed by its own lines"
        );
    }

    /// §1.3: a lost detach gives its entry up only while the half is still
    /// away and the entry's number is no newer than the lost write's.
    #[test]
    fn a_lost_detach_gives_up_its_entry_only_while_its_half_is_still_away() {
        let away = entry(None, Some("exit-conn"), true, 3);
        assert!(
            gives_up(&away, HalfKey::Client, 3),
            "the client half still away, at the lost write's number"
        );
        let taken = entry(Some("newer-conn"), Some("exit-conn"), true, 3);
        assert!(
            !gives_up(&taken, HalfKey::Client, 3),
            "a newer connection holds the half: kept"
        );
        let moved = entry(None, Some("exit-conn"), true, 4);
        assert!(
            !gives_up(&moved, HalfKey::Client, 3),
            "the entry's number is newer than the lost write's: kept"
        );
        let older = entry(None, Some("exit-conn"), true, 2);
        assert!(
            gives_up(&older, HalfKey::Client, 3),
            "an older number: given up"
        );
        let exit_away = entry(Some("client-conn"), None, true, 3);
        assert!(
            gives_up(&exit_away, HalfKey::Exit, 3),
            "the exit half still away"
        );
        let exit_taken = entry(Some("client-conn"), Some("newer-conn"), true, 3);
        assert!(
            !gives_up(&exit_taken, HalfKey::Exit, 3),
            "a newer connection holds the exit half: kept"
        );
    }

    /// An opener's teardown leaves alone a half that another connection took
    /// while it decided, and takes today's path when another end took the
    /// entry first.
    #[test]
    fn a_client_teardown_leaves_a_half_a_newer_connection_took_alone() {
        let kept = dashmap::DashMap::new();
        let sid = ObjectId::new();
        kept.insert(sid, entry(Some("newer-conn"), Some("exit-conn"), true, 1));
        assert_eq!(
            end_client_entry(&kept, sid, "older-conn"),
            (Teardown::LeftAlone, false),
            "another connection holds the half: left alone"
        );
        assert!(kept.contains_key(&sid), "and its entry stays");
        assert_eq!(
            end_client_entry(&kept, sid, "newer-conn"),
            (Teardown::Today, true),
            "the half's own connection takes the entry"
        );
        assert!(!kept.contains_key(&sid), "and the entry is gone");
        assert_eq!(
            end_client_entry(&kept, sid, "newer-conn"),
            (Teardown::Today, false),
            "another end took it first: today's path"
        );
    }

    /// O7 (a) at window 0: a removal reads nothing, as the sweep does not
    /// run; with a window it reads the device's open records.
    #[test]
    fn a_removal_reads_the_records_only_while_the_window_is_on() {
        assert!(!removal_reads(0), "at window 0 a removal reads nothing");
        assert!(removal_reads(60), "with a window it reads them");
        assert!(
            removal_reads(u64::MAX),
            "a setting above the cap is a window too"
        );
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

    /// A connection's context as the agent socket builds it, its socket's
    /// queue `socket` and the Hub's channel `tx`.
    fn ctx(tx: mpsc::Sender<ServerMsg>, socket: &roomler_core::ws::writer::WsSender) -> AgentCtx {
        AgentCtx {
            conn_id: "conn-1".into(),
            agent_id: ObjectId::new(),
            tenant_id: ObjectId::new(),
            owner_user_id: ObjectId::new(),
            agent_version: "0.4.243".into(),
            os: OsKind::Linux,
            dialed_tid: None,
            conn_established_ms: 0,
            generation: 0,
            tx,
            socket: SocketQueue::new(socket),
            resume: roomler_core::AgentResume::default(),
            tunnel: roomler_core::TunnelResume::default(),
            server_ended: ServerEnded::default(),
        }
    }

    /// C1 — a hello whose answers outnumber what the socket's queue holds,
    /// on the agent socket's own chain: the Hub's channel and its pump, the
    /// queue that drops, its one writer. The writer's sink takes a frame only
    /// as the device reads one, so the queue fills behind it. Each answer
    /// waits for the writer; every one is written, in the hello's order, and
    /// none is lost.
    #[tokio::test]
    async fn a_hellos_answers_wait_for_the_socket_and_every_one_is_written_in_order() {
        use roomler_core::ws::writer::{SendDeadline, WsSender, write_side};
        /// The socket's queue, in messages.
        const QUEUE: usize = 4;
        /// Past the queue, the frame the writer holds and the sink's one.
        const CLAIMS: usize = 3 * QUEUE + 8;
        /// The Hub's channel to a device (fleet's `SERVER_TX_CAPACITY`).
        const HUB_CHANNEL: usize = 64;
        const HOUR: Duration = Duration::from_secs(3600);
        const READ_WITHIN: Duration = Duration::from_secs(10);

        let (sender, queue) = WsSender::dropping(QUEUE, 1 << 20);
        let (sink, mut device) = futures::channel::mpsc::channel::<axum::extract::ws::Message>(0);
        let writer = tokio::spawn(write_side(sink, queue, None, SendDeadline::fixed(HOUR)));
        let (tx, rx) = mpsc::channel(HUB_CHANNEL);
        let ctx = ctx(tx, &sender);
        let pump = tokio::spawn(roomler_ai_mod_fleet::socket::pump_server_messages(
            rx,
            sender.clone(),
            ctx.agent_id,
        ));
        let who = Claimant::of(&ctx, &ClientSessions::none());
        let claims: Vec<KeptTunnel> = (0..CLAIMS)
            .map(|_| KeptTunnel {
                session_id: ObjectId::new(),
                role: KeptRole::Exit,
            })
            .collect();
        let answering = tokio::spawn({
            let claims = claims.clone();
            async move { refuse_each(&who, &claims, tokio::time::Instant::now() + HOUR).await }
        });

        for (n, claim) in claims.iter().enumerate() {
            let frame = tokio::time::timeout(READ_WITHIN, device.next())
                .await
                .unwrap_or_else(|_| panic!("answer {n} of {CLAIMS} is written"))
                .expect("the writer runs");
            let axum::extract::ws::Message::Text(text) = frame else {
                panic!("answer {n} is a text frame: {frame:?}");
            };
            let msg: ServerMsg = serde_json::from_str(&text).expect("a server message");
            assert_eq!(
                fields(msg),
                (claim.session_id, CloseReason::ServerTerminated, true),
                "answer {n}, in the hello's order"
            );
        }
        let lost = tokio::time::timeout(READ_WITHIN, answering)
            .await
            .expect("the answers end once written")
            .unwrap();
        assert_eq!(lost, 0, "no answer is lost");
        pump.abort();
        writer.abort();
    }

    /// P1 — an exit's claim puts its half on the claiming connection and back
    /// in the device's set, and only then reads whether that connection is
    /// still open; one that has closed has its half detached compare-and-set
    /// on it. Wherever the connection's teardown runs against those steps,
    /// the half ends detached once, its id out of the device's set and the
    /// set's other id kept.
    #[test]
    fn an_exit_claim_on_a_connection_that_closes_is_detached_once_wherever_its_teardown_runs() {
        type Map = dashmap::DashMap<ObjectId, Kept>;
        type Set = dashmap::DashMap<ObjectId, HashSet<ObjectId>>;
        const CONN: &str = "conn-1";
        const NOW: i64 = 1_000_000;
        const WINDOW: u32 = 60;

        /// The connection's teardown on the maps, as `on_exit_teardown` runs
        /// it: the device's set out, each id decided under its guard, the ids
        /// that stay put back. Whether it detached `sid`.
        fn teardown(kept: &Map, by_target: &Set, exit: ObjectId, sid: ObjectId) -> bool {
            let Some((_, ids)) = by_target.remove(&exit) else {
                return false;
            };
            let (mut back, mut detached) = (HashSet::new(), false);
            for id in ids {
                let Some(mut k) = kept.get_mut(&id) else {
                    back.insert(id);
                    continue;
                };
                match k.exit.conn.as_deref() {
                    Some(CONN) => match exit_gone(&mut k, NOW, WINDOW, false) {
                        ExitGone::Detached { .. } => detached |= id == sid,
                        ExitGone::Today { .. } => {
                            back.insert(id);
                        }
                    },
                    Some(_) => {
                        back.insert(id);
                    }
                    None => {}
                }
            }
            if !back.is_empty() {
                by_target.entry(exit).or_default().extend(back);
            }
            detached
        }
        /// The claim's rebuild of its exit half, under the entry's guard.
        fn rebuild(kept: &Map, by_target: &Set, exit: ObjectId, sid: ObjectId) {
            let mut k = kept.get_mut(&sid).expect("the pod's entry");
            k.exit.conn = Some(CONN.into());
            by_target.entry(exit).or_default().insert(sid);
        }
        /// The claim's read of its connection after the rebuild. Whether it
        /// detached the half.
        fn read(kept: &Map, by_target: &Set, sid: ObjectId, open: bool) -> bool {
            !open
                && matches!(
                    exit_claim_gone(kept, by_target, sid, CONN, NOW, WINDOW, false),
                    ClaimGone::Detached { .. }
                )
        }

        for place in [
            "before the rebuild",
            "between the rebuild and its read",
            "after its read",
        ] {
            let (kept, by_target) = (Map::new(), Set::new());
            let (sid, other) = (ObjectId::new(), ObjectId::new());
            let claimed = entry(Some("client-conn"), None, true, 4);
            let exit = claimed.exit.agent_id;
            kept.insert(sid, claimed);
            let mut attached = entry(Some("client-2"), Some("conn-2"), true, 1);
            attached.exit.agent_id = exit;
            kept.insert(other, attached);
            by_target.entry(exit).or_default().insert(other);

            let detached = match place {
                "before the rebuild" => {
                    let t = teardown(&kept, &by_target, exit, sid);
                    rebuild(&kept, &by_target, exit, sid);
                    [t, read(&kept, &by_target, sid, false)]
                }
                "between the rebuild and its read" => {
                    rebuild(&kept, &by_target, exit, sid);
                    let t = teardown(&kept, &by_target, exit, sid);
                    [t, read(&kept, &by_target, sid, false)]
                }
                _ => {
                    rebuild(&kept, &by_target, exit, sid);
                    let r = read(&kept, &by_target, sid, true);
                    [r, teardown(&kept, &by_target, exit, sid)]
                }
            };
            assert_eq!(
                detached.iter().filter(|d| **d).count(),
                1,
                "{place}: the half is detached once"
            );
            let k = kept.get(&sid).expect("kept for its window");
            assert_eq!(k.exit.conn, None, "{place}: the half is away");
            assert_eq!(
                k.resume_by_ms,
                Some(NOW + i64::from(WINDOW) * 1000),
                "{place}: it waits out the window"
            );
            drop(k);
            let set = by_target.get(&exit).expect("the device's set");
            assert!(!set.contains(&sid), "{place}: its id is out of the set");
            assert!(set.contains(&other), "{place}: the set's other id is kept");
        }
    }

    /// P1 — the claim's detach is compare-and-set on the claiming connection:
    /// a half a newer connection holds, or one already away, is left as it
    /// is; one on the connection detaches for the window, by the sooner of
    /// its `resume_by` and the window's end, and its id leaves the device's
    /// set; with no window, with the server's end, or past the record's
    /// retention, the entry is taken out.
    #[test]
    fn an_exit_claims_detach_is_compare_and_set_on_its_connection() {
        const NOW: i64 = 1_000_000;
        let gone = |k: Kept, window: u32, ended: bool| {
            let (kept, by_target) = (dashmap::DashMap::new(), dashmap::DashMap::new());
            let (sid, exit) = (ObjectId::new(), k.exit.agent_id);
            kept.insert(sid, k);
            by_target
                .entry(exit)
                .or_insert_with(HashSet::new)
                .insert(sid);
            let done = exit_claim_gone(&kept, &by_target, sid, "conn-1", NOW, window, ended);
            let indexed = by_target.get(&exit).is_some_and(|s| s.contains(&sid));
            let conn = kept.get(&sid).map(|k| k.exit.conn.clone());
            (done, conn, indexed)
        };

        let mut waiting = entry(None, Some("conn-1"), true, 3);
        waiting.resume_by_ms = Some(NOW + 5_000);
        let (done, conn, indexed) = gone(waiting, 60, false);
        assert!(
            matches!(
                done,
                ClaimGone::Detached { seq: 3, by, resume_by }
                    if by == NOW + 60_000 && resume_by == NOW + 5_000
            ),
            "detached by the sooner bound: {done:?}"
        );
        assert_eq!(conn, Some(None), "the half is away");
        assert!(!indexed, "its id is out of the device's set");

        let (done, conn, indexed) = gone(entry(Some("c"), Some("conn-2"), true, 3), 60, false);
        assert!(
            matches!(done, ClaimGone::Nothing),
            "a newer connection's: {done:?}"
        );
        assert_eq!(conn, Some(Some("conn-2".into())), "left on it");
        assert!(indexed, "and in the set");

        let (done, conn, _) = gone(entry(Some("c"), None, true, 3), 60, false);
        assert!(matches!(done, ClaimGone::Nothing), "already away: {done:?}");
        assert_eq!(conn, Some(None));

        let (done, conn, _) = gone(entry(Some("c"), Some("conn-1"), false, 3), 60, false);
        assert!(matches!(done, ClaimGone::Nothing), "not kept: {done:?}");
        assert_eq!(conn, Some(Some("conn-1".into())));

        for (window, ended, why) in [(0, false, "no window"), (60, true, "the server's end")] {
            let (done, conn, _) = gone(entry(Some("c"), Some("conn-1"), true, 3), window, ended);
            assert!(
                matches!(
                    done,
                    ClaimGone::Taken {
                        seq: 3,
                        expired: false,
                        ..
                    }
                ),
                "{why}: taken out, {done:?}"
            );
            assert_eq!(conn, None, "{why}: the entry is gone");
        }
        let mut retained = entry(Some("c"), Some("conn-1"), true, 3);
        retained.whole_until_ms = NOW;
        let (done, conn, _) = gone(retained, 60, false);
        assert!(
            matches!(
                done,
                ClaimGone::Taken {
                    seq: 3,
                    expired: true,
                    ..
                }
            ),
            "past the retention: {done:?}"
        );
        assert_eq!(conn, None);
    }

    /// P2 — a claim's rebuild works on the pod's entry, or on one made from
    /// the record when the pod holds none; after a commit that made the
    /// session whole here, an entry that has gone is not made again from the
    /// record, and the map is left as it is.
    #[test]
    fn a_whole_claims_rebuild_never_makes_a_gone_entry_from_the_record() {
        let kept = dashmap::DashMap::new();
        let sid = ObjectId::new();
        kept.insert(sid, entry(Some("client-conn"), None, true, 4));
        for whole in [false, true] {
            let conn = claimed_entry(&kept, sid, whole, || panic!("the pod's entry is used"))
                .map(|k| k.client.conn.clone());
            assert_eq!(
                conn,
                Some(Some("client-conn".into())),
                "the pod's entry (whole: {whole})"
            );
        }
        kept.clear();
        let made = claimed_entry(&kept, sid, false, || entry(None, None, true, 5)).map(|k| k.seq);
        assert_eq!(made, Some(5), "none here, not whole: made from the record");
        assert!(kept.contains_key(&sid));
        kept.clear();
        let made = claimed_entry(&kept, sid, true, || entry(None, None, true, 5)).map(|k| k.seq);
        assert_eq!(made, None, "gone after a whole commit: not made again");
        assert!(!kept.contains_key(&sid), "and the map is left as it is");
    }

    type KeptMap = dashmap::DashMap<ObjectId, Kept>;
    type TargetSets = dashmap::DashMap<ObjectId, HashSet<ObjectId>>;

    /// What a teardown started, in order, as a unit cell records it.
    #[derive(Debug)]
    enum Started {
        End {
            session_id: ObjectId,
            fence: Fence,
            source: TunnelEndSource,
        },
        Audit(Box<TunnelAuditEvent>),
        Detach(ObjectId),
        Timer(ObjectId),
    }

    /// A unit cell's record of what a teardown starts ([`Spawns`]).
    #[derive(Default)]
    struct Recorded(std::cell::RefCell<Vec<Started>>);

    impl Spawns for Recorded {
        fn end(
            &self,
            session_id: ObjectId,
            fence: Fence,
            _: Option<CloseReason>,
            source: TunnelEndSource,
        ) {
            self.0.borrow_mut().push(Started::End {
                session_id,
                fence,
                source,
            });
        }

        fn audit(&self, event: TunnelAuditEvent) {
            self.0.borrow_mut().push(Started::Audit(Box::new(event)));
        }

        fn detach(&self, session_id: ObjectId, _: HalfKey, _: i64, _: String, _: i64, _: i64) {
            self.0.borrow_mut().push(Started::Detach(session_id));
        }

        fn timer(&self, session_id: ObjectId, _: i64, _: i64) {
            self.0.borrow_mut().push(Started::Timer(session_id));
        }
    }

    /// The ends a teardown started, each as (session, source).
    fn ends_of(started: &[Started]) -> Vec<(ObjectId, TunnelEndSource)> {
        started
            .iter()
            .filter_map(|s| match s {
                Started::End {
                    session_id, source, ..
                } => Some((*session_id, *source)),
                _ => None,
            })
            .collect()
    }

    /// The audits a teardown started.
    fn audits_of(started: &[Started]) -> Vec<&TunnelAuditEvent> {
        started
            .iter()
            .filter_map(|s| match s {
                Started::Audit(a) => Some(a.as_ref()),
                _ => None,
            })
            .collect()
    }

    /// The connection `conn-1` of an exit device at its teardown, as the
    /// agent socket builds its context: no window, not ended by the server.
    fn exit_conn() -> AgentCtx {
        let (tx, _) = mpsc::channel(1);
        ctx(tx, &roomler_core::ws::writer::WsSender::dropping(1, 1).0)
    }

    /// A live kept entry whose exit half `ctx`'s connection holds, at `seq`,
    /// and whose client half is on `client` (none: away).
    fn held_by(ctx: &AgentCtx, client: Option<&str>, seq: i64) -> Kept {
        let mut k = entry(client, Some(ctx.conn_id.as_str()), true, seq);
        k.exit.agent_id = ctx.agent_id;
        k
    }

    /// The teardown of `ctx`'s connection on a pod that keeps `entries`, each
    /// in its exit's by-target set: what it started, in order, and the ids
    /// the exit's set holds after it.
    fn teardown_of(
        ctx: &AgentCtx,
        entries: Vec<(ObjectId, Kept)>,
    ) -> (Vec<Started>, HashSet<ObjectId>) {
        let (kept, by_target) = (KeptMap::new(), TargetSets::new());
        for (sid, k) in entries {
            by_target.entry(k.exit.agent_id).or_default().insert(sid);
            kept.insert(sid, k);
        }
        let spawns = Recorded::default();
        exit_teardown(&kept, &by_target, &spawns, ctx);
        let set = by_target
            .get(&ctx.agent_id)
            .map(|s| s.value().clone())
            .unwrap_or_default();
        (spawns.0.into_inner(), set)
    }

    /// #4706 — an exit's teardown with no window takes a kept session whose
    /// client half is away out for today's path, which tells only an attached
    /// client: the record ends (`drop`), and the close is audited here, once,
    /// named as the session's other ends name it ([`finish_entry`]).
    #[test]
    fn an_exits_teardown_with_no_window_audits_the_close_of_a_session_whose_client_is_away() {
        let ctx = exit_conn();
        let sid = ObjectId::new();
        let k = held_by(&ctx, None, 3);
        let (client, tenant, owner) = (k.client.agent_id, k.tenant_id, k.owner_user_id);
        let (started, set) = teardown_of(&ctx, vec![(sid, k)]);
        assert!(set.contains(&sid), "its id goes back for today's path");
        assert!(
            matches!(
                started.first(),
                Some(Started::End {
                    session_id,
                    fence: Fence::Decided {
                        seq: 3,
                        half: Some((HalfKey::Exit, c)),
                    },
                    source: TunnelEndSource::Drop,
                }) if *session_id == sid && c == "conn-1"
            ),
            "its record ends first, at the entry's number, on the exit half's connection: {started:?}"
        );
        let audits = audits_of(&started);
        assert_eq!(audits.len(), 1, "the close is audited once: {started:?}");
        let a = audits[0];
        assert_eq!(a.kind, TunnelAuditKind::PeerClose, "{a:?}");
        assert_eq!(
            (a.tunnel_session_id, a.tenant_id, a.user_id),
            (sid, tenant, owner),
            "{a:?}"
        );
        assert_eq!(
            (a.origin_agent_id, a.agent_id),
            (Some(client), ctx.agent_id),
            "the opener and the exit: {a:?}"
        );
    }

    /// #4706 — after the server's end of an exit's connection, its teardown
    /// ends a kept session whose client is away (`removed`) and audits its
    /// close. A removal takes each entry it ends before the kick, out of the
    /// exit's set, and audits that close there (`end_removed`, through
    /// [`finish_entry`]), so the kick's teardown meets only what the removal
    /// left: an entry past its budget or its read, or any entry of a
    /// connection the server ended for another reason. Whichever takes the
    /// entry audits the close, so each is audited once.
    #[test]
    fn after_the_servers_end_each_close_an_exits_teardown_meets_is_audited_once() {
        let ctx = exit_conn();
        ctx.server_ended.set();
        let (kept, by_target) = (KeptMap::new(), TargetSets::new());
        let (taken, left) = (ObjectId::new(), ObjectId::new());
        for sid in [taken, left] {
            kept.insert(sid, held_by(&ctx, None, 2));
            by_target.entry(ctx.agent_id).or_default().insert(sid);
        }
        let spawns = Recorded::default();
        // The removal takes `taken` and finishes it as `finish_entry` finishes
        // an entry whose exit is attached and whose client is away: out of
        // the exit's set, its close audited.
        let (_, k) = kept.remove(&taken).expect("the removal's take");
        unindex_session_target(&by_target, k.exit.agent_id, taken);
        spawn_close_audit(&spawns, taken, &k);
        // The kick's teardown.
        exit_teardown(&kept, &by_target, &spawns, &ctx);
        let started = spawns.0.into_inner();
        assert_eq!(
            ends_of(&started),
            vec![(left, TunnelEndSource::Removed)],
            "only what the removal left ends here: {started:?}"
        );
        for (sid, which) in [(taken, "the removal's"), (left, "the teardown's")] {
            let closes = audits_of(&started)
                .iter()
                .filter(|a| a.tunnel_session_id == sid && a.kind == TunnelAuditKind::PeerClose)
                .count();
            assert_eq!(closes, 1, "{which} close is audited once: {started:?}");
        }
    }

    /// #4706 — what an exit's teardown never audits: a session whose client
    /// is attached (today's path tells it, and its own terminate audits the
    /// close), one whose record's retention ran out while whole (nothing is
    /// written: the record may be gone), and one it detaches for its window
    /// (the session goes on).
    #[test]
    fn an_exits_teardown_audits_no_close_that_a_client_answers_or_that_does_not_end() {
        let ctx = exit_conn();
        let attached = ObjectId::new();
        let (started, set) = teardown_of(
            &ctx,
            vec![(attached, held_by(&ctx, Some("client-conn"), 1))],
        );
        assert_eq!(
            ends_of(&started),
            vec![(attached, TunnelEndSource::Drop)],
            "its client attached: the record ends: {started:?}"
        );
        assert!(
            audits_of(&started).is_empty(),
            "and its client's own terminate audits the close: {started:?}"
        );
        assert!(set.contains(&attached), "its id goes back for today's path");

        let retained = ObjectId::new();
        let mut k = held_by(&ctx, None, 1);
        k.whole_until_ms = 0;
        let (started, set) = teardown_of(&ctx, vec![(retained, k)]);
        assert!(
            started.is_empty(),
            "past the record's retention, its client away: nothing is written: {started:?}"
        );
        assert!(set.contains(&retained), "its id goes back for today's path");

        ctx.tunnel.window.set(60);
        let waiting = ObjectId::new();
        let (started, set) = teardown_of(&ctx, vec![(waiting, held_by(&ctx, None, 1))]);
        assert!(
            matches!(
                started.as_slice(),
                [Started::Detach(d), Started::Timer(t)] if *d == waiting && *t == waiting
            ),
            "with a window: detached and timed, nothing ended or audited: {started:?}"
        );
        assert!(!set.contains(&waiting), "its id stays out of the set");
    }
}
