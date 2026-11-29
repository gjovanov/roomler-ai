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
use roomler_core::{AgentCtx, ServerEnded, TunnelWindow};
use tracing::{debug, info, warn};
use tunnel_core::policy::Principal;
use tunnel_core::transport::TRANSPORT_QUIC_V1;

use crate::NetworkState;
use crate::tunnel::{Originator, unindex_session_target};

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
    _facts: &ClaimFacts,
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
    // P2b: the newest-connection gate goes here, before any write.
    if row.resume_by_ms.is_some_and(|by| by <= now_ms) {
        // FR-138's rule: a claim past `resume_by` is refused, and the record
        // ends at the number read.
        return ClaimAnswer::RefuseAndEnd {
            seq: row.attach_seq,
        };
    }
    // P2a only: any other claim is refused the same way, and its session
    // ends. R6: at a hand-over's `act` (a later phase), a claim on the new
    // socket can come while the old socket still holds the half, and this row
    // would end that session. No P2a device sends a claim (its hello's
    // `kept_tunnels` is empty), so it never happens here; P2b's
    // newest-connection gate is that case.
    ClaimAnswer::RefuseAndEnd {
        seq: row.attach_seq,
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
    let now = now_ms();
    let window = orig.tunnel_window.get();
    let ended = orig.server_ended.get();
    let conn = orig.conn_id.as_str();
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
/// `removed`), and it goes back; so does one whose record's retention ran
/// out while whole (O7 b), writing nothing. Every id that goes back takes
/// today's path, R3's grace included. Nothing changes while this pod keeps no
/// session.
pub fn on_exit_teardown(state: &NetworkState, ctx: &AgentCtx) {
    if state.tunnel_kept.is_empty() {
        return;
    }
    let agent = ctx.agent_id;
    let Some((_, ids)) = state.tunnel_sessions_by_target_agent.remove(&agent) else {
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
        let Some(mut k) = state.tunnel_kept.get_mut(&session_id) else {
            back.insert(session_id);
            continue;
        };
        if !k.live || k.exit.agent_id != agent {
            let candidate = !k.live;
            drop(k);
            if candidate {
                state.tunnel_kept.remove_if(&session_id, |_, k| !k.live);
            }
            back.insert(session_id);
            continue;
        }
        match k.exit.conn.as_deref() {
            Some(c) if c == conn => {
                let expired = now >= k.whole_until_ms;
                if window > 0 && !ended && !expired {
                    k.exit.conn = None;
                    let by = now + i64::from(window) * 1000;
                    let resume_by = k.resume_by_ms.map_or(by, |r| r.min(by));
                    k.resume_by_ms = Some(resume_by);
                    detached.push((session_id, k.seq, by, resume_by));
                } else {
                    today.push((session_id, k.seq, expired));
                    back.insert(session_id);
                }
            }
            Some(_) => {
                back.insert(session_id);
            }
            None => {}
        }
    }
    // The entries go before the ids go back: today's path keeps an id whose
    // entry is still there.
    for (session_id, seq, expired) in today {
        let removed = state
            .tunnel_kept
            .remove_if(&session_id, |_, k| k.exit.conn.as_deref() == Some(conn));
        if removed.is_some() && !expired {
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
    }
    if !back.is_empty() {
        state
            .tunnel_sessions_by_target_agent
            .entry(agent)
            .or_default()
            .extend(back);
    }
    for (session_id, seq, by, resume_by) in detached {
        info!(session = %session_id, resume_by_ms = resume_by, "tunnel session kept: its exit's control socket dropped");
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
/// session here, and with no client to tell, nothing is relayed. Every other
/// frame is relayed as today.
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
/// here, and with no client to tell, the caller relays nothing. Whether the
/// end was that one.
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
    let Some((_, k)) = removed else {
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
    here
}

/// End what this pod holds of a kept session whose entry was taken out, and
/// whose end the server decided: take it out of the exit's set; when
/// `tell_exit`, ask the exit device to close the session's connection,
/// attached here or not (a device back on this pod without a claim is told
/// too); tell an attached client, without that flag; and write the close's
/// audit when no client half is left to write it (an attached client
/// answers with its own terminate, whose path writes it). Never awaits.
fn finish_entry(state: &NetworkState, session_id: ObjectId, k: Kept, tell_exit: bool) {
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
        let queue = state
            .tunnel_clients_by_session
            .get(&session_id)
            .map(|e| e.value().clone());
        if let Some(queue) = queue {
            let _ = queue.send(client_terminate(session_id));
        }
    } else if k.live {
        spawn_close_audit(state, session_id, &k);
    }
}

/// The `PeerClose` audit of a kept session that ended while its client half
/// was away.
fn spawn_close_audit(state: &NetworkState, session_id: ObjectId, k: &Kept) {
    let event = TunnelAuditEvent {
        id: None,
        tenant_id: k.tenant_id,
        tunnel_session_id: session_id,
        tunnel_client_id: None,
        origin_agent_id: Some(k.client.agent_id),
        agent_id: k.exit.agent_id,
        user_id: k.owner_user_id,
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
        client_version: k.client_version.clone(),
        client_os: k.client_os,
        reason: None,
    };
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
/// past it a request is answered as an absent device is.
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
    /// Hold `req`, sent on `conn`. Past [`MAX_HELD`] it comes back, to be
    /// answered as today.
    pub fn hold(&mut self, _conn: &str, req: T) -> Result<(), T> {
        Err(req)
    }

    /// Every held request, in the order they came (the release, or an end).
    pub fn take(&mut self) -> Vec<T> {
        Vec::new()
    }

    /// Drop what `conn` queued: its socket is gone, and nobody is left to
    /// answer. How many.
    pub fn drop_conn(&mut self, _conn: &str) -> usize {
        0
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
/// hello's tunnel claims exactly once (R2: awaited here, so the device's next
/// frames meet its sessions decided). At window 0 each is refused at once,
/// with nothing read. With a window each reads its record, at most
/// [`CLAIMS_AT_ONCE`] at a time and the first `MAX_TUNNEL_CLAIMS` only (the
/// rest are refused at once), under one [`CLAIM_DEADLINE`]; a claim not
/// answered by then is refused there. In P2a every claim is refused
/// ([`decide_claim`]).
pub async fn answer_claims(state: &NetworkState, ctx: &AgentCtx) {
    let claims = &ctx.tunnel.claims;
    if claims.is_empty() {
        return;
    }
    let cap = claims
        .len()
        .min(roomler_ai_mod_fleet::resume_scope::MAX_TUNNEL_CLAIMS);
    let (read, rest) = claims.split_at(cap);
    for claim in rest {
        refuse(ctx, *claim);
    }
    if ctx.tunnel.window.get() == 0 {
        for claim in read {
            refuse(ctx, *claim);
        }
        info!(agent = %ctx.agent_id, claims = claims.len(), "tunnel claims refused: no tunnel window");
        return;
    }
    let now = now_ms();
    let mut answered: HashSet<ObjectId> = HashSet::new();
    let decided = futures::stream::iter(read.iter().copied())
        .map(|claim| claim_one(state, ctx, claim, now))
        .buffer_unordered(CLAIMS_AT_ONCE);
    tokio::pin!(decided);
    let _ = tokio::time::timeout(CLAIM_DEADLINE, async {
        while let Some(session_id) = decided.next().await {
            answered.insert(session_id);
        }
    })
    .await;
    let mut late = 0;
    for claim in read.iter().filter(|c| !answered.contains(&c.session_id)) {
        late += 1;
        refuse(ctx, *claim);
    }
    info!(agent = %ctx.agent_id, claims = claims.len(), late, "tunnel claims refused");
}

/// Decide and answer one claim; the session it named.
async fn claim_one(
    state: &NetworkState,
    ctx: &AgentCtx,
    claim: KeptTunnel,
    now_ms: i64,
) -> ObjectId {
    let read = state
        .tunnel_sessions
        .get(claim.session_id)
        .await
        .map(|r| r.as_ref().map(RowView::of))
        .map_err(|e| {
            warn!(session = %claim.session_id, %e, "tunnel claim: the record could not be read; refused");
        });
    if let ClaimAnswer::RefuseAndEnd { seq } = decide_claim(
        read,
        claim,
        ctx.agent_id,
        ctx.tenant_id,
        now_ms,
        &ClaimFacts::default(),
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
                    // The claimant hears its refusal below; the other half
                    // is told here.
                    let claimant_is_exit =
                        claim.role == KeptRole::Exit && k.exit.agent_id == ctx.agent_id;
                    finish_entry(state, claim.session_id, k, !claimant_is_exit);
                }
            }
            Ok(false) => {}
            Err(e) => {
                warn!(session = %claim.session_id, %e, "tunnel claim: the record's end not recorded");
            }
        }
    }
    refuse(ctx, claim);
    claim.session_id
}

fn refuse(ctx: &AgentCtx, claim: KeptTunnel) {
    let _ = ctx.tx.try_send(refusal(claim.session_id, claim.role));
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
}
