// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! WebSocket signaling loop against `/ws?role=agent&tid=...`, the agent token
//! in `Authorization: Bearer` (#3656, [`crate::ws_connect::dial`]).
//!
//! Handles the full rc:* handshake and owns a map of per-session
//! [`AgentPeer`] values that back each live WebRTC PeerConnection.
//!
//! Reconnect strategy: exponential backoff capped at 60 s, restarted at 1 s by
//! a connection that lived (#2221). An HTTP 401 on upgrade is `AuthRejected`:
//! one token recovery (FR-103), then the auth ladder (30 s, 60 s, 5 min, then
//! hourly) with the re-enrollment sentinel; it never exits. A device whose row
//! is gone hears that 401 too (#2463). Only a typed `rc:goodbye` is fatal.

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use roomler_ai_remote_control::{
    models::{AgentCaps, DisplayInfo, EndReason, OsKind, ProtocolKind, RpcCap},
    signaling::{
        AgentCloseReason, ClientMsg, CloseReason, LIMIT_NO_COMMON_CODEC, LIMIT_NO_REQUEST,
        ServerMsg,
    },
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::config::AgentConfig;
use crate::error_chain::error_chain;
use crate::indicator::ViewerIndicator;
use crate::notify;
use crate::peer::AgentPeer;
use crate::session_table::{ConnExit, SessionTable, TablePeer};
use crate::tunnel::quic_setup::{Begin, QuicSetupError, Settled};
use crate::watchdog;
use tunnel_core::localapi::OverlayView;
use tunnel_core::transport::relay;
use tunnel_core::transport::webrtc_dc::Gather;

/// Capacity of the outbound channel peers use to push `ClientMsg` back into
/// the signaling loop (ICE trickles, terminate signals). 64 is generous for
/// one session's ICE gather phase.
const PEER_OUTBOUND_CAP: usize = 64;

/// Per-flow `connect()` budget for `rc:tunnel.tcp.forward` requests.
/// Matches the dialer's default — see `tunnel::dialer::DEFAULT_TIMEOUT`.
const TUNNEL_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// rc.58: hard upper bound on a single `connect_async` attempt. Without
/// a wrapper, a hung TLS handshake (e.g. server-side renegotiation
/// race against a rustls client that refuses re-negotiation) sits
/// inside `connect_async` indefinitely and the outer backoff ladder
/// never fires. 30 s is much longer than a healthy WSS handshake
/// (<1 s typical) and short enough that the operator notices in field
/// logs. Timeouts are routed through `ConnectError::Transient` so the
/// backoff loop handles them like any other connection failure.
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Receive-liveness deadline for the ESTABLISHED control WS. The server
/// auto-pongs our 25 s keepalive Pings, so a healthy link never goes this
/// long (3 keepalive periods + margin) without SOME inbound frame. Send
/// success alone proves nothing: a TLS-inspecting corp middlebox terminates
/// TCP locally and keeps ACKing our Pings after its upstream leg has died —
/// field case WINHOST-A 2026-08-02, where the agent sat "connected" for 45+
/// minutes after a server pod roll while registered on no pod (heartbeats,
/// log uploads and overlay all fine; rc/tunnel dead). Reconnect must key on
/// frames RECEIVED, not frames sent.
pub(crate) const WS_RX_DEADLINE: Duration = Duration::from_secs(80);

/// The control WS's keepalive Ping period: nginx and K8s ingress commonly
/// idle-close a WS after 60-120 s of silence.
const WS_KEEPALIVE_EVERY: Duration = Duration::from_secs(25);

/// #3530 — how quiet the control WS gets while the loop runs: a keepalive
/// whose pong was not read yet, and the period before it. A silence past the
/// RX deadline that a late keepalive tick covers but for this slack is the
/// agent's own pause ([`tunnel_core::frozen::did_not_run_for`]).
const WS_QUIET_WHILE_RUNNING: Duration = Duration::from_secs(2 * WS_KEEPALIVE_EVERY.as_secs());

/// #3530 — the session ended because this agent did not run: frozen (SIGSTOP,
/// a cgroup freeze, a VM pause) for most of the silence that tripped
/// [`WS_RX_DEADLINE`] or before a send or read that failed
/// ([`session_ended`]), or asleep (the keepalive's wall-vs-monotonic check).
/// No connect was tried and none failed, so the reconnect line says so.
#[derive(Debug)]
struct AgentDidNotRun(String);

impl std::fmt::Display for AgentDidNotRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AgentDidNotRun {}

/// #3530 — the shortest pause a failed send or read is put down to. The
/// RX-deadline line cannot name a shorter one (its deadline less a running
/// loop's quiet), and this floor keeps the three exits on the same terms. A
/// loop that ran but sat in one arm stays under it, such as a send that
/// wedged for [`WS_SEND_TIMEOUT`] when a corp VPN captured the route, and
/// keeps today's line.
const WS_PAUSE_MIN: Duration =
    Duration::from_secs(WS_RX_DEADLINE.as_secs() - WS_QUIET_WHILE_RUNNING.as_secs());

/// #3530 — the error that ends a session on a failed send or read (`ctx`),
/// put down to this agent's own pause when the loop's lateness explains it.
/// After a long freeze the far end has reset the socket, and whichever arm
/// `select!` runs first at the thaw can hit the reset before the keepalive's
/// RX deadline does. On a lab guest after a 152 s SIGSTOP that was
/// `Broken pipe` on the heartbeat, and `Connection reset without closing
/// handshake` on the read. The reconnect then logged "connect failed",
/// though no connect was tried.
///
/// `silent` is the time since the last frame read, and `since_keepalive` the
/// time since the keepalive arm last ran, both read as the arm starts. The
/// part of `since_keepalive` past [`WS_KEEPALIVE_EVERY`] is the lateness the
/// keepalive tick would report if it ran now. If the keepalive arm already
/// ran at the thaw, its tick reported that lateness itself, and `pause` kept
/// it ([`RememberedPause`]). The larger of the two is the loop's lateness. A
/// running loop has neither, so the error keeps `ctx` alone, as before.
///
/// ⚠️ Wording only: the error keeps its own type under the new context, so
/// the reconnect reads it as before (FR-28's 502 check downcasts it).
fn session_ended(
    ctx: &'static str,
    e: anyhow::Error,
    silent: Duration,
    since_keepalive: Duration,
    pause: RememberedPause,
) -> anyhow::Error {
    let late = since_keepalive
        .saturating_sub(WS_KEEPALIVE_EVERY)
        .max(pause.late());
    match tunnel_core::frozen::did_not_run_for(silent, late, WS_QUIET_WHILE_RUNNING)
        .filter(|paused| *paused >= WS_PAUSE_MIN)
    {
        Some(paused) => {
            let why = format!(
                "{ctx}: {}: this agent did not run for ~{} s before it (frozen or suspended)",
                error_chain(e.as_ref()),
                paused.as_secs()
            );
            e.context(AgentDidNotRun(why))
        }
        None => e.context(ctx),
    }
}

/// #3530 — the keepalive tick's lateness, kept while it reads as a pause (at
/// least [`WS_PAUSE_MIN`]) until a tick comes on time again. With
/// `MissedTickBehavior::Delay` that is the next one, about 25 s later.
///
/// It is for a send or read that fails after the keepalive arm ran at a
/// thaw. The far end closed the socket during the freeze, but the frames it
/// sent before its close sit ahead of the error. Each read of one refreshes
/// `last_rx`, so the RX deadline does not trip, and gives the keepalive arm
/// another turn, which restarts `skew_mono`. On a lab guest thawed from a
/// 152 s SIGSTOP, the read failed 2.6 ms later and logged "connect failed".
///
/// One per session, beside `skew_mono`: a new session starts with none.
#[derive(Debug, Default, Clone, Copy)]
struct RememberedPause(Option<Duration>);

impl RememberedPause {
    /// One keepalive tick, `late` past its due instant. A pause is kept, and
    /// a tick under [`WS_PAUSE_MIN`] clears it.
    fn tick(&mut self, late: Duration) {
        self.0 = (late >= WS_PAUSE_MIN).then_some(late);
    }

    fn late(self) -> Duration {
        self.0.unwrap_or_default()
    }
}

/// Hard bound on a single WS frame WRITE on the established connection.
/// Every select arm awaits its sends inline, so one wedged `ws.send`
/// freezes the whole loop: no arm runs, no `watchdog::tick`, and at 90 s
/// the process watchdog kills the worker. Field case WINHOST-A 2026-08-15
/// 13:42:47Z — a corp-VPN connect captured the default route mid-flight,
/// the kernel kept retransmitting the WS TCP stream into the void, the
/// loop froze on a send and `stalled=signaling=92s` turned a routing
/// blip into a process death: full overlay teardown, warm relay
/// allocations lost, >2 min blackout. A send that can't complete in 15 s
/// IS a dead connection — surface it as `ConnectError::Transient` and
/// let the reconnect ladder cycle the WS (the persistent overlay runtime
/// rides through WS reconnects untouched; the `SignalingPumpGuard`
/// disarms the stall budget during backoff). 15 s tolerates a slow-but-
/// alive link (3 missed RTOs) and leaves 75 s of watchdog headroom.
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(15);

/// Hard bound on one session's `get_stats()` read in the heartbeat arm.
/// webrtc-rs stats await internal ICE locks; on a peer whose network was
/// just captured (corp-VPN connect mid-RC-session) those locks are held by
/// tasks retransmitting into the void, and the await blocks for MINUTES —
/// field WINHOST-A 2026-08-15, FOUR `stalled=signaling=9xs` process deaths
/// in one day (09:48, 13:42, 18:22, 19:13), the last two AFTER the WS
/// writes were bounded: the freeze was never only the socket. Telemetry is
/// decorative — a wedged peer forfeits its stats round, the loop moves on.
const SESSION_STATS_BUDGET: Duration = Duration::from_secs(3);

/// Hard bound on one peer's `pc.close()` during connection teardown — the
/// same webrtc-internals hang class as [`SESSION_STATS_BUDGET`], on the
/// paths that run BEFORE the reconnect can start (`SessionTable` &c.).
/// Bounding it is safe: the P6 session-scoped teardown (arbiter dereg,
/// display-match release) runs in `AgentPeer`'s Drop on every path, so an
/// expired close forfeits only the polite goodbye to a peer that is
/// unreachable anyway.
pub(crate) const PEER_CLOSE_BUDGET: Duration = Duration::from_secs(5);

/// FR-27 P10 — how long the host's Disconnect keeps the peer up AFTER the
/// server has been told, so the viewer hears the reason over signalling
/// before it sees the peer die.
///
/// The order is the whole fix. Before P10 the peer was closed first (up to
/// [`PEER_CLOSE_BUDGET`]) and the server told after, and the browser's
/// control data-channel `onclose` won every time: it read the drop as an
/// ordinary one, scheduled a reconnect, and hung the old session up itself
/// — so the audit said `controller_hangup` and the viewer was back within
/// 3 s of the person at the device sending it away. Now the Terminate goes
/// out first; the hub forwards it to the controller BEFORE it echoes it to
/// us; the viewer closes as "ended by the person at the device" and tears
/// its own peer down. The grace only covers a slow signalling path. On a
/// dead control WS there is nothing to wait for and the close is immediate.
///
/// `ROOMLERD_HOST_DISCONNECT_GRACE_MS` overrides it, `0` restoring the
/// pre-P10 timing (the kill switch), capped at [`PEER_CLOSE_BUDGET`].
const HOST_DISCONNECT_GRACE_DEFAULT: Duration = Duration::from_millis(1000);

/// The grace from the environment, or the default. Read per Disconnect: it
/// is a field knob, and a daemon that has to restart to honour it is one
/// nobody will set.
fn host_disconnect_grace() -> Duration {
    host_disconnect_grace_from(
        std::env::var("ROOMLERD_HOST_DISCONNECT_GRACE_MS")
            .ok()
            .as_deref(),
    )
}

fn host_disconnect_grace_from(raw: Option<&str>) -> Duration {
    match raw.map(str::trim).and_then(|s| s.parse::<u64>().ok()) {
        Some(ms) => Duration::from_millis(ms).min(PEER_CLOSE_BUDGET),
        None => HOST_DISCONNECT_GRACE_DEFAULT,
    }
}

/// The host's Disconnect on the wire: one function, so a test holds its spelling.
fn host_disconnect_terminate(session_id: bson::oid::ObjectId) -> ClientMsg {
    ClientMsg::Terminate {
        session_id,
        reason: EndReason::HostDisconnect,
        limit: None,
    }
}

/// FR-101 P4b-2 — the idle limit on the wire: the reason every server knows, and
/// the limit a newer one names to the viewer and the audit (an older server
/// ignores `limit` and ends the session as `IdleTimeout` all the same).
fn idle_terminate(session_id: bson::oid::ObjectId) -> ClientMsg {
    ClientMsg::Terminate {
        session_id,
        reason: EndReason::IdleTimeout,
        limit: Some("idle".to_string()),
    }
}

/// FR-101 P4b-2 — why the DEVICE is ending a session: Disconnect at the device
/// (FR-27 P10), idle past its limit (`session_idle`), or an RTP pump with no
/// encoder (#3245). All end alike: said first, closed after the grace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceEnd {
    HostDisconnect(crate::rc_sessions::Via),
    Idle,
    NoVideo,
}

impl DeviceEnd {
    fn terminate(self, session_id: bson::oid::ObjectId) -> ClientMsg {
        match self {
            Self::HostDisconnect(_) => host_disconnect_terminate(session_id),
            Self::Idle => idle_terminate(session_id),
            Self::NoVideo => crate::peer::no_video_terminate(session_id),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::HostDisconnect(_) => "host_disconnect",
            Self::Idle => "idle_timeout",
            Self::NoVideo => "no_video",
        }
    }
}

/// The next session the device ends, from either channel. Both `recv`s are
/// cancel-safe, so losing the outer `select!` drops no hand-back.
async fn device_end(
    kill_rx: &mut mpsc::Receiver<crate::rc_sessions::KillOrder>,
    idle_rx: &mut mpsc::Receiver<bson::oid::ObjectId>,
) -> Option<(bson::oid::ObjectId, DeviceEnd)> {
    tokio::select! {
        Some((sid, via)) = kill_rx.recv() => Some((sid, DeviceEnd::HostDisconnect(via))),
        Some(sid) = idle_rx.recv() => Some((sid, DeviceEnd::Idle)),
        else => None,
    }
}

/// Run a session's peer close (a remote-control or a tunnel peer) within
/// [`PEER_CLOSE_BUDGET`], and SAY so when the budget runs out (#1738). The
/// session-scoped teardown still runs in Drop. #3716: the caller stops waiting
/// at the budget, the close does not. `AgentPeer::close` and `TunnelPeer::close`
/// run it on a task of its own ([`crate::peer_close::close`]); dropped half done,
/// it left its ICE agent, sockets and SCTP association alive for good. Every
/// close site goes through here so that an overrun never happens without a line.
pub(crate) async fn close_within_budget(
    close: impl std::future::Future<Output = ()>,
    session: bson::oid::ObjectId,
    why: &'static str,
) {
    if tokio::time::timeout(PEER_CLOSE_BUDGET, close)
        .await
        .is_err()
    {
        warn!(
            session = %session,
            why,
            budget_ms = PEER_CLOSE_BUDGET.as_millis() as u64,
            "peer close overran its budget — it goes on in the background (#3716)"
        );
    }
}

/// FR-27 — how long to wait for the tray's start before deciding this host has
/// no on-screen prompt surface. #3983: the road to the tray is asked after it,
/// not inside it (`companion::up_for_a_question`, which asserts that both stay
/// under `CONSENT_VERDICT_GRACE`, `crates/remote_control/src/consent.rs:149`).
/// Bounded because the probe shells out (`launchctl`, `loginctl`, `systemd-run`,
/// `tasklist`) and the attended prompt is already counting down against a 30 s
/// window the controller shares: a large slice of it spent on a wedged helper
/// would turn a slow answer into no answer. A timeout is treated as "no
/// surface", which is the same thing the operator experiences.
pub(crate) const COMPANION_START_BUDGET: Duration = Duration::from_secs(3);

/// What `rc:request` resolves for a session and `rc:sdp.offer` reads:
/// P6's controller display name and the device policy's input mode, FR-27's
/// asking org (the "Being viewed by" banner is raised at peer-build time, not
/// request time), FR-85 P3b's record-channel context, #1882's overlay
/// decision, FR-101 P4b-2's idle limit in seconds (armed once the session
/// is live), and FR-99 P3b's lock ask (handed to `lock_on_end` as the session
/// goes live).
type SessionMeta = (
    String,
    Option<roomler_ai_remote_control::models::InputMode>,
    Option<String>,
    Option<RecordMeta>,
    crate::rc_overlay::RcOverlay,
    Option<u32>,
    Option<roomler_ai_remote_control::models::LockOnEnd>,
    // FR-135 §7.1 — a delegating daemon's `rc_media_legacy` entries
    // (`SessionParams::media_legacy`); `None` on a session this process
    // resolved itself.
    Option<String>,
);

/// FR-85 P3b — what a session's `record` channel needs, resolved when the
/// session is requested and read when its peer is built.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(feature = "recording"), allow(dead_code))]
pub(crate) struct RecordMeta {
    controller_user_id: bson::oid::ObjectId,
    /// `Some(window)` = the session was consented on the host, so a
    /// recording asks again; `None` = auto-granted.
    prompt_window: Option<Duration>,
}

/// What the agent puts on the wire for a resolved host consent prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConsentReply {
    pub granted: bool,
    /// FR-27 — WHY, when the answer is no. A bare `false` reaches the
    /// controller as "the user denied your request", which is a lie whenever
    /// the truth is that the prompt stood unanswered, or that nothing could
    /// raise one.
    pub reason: Option<roomler_ai_remote_control::consent::ConsentDenyReason>,
}

/// Map a prompt's [`crate::consent::Decision`] to the `rc:consent` the agent
/// sends — or to `None`, meaning **send nothing**.
///
/// `have_surface` is whether a human could have been asked at all: a timeout
/// with no surface is `no_prompt_surface`, not `timeout`.
///
/// #1632 — `Cancelled` is the one decision with no reply. The prompt was
/// withdrawn because the session it asked about was terminated (the
/// controller closed its tab, switched device, or the server timed the
/// session out first), so the server has already forgotten the session and
/// no verdict is owed; a `granted:false` would only be audited against
/// nothing, or read as a refusal nobody made.
/// #2416 — a consent prompt's answer, or [`Decision::Cancelled`] once the
/// control socket it came over has closed (a server roll reset it, the network
/// dropped). Its session went with that socket: a viewer that redials asks
/// again under a new session id, and an answer to this one could only fail to
/// send. On 0.4.141 the native panel stayed up, answerable, beside the new
/// session's question, and its Approve did nothing ("outbound consent send
/// failed (channel closed)"). Withdrawn here, as a `Terminate` would withdraw
/// it: dropping `prompt` clears the broker's pending entry and the companion's
/// `.pending` marker, and the caller takes the panel and the notification down.
///
/// `outbound` is this connection's sender. Its receiver lives in the
/// connection's loop, so `closed()` resolves when that connection ends and
/// never before. A decision that is ready at the same moment wins.
///
/// [`Decision::Cancelled`]: crate::consent::Decision::Cancelled
pub(crate) async fn await_prompt_or_socket_end(
    prompt: impl std::future::Future<Output = crate::consent::Decision>,
    outbound: &mpsc::Sender<ClientMsg>,
    session_hex: &str,
) -> crate::consent::Decision {
    tokio::select! {
        biased;
        decision = prompt => decision,
        () = outbound.closed() => {
            info!(
                session = %session_hex,
                "consent prompt withdrawn — its control socket closed before an answer (#2416)"
            );
            crate::consent::Decision::Cancelled
        }
    }
}

pub(crate) fn consent_reply(
    decision: crate::consent::Decision,
    have_surface: bool,
) -> Option<ConsentReply> {
    use crate::consent::Decision;
    use roomler_ai_remote_control::consent::ConsentDenyReason;
    let reason = match decision {
        Decision::Granted | Decision::Denied => None,
        Decision::Timeout if !have_surface => Some(ConsentDenyReason::NoPromptSurface),
        Decision::Timeout => Some(ConsentDenyReason::HostTimeout),
        Decision::Cancelled => return None,
    };
    Some(ConsentReply {
        granted: decision.granted(),
        reason,
    })
}

/// Pong-RTT degradation bound for the control WS. Field winhost-a 2026-08-15
/// ~20:00Z: a WS that SURVIVED a corp-VPN route capture kept "working"
/// with application round-trips over 60 s — every send completed into the
/// local TCP
/// buffer ([`WS_SEND_TIMEOUT`] never fired) and frames DID eventually
/// arrive (the RX deadline never fired), but overlay relay grants and
/// fleet-RPC rode a molasses path: the primary org's pairs sat
/// carrier-less while the SECONDARY org, whose WS had reconnected fresh
/// after the capture, relayed fine. Liveness checks cannot see this; only
/// latency can. The keepalive ping carries its send time and the echoed
/// pong measures the true round trip.
const WS_PONG_RTT_DEGRADED: Duration = Duration::from_secs(20);

/// Consecutive degraded pongs before the WS is cycled — one slow pong can
/// be a scheduler/GC blip; two spaced a keepalive interval apart is a path
/// verdict. A ping whose pong hasn't arrived within
/// [`WS_PONG_RTT_DEGRADED`] by the next keepalive check counts as a strike
/// too — waiting for the late pong itself made each verdict cost a full
/// zombie round-trip (field 2026-08-15: 41 s RTT ⇒ conviction at ~90 s;
/// with missing-pong strikes + [`WS_PING_RETRY_ACCEL`] it lands ≈ 50-65 s,
/// and the relay rebuild escapes the zombie one round-trip sooner).
const WS_PONG_RTT_STRIKES: u32 = 2;

/// After the FIRST strike the keepalive re-arms at this interval instead of
/// the normal 25 s, so the confirming verdict lands quickly. Only the
/// cadence accelerates — the [`WS_PONG_RTT_DEGRADED`] deadline per ping is
/// unchanged, so a healthy-but-jittery link still gets its full window to
/// answer before the second strike.
const WS_PING_RETRY_ACCEL: Duration = Duration::from_secs(10);

/// Slowness-cycle treadmill cap: consecutive YOUNG connections (see
/// [`WS_TREADMILL_FRESH_WINDOW`]) convicted for RTT degradation before the
/// loop stops cycling and HOLDS the alive-but-slow WS instead.
///
/// The degraded-cycle verdict exists for the regime where a fresh
/// connection escapes a zombie (field 2026-08-15: the secondary org
/// reconnected fresh after a capture and relayed fine while the primary's
/// grandfathered WS crawled). But the OPPOSITE regime is just as real
/// (field 2026-08-17, winhost-a in-VPN morning): Check Point throttled EVERY
/// connection to ~41 s RTTs, so each cycle bought a fresh WS that
/// re-convicted within 2-3 min — a treadmill whose collateral was worse
/// than the slowness itself (each cycle flaps server presence
/// offline→online, so every peer's netmap churns and half-rebuilt pairs
/// park "blocked"; grants/netmap/exec stall in every down-window). Two
/// consecutive fresh connections that ALSO went slow prove cycling is not
/// helping — from then on slowness only detects (logged, strikes reset),
/// never selects the cycle. True deadness still convicts: the
/// [`WS_RX_DEADLINE`] path and send failures are untouched.
const WS_SLOWNESS_TREADMILL_CAP: u32 = 2;

/// A connection that stayed healthy at least this long before its first
/// degradation verdict starts a FRESH slowness episode (treadmill counter
/// rearms at 1): the path evidently worked, so cycling deserves another
/// chance. Connections convicted younger than this are treadmill evidence.
const WS_TREADMILL_FRESH_WINDOW: Duration = Duration::from_secs(600);

/// `true` = HOLD the degraded-but-alive WS (cycling has been shown not to
/// help); `false` = cycle as before. Books this conviction on the
/// cross-connection counter either way.
fn slowness_treadmill_holds(cycles: &mut u32, connection_age: Duration) -> bool {
    if connection_age >= WS_TREADMILL_FRESH_WINDOW {
        *cycles = 1;
        return false;
    }
    *cycles = cycles.saturating_add(1);
    *cycles > WS_SLOWNESS_TREADMILL_CAP
}

/// netstate PR-2 — a MAJOR network change (default route moved / addresses
/// vanished) probes the control WS immediately: a ping with this deadline,
/// [`WS_NETCHANGE_PROBE_STRIKES`] chances. The first cut (5 s, single
/// strike) cycled WORKING sockets all over an in-VPN host: under Check
/// Point throttle a healthy WS legitimately answers in 6-15 s, and the
/// route-flap storm re-fired the probe every couple of minutes — reattach
/// loops, netmap/grant starvation, every pair "blocked" (field 2026-08-16
/// 19:0xZ). 2×10 s convicts a genuinely dead socket in ≤20 s — still 2-4×
/// faster than the organic path — while a slow-but-alive one survives.
pub(crate) const WS_NETCHANGE_PROBE_DEADLINE: Duration = Duration::from_secs(10);

/// Missed probe windows before the WS is cycled (see above).
pub(crate) const WS_NETCHANGE_PROBE_STRIKES: u8 = 2;

/// netstate PR-2 — the delta receiver, feature-shaped: the overlay builds
/// subscribe to the process-wide monitor; a no-overlay build has no
/// subsystem, and its arm hears only a change a test tells it ([`simulate`]).
#[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
type NetDeltaRx = tokio::sync::broadcast::Receiver<tunnel_core::overlay::netstate::NetDelta>;
#[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
type NetDeltaRx = simulate::Changes;

/// Yield the summary of the next MATERIAL+MAJOR network delta; pend forever
/// with no subscription (or after the monitor closes). Minor/immaterial
/// deltas and `Lagged` are absorbed here — the probe is strictly for "the
/// network moved" moments. Cancel-safe (broadcast `recv` is cancel-safe).
/// FR-121 — the next change of the device's loopback relay
/// ([`crate::rc_local_turn::subscribe`]). Never, for a connection that does not
/// report it (a secondary org's: the relay sits on the primary overlay), nor
/// once the probe task has ended.
async fn next_local_relay(
    rx: &mut Option<
        tokio::sync::watch::Receiver<
            Option<roomler_ai_remote_control::signaling::LocalRelayDescriptor>,
        >,
    >,
) -> Option<roomler_ai_remote_control::signaling::LocalRelayDescriptor> {
    if let Some(r) = rx.as_mut() {
        if r.changed().await.is_ok() {
            return r.borrow_and_update().clone();
        }
        *rx = None;
    }
    std::future::pending().await
}

/// FR-121 — queue the relay report for the server. A full queue drops it:
/// the next re-mint (at most half an hour) or the next connection sends it
/// again. ⚠️ Logs the error's Display only: the frame carries a live credential.
fn send_local_relay(
    outbound: &mpsc::Sender<ClientMsg>,
    relay: Option<roomler_ai_remote_control::signaling::LocalRelayDescriptor>,
) {
    if let Err(e) = outbound.try_send(ClientMsg::AgentLocalRelay { relay }) {
        debug!(%e, "loopback-TURN: the relay report could not be queued");
    }
}

async fn next_major_netchange(rx: &mut Option<NetDeltaRx>) -> String {
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    {
        use tokio::sync::broadcast::error::RecvError;
        use tunnel_core::overlay::netstate::Severity;
        while let Some(r) = rx.as_mut() {
            match r.recv().await {
                Ok(d) if d.material && d.severity == Severity::Major => return d.summary,
                Ok(_) | Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => {
                    *rx = None;
                    break;
                }
            }
        }
    }
    #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
    if let Some(changes) = rx.as_mut() {
        return changes.next().await;
    }
    std::future::pending().await
}

/// FR-22 P5b — a MAJOR network change, for a build that has no network
/// monitor to tell it one. The integration suite drives the real control loop
/// through it (`crates/tests/src/agent_handover_tests.rs`). A build with the
/// overlay has the monitor and never listens here, so on a shipped daemon
/// [`simulate::major_netchange`] reaches no loop, and its answer says so. The
/// daemon never calls it.
#[doc(hidden)]
pub mod simulate {
    use std::sync::OnceLock;

    use tokio::sync::broadcast;

    /// An org's id, and the change's summary.
    type Told = (String, String);

    fn told() -> &'static broadcast::Sender<Told> {
        static TOLD: OnceLock<broadcast::Sender<Told>> = OnceLock::new();
        TOLD.get_or_init(|| broadcast::channel(16).0)
    }

    /// The network moved under the control connections of the org `tenant`,
    /// in this process. Returns how many connections were listening, of any
    /// org: none in a build that has the network monitor.
    pub fn major_netchange(tenant: &str, summary: &str) -> usize {
        told()
            .send((tenant.to_string(), summary.to_string()))
            .unwrap_or(0)
    }

    /// One control connection's ear for the changes told to its org.
    #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
    pub(super) struct Changes {
        tenant: String,
        told: broadcast::Receiver<Told>,
    }

    #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
    pub(super) fn changes_for(tenant: &str) -> Changes {
        Changes {
            tenant: tenant.to_string(),
            told: told().subscribe(),
        }
    }

    #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
    impl Changes {
        /// The next change told to this org. Cancel-safe, as a broadcast's
        /// `recv` is.
        pub(super) async fn next(&mut self) -> String {
            use broadcast::error::RecvError;
            loop {
                match self.told.recv().await {
                    Ok((tenant, summary)) if tenant == self.tenant => return summary,
                    Ok(_) | Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return std::future::pending().await,
                }
            }
        }
    }
}

/// A5 — minimum wall-vs-monotonic skew that reads as suspend/resume at a
/// keepalive tick (mirrors the overlay runtime's `RESUME_SKEW_THRESHOLD`).
/// Below this it's scheduler jitter; above it the host slept and the WS is
/// cycled proactively instead of trusting a possibly-dead socket for up to
/// another RX-deadline window. FR-138 P2a-2 (M2) — also the pause at the RX
/// deadline that ends the connection as a resume from suspend
/// (`ConnExit::after_rx_deadline`): FR-138's line, past which a session is
/// not kept.
pub(crate) const RESUME_SKEW_MIN: Duration = Duration::from_secs(120);

/// A5 — a control-WS outage this long (or longer) runs the update check at
/// once on reconnect, through the periodic check's live-work gate (#4245):
/// the fleet-heal path for an agent that missed a server-pushed
/// `rc:agent.update` while its socket was wedged/split (the push rides this
/// very WS). One hour matches "a broken agent should pick up the fixed build
/// within minutes of recovering, not at the next periodic check".
const UPDATE_RECHECK_AFTER_DOWN: Duration = Duration::from_secs(3600);

/// #2221 — a connection that sent its hello and then ran this long proves the
/// path, so the outage that ends it retries from 1 s instead of from wherever
/// the LAST outage left the ladder. The bar is the session's life, not the
/// handshake: a server that accepts and drops at once must still climb the
/// ladder, or a fleet would reconnect to it every second.
pub(crate) const LADDER_PROVEN_AFTER: Duration = Duration::from_secs(30);

/// #2221 — the reconnect ladder after a transient drop. `started_outage`: the
/// attempt that just ended had sent its hello (see [`OrgCtx::note_ws_down`]);
/// `lasted`: how long that attempt ran.
fn ladder_after_drop(backoff: Duration, started_outage: bool, lasted: Duration) -> Duration {
    if started_outage && lasted >= LADDER_PROVEN_AFTER {
        Duration::from_secs(1)
    } else {
        backoff
    }
}

/// FR-22 P6 — the soonest a path wake brings the next dial, counted from the
/// start of the attempt that failed: beside sockets that keep opening and
/// closing, this loop dials through the wake at most once every 10 s. The
/// limit is the loop's own. The relay redials 1 s only after a session that lived 10 s.
const PATH_WAKE_SPACING: Duration = Duration::from_secs(10);

/// FR-22 P6 — the wait before the next dial once a socket of this daemon has
/// reached the server: the larger of `draw`, a spread from FR-28's range so a
/// fleet whose path comes back at once does not dial in the same millisecond,
/// and what is left of [`PATH_WAKE_SPACING`] since the failed attempt began
/// (`since_attempt`). `None` unless it ends before `remaining`, the time left
/// of the ladder's own wait: a wake only ever brings a dial forward.
fn path_wake_after(
    remaining: Duration,
    since_attempt: Duration,
    draw: Duration,
) -> Option<Duration> {
    let after = draw.max(PATH_WAKE_SPACING.saturating_sub(since_attempt));
    (after < remaining).then_some(after)
}

/// FR-22 P6 — the mark on a control dial that ended with no HTTP answer: it
/// failed on the way, or nothing answered within [`WS_CONNECT_TIMEOUT`], a
/// front that held the request included. Only such a wait may be cut short by
/// a path wake: a refusal is the front speaking, FR-28's 502 too. It is set at
/// the dial alone, on its last answer (#3656's redial, where there was one): a
/// read or a send that fails later is `Io` too and must climb the ladder
/// (#2221, FR-162). It prints what the dial's error printed: no log changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoHttpAnswer {
    /// The dial failed: it reads as the context it stands in for.
    Failed,
    /// The dial ran out its [`WS_CONNECT_TIMEOUT`].
    TimedOut,
}

impl std::fmt::Display for NoHttpAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed => f.write_str("ws connect"),
            Self::TimedOut => write!(
                f,
                "ws connect timed out after {}s",
                WS_CONNECT_TIMEOUT.as_secs()
            ),
        }
    }
}

impl std::error::Error for NoHttpAnswer {}

/// FR-22 P6 — whether a dial's error came with no HTTP answer: an `Io` or a
/// `Tls` error (rustls's handshake failures arrive as `Io`, a refused
/// certificate among them), or the stream's end before any response
/// (`HandshakeIncomplete`). An answer of any status, a 401 or a 502 among
/// them, and every other protocol error mean the front spoke.
fn got_no_http_answer(e: &tokio_tungstenite::tungstenite::Error) -> bool {
    use tokio_tungstenite::tungstenite::{Error, error::ProtocolError};
    matches!(
        e,
        Error::Io(_) | Error::Tls(_) | Error::Protocol(ProtocolError::HandshakeIncomplete)
    )
}

/// The error a failed control dial ends its attempt with: `ws connect` over
/// the dial's own, and [`NoHttpAnswer`] in that place where no HTTP answer
/// came (FR-22 P6).
fn dial_failed(e: tokio_tungstenite::tungstenite::Error) -> anyhow::Error {
    if got_no_http_answer(&e) {
        anyhow::Error::new(e).context(NoHttpAnswer::Failed)
    } else {
        anyhow::Error::new(e).context("ws connect")
    }
}

/// The error a control dial that ran out its [`WS_CONNECT_TIMEOUT`] ends its
/// attempt with: no HTTP answer came (FR-22 P6).
fn dial_timed_out() -> anyhow::Error {
    anyhow::Error::new(NoHttpAnswer::TimedOut)
}

/// FR-22 P6 — the next upgrade of a socket of this daemon to this loop's
/// server ([`crate::ws_connect::upgrades_to`]). Never with the switch off, nor
/// once the counter's sender is gone: the arm then turns itself off instead of
/// spinning. Cancel-safe, as a watch's `changed` is.
async fn next_upgrade(rx: &mut Option<tokio::sync::watch::Receiver<u64>>) {
    if let Some(r) = rx.as_mut() {
        if r.changed().await.is_ok() {
            return;
        }
        *rx = None;
    }
    std::future::pending().await
}

/// Multi-org P1 — per-enrollment context for one supervised signaling loop.
/// `run_cmd` builds one per enabled enrollment (the config's scalar primary
/// + each `[[orgs]]` entry) and spawns one [`run`] per context.
#[derive(Clone)]
pub struct OrgCtx {
    /// `primary` or the `[[orgs]]` label. Log/CLI-facing.
    pub label: String,
    /// Only the primary enrollment drives PROCESS-WIDE effects: the
    /// self-updater (`rc:agent.update` + the long-outage recheck),
    /// attention sentinels (the notify subsystem has no per-org files),
    /// exit-route purges, and the `process::exit` escalations — a secondary
    /// org's terminal conditions stop ITS loop, never the daemon.
    pub is_primary: bool,
    /// FR-43 P3a — this process is a GUI worker with no enrollment, on the
    /// stand-in control plane ([`crate::unenrolled`]). A session reaches it
    /// through the root's delegation channel and nothing else, so every text
    /// frame off its own socket is dropped, whoever answers on that port.
    pub unenrolled: bool,
    /// Watchdog pump name, registered by `run_cmd` before spawn:
    /// `signaling` for the primary (kept verbatim for log/tooling
    /// continuity) and `signaling:<label>` for secondaries — per-org pumps
    /// so one org's healthy ticks can't mask another org's stalled loop.
    /// `&'static` because the watchdog registry is keyed on static strs;
    /// secondary names are INTERNED once per [`OrgCtx::secondary`] call
    /// (bounded by the org count for the process lifetime — `run_cmd`
    /// builds each org's ctx exactly once and clones it thereafter).
    pub pump: &'static str,
    /// A5 — epoch-ms of the moment THIS org's control WS first went down in
    /// the current outage; 0 = up (or never connected). Was a process-global
    /// static pre-multi-org: one org's reconnect would have erased another
    /// org's outage stamp (and fired the update recheck off the wrong org).
    down_since_ms: Arc<std::sync::atomic::AtomicI64>,
    /// #4367 — Unix ms when this org's control socket was last lost; 0 = never
    /// in this process. [`ConnectedGuard`] stamps it on every exit path, just
    /// before the connected flag drops, and the LocalAPI's `peers` answer reads
    /// it (through the org's `OrgRuntime` row) as the time on the mark of a
    /// peer it lists while the socket is down. Unlike `down_since_ms` (the A5
    /// update recheck's clock, stamped only on a failed connect), it is
    /// stamped on the loss itself.
    pub control_lost_at_ms: Arc<std::sync::atomic::AtomicU64>,
    /// `rc:agent.update` pushes ignored on this org's WS because it is not
    /// the primary. Surfaced in the LocalAPI `OrgStatus`.
    pub updates_ignored: Arc<std::sync::atomic::AtomicU32>,
    /// FR-103 — this enrollment's LIVE agent token. The socket, the DERP
    /// dialer, the device-list requests and the uploaders read it at the
    /// moment of use, so a renewal, or a token re-enrolled on disk, reaches
    /// all of them on their next use without a restart.
    pub token: crate::token_slot::TokenSlot,
    /// FR-103 — the renewal knobs. [`crate::token_renewal::Settings::default`]
    /// unless `run_cmd` read the environment's ([`Self::with_renewal`]).
    pub renewal: crate::token_renewal::Settings,
    /// FR-103 — rung once the server has ACCEPTED the token on a connect:
    /// the renewal task looks after every connect.
    renewal_connected: Arc<tokio::sync::Notify>,
    /// FR-28 — the flat redial on a load balancer's 502, for this org's loop.
    /// As the config says unless a test passes its own ([`Self::with_flat_redial`]).
    pub flat_redial: crate::ws_connect::FlatRedial,
    /// FR-22 P6 — the path wake, for this org's loop: after a dial that got no
    /// HTTP answer, an upgrade of another socket of this daemon to the same
    /// server brings the ladder's next dial forward. As the config says
    /// (`ws_path_wake`, on unless turned off) unless a test passes its own
    /// ([`Self::with_path_wake`]).
    path_wake: bool,
    /// FR-22 Part 5 — this loop's handle on the hand-over of its control
    /// socket ([`crate::handover`]): what this connection's server said, and
    /// the race a MAJOR network change starts. One per loop, and every clone
    /// of the context is the same loop's.
    handover: crate::handover::Handover,
    /// #4611 — where this loop's remote-desktop session peers, and since
    /// #4631 its tunnel answerers, gather their host candidates: on every
    /// interface, production's value, which [`Self::primary`] and
    /// [`Self::secondary`] write out. On loopback only when a test asks
    /// through [`Self::with_rc_gather`] (#4500, docs/testing.md, "How tests
    /// bind"). Nothing reads it from the environment, the config or the wire.
    rc_gather: Gather,
    /// FR-158 P3a — this loop's tunnel-session switch, when a test sets it
    /// through [`Self::with_tunnel_keep`]. `None`, production's value, reads
    /// `tunnel_sessions_survive_reattach` from the environment once per
    /// connection: an in-process test cannot set the environment for one loop.
    tunnel_keep: Option<bool>,
    /// FR-155 P3-2 — this loop's re-key ([`crate::credential_rotation`]):
    /// inert unless `run_cmd` gave it one ([`Self::with_rekey`]), which root's
    /// daemon on a Mac does for each `[[orgs]]` loop.
    pub rekey: crate::credential_rotation::Rekey,
    /// FR-155 P3-3 — this loop's key orders: one kept while the entry's
    /// overlay is off and the host holds live work, and the last one carried
    /// out ([`crate::key_order`]). Inert unless `run_cmd` passes an `[[orgs]]`
    /// loop of root's daemon on a Mac its own ([`Self::with_key_orders`]).
    /// Every clone of the context is the same loop's.
    pub key_orders: crate::key_order::KeyOrders,
    /// FR-155 P3b — a key order kept while another run holds the one-row
    /// lock, on every loop: the connection's retry carries it out once the
    /// lock is free. Every clone of the context is the same loop's.
    pub write_kept: crate::one_row::write::Kept,
}

impl OrgCtx {
    pub fn primary(token: crate::token_slot::TokenSlot) -> Self {
        Self {
            label: crate::config::PRIMARY_ORG_LABEL.to_string(),
            is_primary: true,
            unenrolled: false,
            pump: "signaling",
            handover: crate::handover::Handover::new(),
            down_since_ms: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            control_lost_at_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            updates_ignored: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            token,
            renewal: Default::default(),
            renewal_connected: Arc::new(tokio::sync::Notify::new()),
            flat_redial: crate::ws_connect::FlatRedial::from_config(),
            path_wake: crate::ws_connect::path_wake_from_config(),
            rc_gather: Gather::AllInterfaces,
            tunnel_keep: None,
            rekey: Default::default(),
            key_orders: crate::key_order::KeyOrders::inert(),
            write_kept: Default::default(),
        }
    }

    pub fn secondary(label: &str, token: crate::token_slot::TokenSlot) -> Self {
        Self {
            label: label.to_string(),
            is_primary: false,
            unenrolled: false,
            // Interned (see the `pump` field doc): the watchdog registry
            // wants `&'static str`; one bounded leak per org per process.
            pump: Box::leak(format!("signaling:{label}").into_boxed_str()),
            handover: crate::handover::Handover::new(),
            down_since_ms: Arc::new(std::sync::atomic::AtomicI64::new(0)),
            control_lost_at_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            updates_ignored: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            token,
            renewal: Default::default(),
            renewal_connected: Arc::new(tokio::sync::Notify::new()),
            flat_redial: crate::ws_connect::FlatRedial::from_config(),
            path_wake: crate::ws_connect::path_wake_from_config(),
            rc_gather: Gather::AllInterfaces,
            tunnel_keep: None,
            rekey: Default::default(),
            key_orders: crate::key_order::KeyOrders::inert(),
            write_kept: Default::default(),
        }
    }

    /// FR-43 P3a — this loop runs on the stand-in control plane
    /// ([`Self::unenrolled`], the field).
    pub fn unenrolled(mut self) -> Self {
        self.unenrolled = true;
        // FR-22 Part 5 — the stand-in control plane is no fleet server: this
        // loop says no hand-over verb and dials no replacement.
        self.handover = crate::handover::Handover::never();
        self
    }

    /// FR-103 — replace the renewal knobs (`run_cmd` passes the
    /// environment's; a test passes its own).
    pub fn with_renewal(mut self, renewal: crate::token_renewal::Settings) -> Self {
        self.renewal = renewal;
        self
    }

    /// FR-28 — replace the flat redial the config picked (a test passes its own).
    pub fn with_flat_redial(mut self, flat_redial: crate::ws_connect::FlatRedial) -> Self {
        self.flat_redial = flat_redial;
        self
    }

    /// FR-22 P6 — replace the path wake the config picked (a test passes its own).
    pub fn with_path_wake(mut self, on: bool) -> Self {
        self.path_wake = on;
        self
    }

    /// #4611 — where the loop's session peers and tunnel answerers gather
    /// (`rc_gather`). A test passes [`Gather::LoopbackOnly`] (#4500, #4631);
    /// production never calls it: a daemon's peers gather on every interface.
    pub fn with_rc_gather(mut self, gather: Gather) -> Self {
        self.rc_gather = gather;
        self
    }

    /// FR-158 P3a — this loop's tunnel-session switch (`tunnel_keep`, the
    /// field), for a test's in-process daemon. Production never calls it, so
    /// a daemon reads `tunnel_sessions_survive_reattach` per connection.
    pub fn with_tunnel_keep(mut self, on: bool) -> Self {
        self.tunnel_keep = Some(on);
        self
    }

    /// FR-155 P3-2 — the re-key this loop carries (`run_cmd` passes root's
    /// daemon's on a Mac; every other loop keeps the inert default).
    pub fn with_rekey(mut self, rekey: crate::credential_rotation::Rekey) -> Self {
        self.rekey = rekey;
        self
    }

    /// FR-155 P3-3 — this loop's own key-order handle (`run_cmd` passes one
    /// to each `[[orgs]]` loop; a test passes its own).
    pub fn with_key_orders(mut self, key_orders: crate::key_order::KeyOrders) -> Self {
        self.key_orders = key_orders;
        self
    }

    /// No outage is stamped: the last attempt sent its hello, or no attempt has
    /// failed yet. What [`Self::note_ws_down`]'s stamp would answer.
    fn ws_is_up(&self) -> bool {
        self.down_since_ms
            .load(std::sync::atomic::Ordering::Relaxed)
            == 0
    }

    /// Stamp the start of an outage. `true` when this failure STARTED one: the
    /// attempt before it had sent its hello (which clears the stamp), or no
    /// attempt had failed yet (#2221).
    fn note_ws_down(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        // Only the FIRST failure of an outage stamps (CAS from 0).
        self.down_since_ms
            .compare_exchange(
                0,
                now,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
    }

    fn note_ws_up_and_maybe_recheck_update(&self) {
        let since = self
            .down_since_ms
            .swap(0, std::sync::atomic::Ordering::Relaxed);
        if since == 0 {
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let down_ms = now.saturating_sub(since);
        if down_ms < UPDATE_RECHECK_AFTER_DOWN.as_millis() as i64 {
            return;
        }
        if self.is_primary {
            let fired = crate::updater::request_update_recheck();
            info!(
                down_mins = down_ms / 60_000,
                update_check_fired = fired,
                "control WS recovered after a long outage — requesting the update recheck"
            );
        } else {
            // The machine-wide updater is the primary's to drive; a
            // secondary's outage recovering says nothing about the
            // primary's ability to receive pushes.
            info!(
                org = %self.label,
                down_mins = down_ms / 60_000,
                "org control WS recovered after a long outage (update recheck is primary-only)"
            );
        }
    }
}

/// rc.58: RAII guard that flips the watchdog's `signaling` pump on
/// for the lifetime of a single live WebSocket connection. On drop
/// (every return path from `connect_once`, including `?` early-exit)
/// the pump goes back to gated-off so the next reconnect-backoff loop
/// doesn't count its silence against the 90 s stall threshold.
///
/// Before rc.58 the pump was registered with `active=true` from
/// process start, so the watchdog's 90 s timer ran during initial
/// exponential backoff against an unreachable server — every cold
/// start with a flaky network got force-exited at 90 s and the
/// supervisor crash-looped forever. See `app.rs` register call for
/// the symmetric flip there.
struct SignalingPumpGuard {
    pump: &'static str,
}

impl SignalingPumpGuard {
    /// Activate the watchdog pump for THIS org's loop and reset its
    /// `last_tick` (the `gate(false → true)` transition resets the
    /// timer; see `watchdog.rs::Watchdog::gate`). Use right after
    /// `connect_async` returns Ok.
    fn activate(pump: &'static str) -> Self {
        watchdog::gate(pump, true);
        Self { pump }
    }
}

impl Drop for SignalingPumpGuard {
    fn drop(&mut self) {
        watchdog::gate(self.pump, false);
    }
}

/// Unification P1 — RAII flag that marks the daemon "connected to the
/// coordination server" for the LocalAPI (`roomler status`) while a WS
/// connection is live, and clears it on EVERY exit path from `connect_once`
/// (Ok, `?`-propagated Err, explicit return) — same discipline as
/// [`SignalingPumpGuard`]. The `DaemonState` reads this flag. The overlay
/// runtime outlives the socket (its carriers keep running through the outage),
/// so while the flag is false `peers()` still lists what this org's mesh
/// holds, each peer marked as last known (#4367), with the time the guard
/// stamped into `lost_at_ms` as it dropped.
struct ConnectedGuard {
    flag: Arc<AtomicBool>,
    lost_at_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl ConnectedGuard {
    fn mark(
        flag: Arc<AtomicBool>,
        lost_at_ms: Arc<std::sync::atomic::AtomicU64>,
        clear_attention: bool,
    ) -> Self {
        flag.store(true, Ordering::Relaxed);
        // S1b — a healthy authenticated connect resolves (almost) every
        // attention reason by definition: auth works, no goodbye, no live
        // duel. Clear stale sentinels in BOTH locations so the desktop's
        // "Attention required" banner can't outlive the condition (the old
        // code cleared only after a same-process auth-failure streak, so
        // e.g. test-artifact sentinels stuck forever).
        //
        // FR-53: `rollback_failed` used to be spared unconditionally, which
        // left a recovered device claiming a crash loop in a build it no
        // longer runs — measured on a host asserting "0.4.34 has crashed 3
        // times, reinstall manually" while running 0.4.41. It is now spared
        // only while the accused build is the one connecting, which is the
        // case the exemption was actually written for. The version passed
        // here is this binary's own, so it is a fact and not a claim.
        //
        // Multi-org P1: PRIMARY-only. The notify subsystem has no per-org
        // sentinel files, so a healthy SECONDARY connect must not clear a
        // sentinel the (possibly still-broken) primary raised.
        if clear_attention {
            crate::notify::clear_attention_on_healthy_connect_from(env!("CARGO_PKG_VERSION"));
        }
        Self { flag, lost_at_ms }
    }
}

impl Drop for ConnectedGuard {
    fn drop(&mut self) {
        // #4367 — the time first, then the flag (Release): a reader that sees
        // the flag down (Acquire) reads this loss's time, never an older one.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        self.lost_at_ms.store(now_ms, Ordering::Relaxed);
        self.flag.store(false, Ordering::Release);
    }
}

/// Aborts a task when dropped: ties a helper task (FR-103's renewal) to the
/// loop that owns it, on every return path.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// #3280 — what a later caps try gives way to: a session on this device, a recording
/// that outlives one, and a local recording, whose child opens the same encoders.
pub(crate) fn live_on_this_host(
    rc_sessions: crate::rc_sessions::RcSessionRegistry,
) -> impl Fn() -> bool + Send + 'static {
    move || {
        #[cfg(feature = "recording")]
        if crate::recording::manager::is_recording() {
            return true;
        }
        !rc_sessions.is_empty()
    }
}

/// What `rc:session.request` picked for a session, read at its offer.
#[derive(Clone)]
struct PendingCodec {
    chosen: String,
    /// What the browser takes, to pick again from. `None` when the daemon picked and
    /// handed it to this GUI worker: that came from the daemon's answer, not this
    /// process's.
    browser_caps: Option<Vec<String>>,
}

/// #4690 — everything a session's request resolved that its peer is built
/// from, after the device's session policy. Kept by session id in the org
/// loop's [`Setups`] for the session's life, whichever control connection
/// carries its offer (`crate::session_setup`).
#[derive(Clone)]
struct SessionSetup {
    codec: PendingCodec,
    /// Y.3 — the negotiated video transport; `None` is the WebRTC video track.
    transport: Option<String>,
    /// rc.62 — the per-session VP9 chroma override; `None` is the
    /// `ROOMLERD_VP9_CHROMA` default.
    chroma: Option<String>,
    /// FR-17 — whether this controller parses the framed DataChannel format.
    chunk_framing: bool,
    /// The opt-in system audio, as negotiated and masked.
    audio: bool,
    /// The grant, after the session policy's mask (FR-101 P2b).
    permissions: roomler_ai_remote_control::permissions::Permissions,
    meta: SessionMeta,
}

/// #4690 — the org loop's session setups, owned by [`run`] and lent to each
/// connection.
type Setups = crate::session_setup::SessionSetups<SessionSetup>;

/// #4690 — how long a setup waits for its offer, from its request's consent
/// window. `None` is the params a daemon handed this GUI worker, which carry
/// no window, so the longest window a request is taken at its word for
/// ([`crate::session_setup::CONSENT_WINDOW_CAP`]).
fn setup_wait(consent_timeout_secs: Option<u32>) -> Duration {
    let window = consent_timeout_secs.map_or(crate::session_setup::CONSENT_WINDOW_CAP, |secs| {
        Duration::from_secs(u64::from(secs))
    });
    crate::session_setup::offer_wait_after(window)
}

/// #4690 — whether a peer still holds `session` for this loop: the org's
/// table, attached or kept; a delegated session the table keeps a record of,
/// whose GUI worker holds the peer; or a GUI worker's delegated side.
fn session_held(
    table: &SessionTable,
    side: &Option<DelegatedSide>,
    session: &bson::oid::ObjectId,
) -> bool {
    table.holds(session)
        || table.holds_record(session)
        || side.as_ref().is_some_and(|s| s.table.holds(session))
}

/// #3468, from review — will the peer a re-offer builds carry the session's
/// recording? Only with RECORD in its grant AND a record context, both in the
/// setup its request left (#4690): a re-offer is built from that same setup.
#[cfg_attr(not(feature = "recording"), allow(dead_code))]
fn reoffer_carries_record(setup: &SessionSetup) -> bool {
    setup
        .permissions
        .contains(roomler_ai_remote_control::permissions::Permissions::RECORD)
        && setup.meta.3.is_some()
}

/// #3280 — the codec and transport a session's offer builds its peer with. The
/// request's picks, unless the answer in force has since stopped offering them
/// ([`crate::encode::caps::picks_at_the_offer`]). No transport is the legacy
/// WebRTC track, the silent default for older controllers and for sessions that
/// arrived without `preferred_transport`.
fn picks_for_the_offer(
    setup: &SessionSetup,
    session_id: bson::oid::ObjectId,
    in_force: impl FnOnce() -> roomler_ai_remote_control::models::AgentCaps,
) -> (String, Option<String>) {
    let transport = setup.transport.clone();
    let pending = &setup.codec;
    let Some(browser_caps) = &pending.browser_caps else {
        return (pending.chosen.clone(), transport);
    };
    let picks = crate::encode::caps::picks_at_the_offer(
        pending.chosen.clone(),
        transport.clone(),
        browser_caps,
        &in_force(),
    );
    if picks.0 != pending.chosen || picks.1 != transport {
        warn!(
            %session_id,
            codec_was = %pending.chosen,
            codec = %picks.0,
            transport_was = ?transport,
            transport = ?picks.1,
            "rc:sdp.offer — what this session picked at its request is no longer offered"
        );
    }
    picks
}

/// Drive the signaling loop forever. Returns only on fatal error (e.g.
/// auth rejection) or shutdown signal.
/// B1 — the CURRENT connection's RTT-sample sink. Each overlay start
/// installs a hook wrapping a WEAK handle to its runtime's event
/// channel (weak by design — the runtime tears down when its
/// connection's `evt_tx` drops, and a strong clone held by the
/// process-lifetime prober would defeat that; a dead weak sender just
/// drops the sample). Type-erased so this compiles without the overlay
/// features (`tunnel_core::overlay` is feature-gated): the slot simply
/// stays `None` and the prober's hook is inert.
pub type RttSampleSlot = Arc<std::sync::RwLock<Option<crate::localapi_state::RttSampleHook>>>;

#[allow(clippy::too_many_arguments)]
pub async fn run(
    // Multi-org P1 — which enrollment this loop serves ([`OrgCtx::primary`]
    // for the config's scalar identity; `run_cmd` synthesizes a per-org
    // `AgentConfig` via `AgentConfig::for_org` for secondaries).
    ctx: OrgCtx,
    // FR-43 P2b — this process's part in delegation. Owned so the reconnect
    // loop can lend it per attempt. FR-43 P3b — the gates read whether this
    // loop holds the host, and `run_cmd` decides who does: the primary's loop,
    // and a secondary's only on a one-row Mac's daemon
    // (`Delegation::for_secondary`).
    mut delegation: crate::delegate::Delegation,
    // `mut` for two reasons: FR-40 key rotation swaps the overlay secret in
    // this snapshot between two connections (see `ConnectError::KeyRotated`),
    // and #3353's run state is put on it once, at the top
    // (`RemoteConfigServices::carry_run_state`). Nothing else writes it after
    // start.
    mut cfg: AgentConfig,
    encoder_preference: crate::encode::EncoderPreference,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    // Unification P1 — LocalAPI live handles (stable across reconnects, owned by
    // `run_cmd`): a flag flipped while connected, and the channel the overlay
    // runtime publishes its mesh view on.
    connected: Arc<AtomicBool>,
    overlay_view_tx: tokio::sync::watch::Sender<OverlayView>,
    // B1 — where each connection publishes its (downgraded) overlay event
    // sender for the RTT prober bridge.
    rtt_sample_slot: RttSampleSlot,
    // P2b — the operator-consent broker, created in `run_cmd` and SHARED with the
    // LocalAPI's DaemonState so its live `pending` set gates LocalAPI decisions.
    consent_broker: crate::consent::ConsentBroker,
    // P3b-2 PR-C — the tunnel-client hub, created in `run_cmd` and SHARED with the
    // LocalAPI's DaemonState (create/kill/flows verbs). The signaling loop
    // publishes the live agent-WS egress into it + demuxes client-bound replies.
    tunnel_hub: crate::tunnel::client_mgr::TunnelClientHub,
    // Remote config (docs/remote-config.md) — the config path, the daemon-wide
    // write lock and the LIVE `exec_enabled` as one value. Machine-wide, so the
    // SAME instance is shared by every org loop; only the primary ever applies.
    remote_cfg: crate::remote_config::RemoteConfigServices,
    // FR-27 — the daemon-wide live-session registry, so a thin client can see
    // "Being viewed by …" and end a session. Each loop registers its OWN kill
    // channel per session, which is what makes a Disconnect on a multi-org
    // daemon reach the loop that actually owns that session.
    rc_sessions: crate::rc_sessions::RcSessionRegistry,
) -> Result<()> {
    // #3353 — this loop serves SSH only where the rest of the process does. A
    // config reloaded from the file (a runtime org join) holds the owner's
    // `ssh_enabled` and not that this run's start could not mint the host key.
    remote_cfg.carry_run_state(&mut cfg);
    // #2551 — the encoder capability probe runs at the process's first
    // `caps::detect()` (memoized after). That used to be the hello's, inside
    // `connect_once` with the pump already counting. On a probe-cache miss
    // (no cache yet, a week's age, a driver change) the probe children may
    // take up to 60 s each, and a watchdog kill at 90 s left the cache
    // unwritten, so the restarted worker probed again: a crash loop with the
    // device offline. Warm it here instead, with the pump gated off.
    //
    // #3439 — and wait for it `FIRST_ANSWER_WAIT` at most. Awaited whole, a
    // starved host stayed offline for as long as its probe ran, which under load
    // is as long as the load lasts, on every start that misses the cache (the
    // first of every build). A healthy host answers well inside the wait, so its
    // hello carries the whole answer as before. Past it, the loop connects with
    // the interim answer, and the real one is announced the moment it lands.
    // Everything the loop reads of the caps from here never waits for the probe
    // (`caps::answer_now`), and a session asked for before the first answer waits
    // for it in its connection (`crate::held_requests`).
    let caps_waited = std::time::Instant::now();
    if crate::encode::caps::start_probing(live_on_this_host(rc_sessions.clone())) {
        if !crate::encode::caps::first_answer_within(crate::encode::caps::FIRST_ANSWER_WAIT).await {
            info!(
                waited_ms = caps_waited.elapsed().as_millis() as u64,
                "caps probe: no answer yet; connecting with the encoders that need no driver, \
                 and the hardware follows when the probe answers"
            );
            let _ = tokio::task::spawn_blocking(crate::encode::caps::interim).await;
        }
    } else {
        let _ = tokio::task::spawn_blocking(crate::encode::caps::detect).await;
        // #3280 — a first answer that ran short of time gets more tries, off to one
        // side. It arms nothing on a healthy host, or in a second organization's loop.
        crate::encode::caps::arm_retry(live_on_this_host(rc_sessions.clone()));
    }
    // Overlay "Disconnect" control → this channel → the connect_once
    // loop, which tears the session down (peer close + ClientMsg::Terminate).
    // Created once; the receiver is polled inside connect_once across
    // reconnects. A `kill_tx` clone is retained below for the whole loop
    // so the channel never fully closes — a closed receiver would busy-
    // spin the select! — even when the overlay is disabled.
    let (kill_tx, mut kill_rx) = mpsc::channel::<crate::rc_sessions::KillOrder>(4);
    // #1754 — where a tunnel peer reports that its client is gone, so the
    // loop reaps it without waiting for a `rc:tunnel.terminate` that an
    // older client, a crashed one or a dead network never sends. Same
    // shape as `kill_tx`: created once per ORG loop (a process-global
    // sender would land a secondary org's reap in the primary's maps),
    // the receiver borrowed into every connection so a report that lands
    // during a reconnect gap is drained by the next connection, and this
    // sender retained for the loop's life so the receiver never closes.
    // Each connection's peers get a clone via `handle_server_msg`.
    let (tunnel_reap_tx, mut tunnel_reap_rx) =
        mpsc::channel::<crate::tunnel::reap::TunnelReap>(crate::tunnel::reap::TUNNEL_REAP_CAP);
    // #1761 — where a TURN-relayed QUIC setup, run on its own task, hands
    // the peer it built back to the loop. Same shape as the reap channel:
    // per ORG loop (a secondary org's peer must never land in the primary's
    // maps), the receiver borrowed into every connection so a setup that
    // finishes during a reconnect gap is drained — and closed, its
    // connection being gone — by the next one, and this sender retained
    // for the loop's life so the receiver never closes.
    let (quic_setup_tx, mut quic_setup_rx) =
        mpsc::channel::<crate::tunnel::quic_setup::QuicSetupOutcome>(
            crate::tunnel::quic_setup::QUIC_SETUP_OUTCOME_CAP,
        );
    // FR-101 P4b-2 — where a live session's idle watcher hands the session
    // back when its limit is reached. Same shape as the reap channel: per ORG
    // loop (a secondary org's session must be ended by the loop that holds
    // it), the receiver borrowed into every connection, and this sender held
    // for the loop's life so the receiver never closes and never busy-spins
    // the `select!`. A hand-back during a reconnect gap is drained by the next
    // connection, whose maps no longer hold the session: nothing to end.
    let (idle_tx, mut idle_rx) = mpsc::channel::<bson::oid::ObjectId>(16);
    // FR-102 P9d — where a live session's carrier observation reports that it
    // has LANDED, so this loop sends ONE `rc:session.stats` for it promptly
    // instead of waiting for the free-running 30 s tick (a session shorter than
    // one tick's gap after the observation would otherwise record no carrier at
    // all — the P9d field evidence). Same shape as `idle_tx`: created once per
    // ORG loop, the receiver borrowed into every connection so a signal that
    // lands during a reconnect gap is drained by the next connection (whose
    // `peers` map no longer holds the session — nothing to send), and this
    // sender held for the loop's life so the receiver never closes and never
    // busy-spins the `select!`. Each live peer gets a clone via
    // `handle_server_msg` → `AgentPeer::new`.
    let (carrier_ready_tx, mut carrier_ready_rx) = mpsc::channel::<bson::oid::ObjectId>(32);
    // rc.307 (B) — multi-region DERP admission-ticket cache, hoisted from
    // connect_once scope: the PERSISTENT overlay runtime's regional-DERP
    // factory captures this slot ONCE, so a per-connection slot went stale
    // after the first reconnect (nothing refilled the captured copy →
    // tickets expired → regional relays permanently degraded to central).
    // Process-scope + threaded into every connection, like rtt_sample_slot.
    let derp_ticket_slot: crate::relay_probe::DerpTicketSlot = Default::default();
    // One overlay handle, reused across reconnects. Failing to bring up
    // the indicator is non-fatal — the session still works, the user
    // just doesn't get the visual "you're being watched" cue.
    // FR-27 — where a NATIVE consent panel's Approve/Deny comes back. The
    // backend never resolves consent itself: the answer lands here, the loop
    // below feeds it to the broker, and the broker applies the gate it already
    // has. One decision point for the native panel, the companion and the CLI
    // — three would be three chances to disagree about whether a session was
    // approved. A retained sender keeps the receiver from closing (same reason
    // as `kill_tx`), so the `select!` cannot busy-spin where no panel exists.
    let (consent_tx, mut consent_rx) = mpsc::channel::<(String, bool)>(4);
    let indicator =
        match ViewerIndicator::new(kill_tx.clone(), rc_sessions.clone(), consent_tx.clone()) {
            Ok(v) => {
                // FR-99 — the overlay that draws a privacy curtain is running,
                // so the device may say a curtain is possible here.
                #[cfg(all(target_os = "windows", feature = "viewer-indicator"))]
                crate::privacy::set_overlay_up(true);
                v
            }
            Err(e) => {
                warn!(%e, "viewer-indicator init failed; continuing without overlay");
                // FR-27 — an overlay that could not start must NOT also cost the
                // device its session registry: `disabled()` carries a private one,
                // so rebuild the real handle around it. This is the ordinary case
                // on macOS and Linux, where there is no native overlay at all and
                // the companion's banner is the only one.
                ViewerIndicator::disabled().with_registry(kill_tx.clone(), rc_sessions.clone())
            }
        };
    let _consent_keepalive = consent_tx;
    // Keep the sender alive for the loop's lifetime (see above).
    let _kill_keepalive = kill_tx;
    // #4592 — this org's tunnel peers, owned here and lent to each connection
    // like the table below. A way out of a connection that skips its exit arm
    // (a `?`) then cannot skip their sweep: the loop runs it after every
    // connection (`close_stranded_tunnel_peers`), so both maps are empty
    // between two connections and at every return below.
    let mut tunnel_peers: HashMap<bson::oid::ObjectId, Arc<crate::tunnel::peer::AgentTunnelPeer>> =
        HashMap::new();
    let mut tunnel_quic_peers: TunnelQuicPeers = HashMap::new();
    // #4719 — what this org parked in R3's stash ends with this loop, however
    // the loop ends: no connection of it comes back to reclaim it.
    let _parked = EndParkedQuicPeers(cfg.tenant_id.clone());
    // FR-158 P3a — the quic-v1 sessions this org serves as their exit, kept
    // through a control socket's loss for the server's window and claimed
    // back by the next hello ([`crate::tunnel::kept`]). Lent to each
    // connection like the maps above; what it holds ends with this loop.
    let mut kept_quic_peers = KeptQuicPeers::new(tunnel_reap_tx.clone());
    // FR-138 P2a — this org's remote-control sessions, owned here and lent to
    // each connection, so a live one can outlive the socket it was built on.
    // Every return below closes it first.
    let mut table: SessionTable = SessionTable::new(
        usize::from(crate::encode::caps::rc_max_sessions()),
        crate::session_table::real_end_hook(indicator.clone()),
    );
    // FR-138 P2b — a loop that holds the delegation host lends it to its
    // table: the records of the delegated sessions it will claim are bound
    // there, and the worker's orders go through it.
    if let Some(host) = delegation.host() {
        table.set_host(host.clone());
    }
    // FR-138 P2b (B1) — a GUI worker's delegated sessions that the daemon will
    // claim, on a table of their own beside the worker's own, driven by the
    // daemon's orders and spanning this loop's connections. Every return
    // below closes it too (`close_side`).
    let mut side: Option<DelegatedSide> = delegation.worker_side().map(|(orders, channel)| {
        DelegatedSide::new(
            SessionTable::for_worker(
                usize::from(crate::encode::caps::rc_max_sessions()),
                crate::session_table::real_end_hook(indicator.clone()),
                &channel,
            ),
            orders,
            channel,
        )
    });
    // #4690 — this org's session setups, owned here and lent to each
    // connection like the table: a session's request and its offer can come
    // on two connections. After every connection the loop drops what no offer
    // can use (`sweep`). They are all cleared only where the device's
    // standing ends (a goodbye that removes it) or where the store's clock
    // cannot be trusted (a sleep, a resume from suspend).
    let mut setups = Setups::default();
    // Operator-consent broker: created in `run_cmd` and passed in (P2b), so the
    // LocalAPI shares the SAME instance and its live `pending` set. Lives across
    // reconnects, so a sentinel dropped while the WS was down is still honoured.
    let mut backoff = Duration::from_secs(1);
    // FR-28 — off unless the device's config turned it on; off, this loop's
    // ladder is exactly the one above (`ws_connect::FlatRedial`).
    let mut flat_redial = ctx.flat_redial.clone();
    // FR-22 P6 — the path wake's news: every upgrade a socket of this daemon
    // completes to this loop's server, the relay's `/derp` and each org's
    // `/ws` (`ws_connect::upgrades_to`). `None` with the switch off.
    let mut upgrades = if ctx.path_wake {
        crate::ws_connect::upgrades_to(&cfg.ws_url())
    } else {
        None
    };
    // netstate PR-2b — a MAJOR network change during a reconnect backoff
    // cuts the wait and resets the ladder: the transition that killed this
    // WS has ended (or moved again), and an exponential grown to 60 s while
    // the corp path blackholed fresh TLS must not ALSO delay the recovery
    // attempt. Field 2026-08-16, org{label=jovanov}: the WS spent most of a
    // 5-minute captive window parked in backoff — no WS ⇒ no grants, no
    // netmap, no honored pins ⇒ the org's entire overlay sat dark until the
    // ladder happened to line up with a reconnectable path.
    let mut ladder_net_rx: Option<NetDeltaRx> = {
        #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
        {
            tunnel_core::overlay::netstate::handle().map(|h| h.subscribe())
        }
        #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
        {
            None
        }
    };
    let mut auth_failures: u32 = 0;
    // rc.53: rolling window of recent `ReplacedByNewerConnection`
    // events. Three within 5 min escalates from "back off 60 s and
    // hope the duel settles" to "operator action required +
    // process::exit(AGENT_DELETED_EXIT_CODE)" — at that point the
    // duel is real, neither instance can win, and the operator needs
    // to find + stop the duplicate (or re-enrol THIS host with a
    // fresh enrollment JWT to mint a new agent_id).
    let mut recent_replacements: Vec<std::time::Instant> = Vec::new();
    // Slowness-cycle treadmill (see [`WS_SLOWNESS_TREADMILL_CAP`]): spans
    // reconnects so "the fresh connection ALSO went slow" is countable.
    let mut slowness_cycles: u32 = 0;
    // FR-103 — this enrollment's token renewal, for exactly as long as this
    // loop runs: a secondary org's loop that stops takes its task with it.
    let renewal = crate::token_renewal::Enrollment {
        label: ctx.label.clone(),
        server_url: cfg.server_url.clone(),
        tenant_id: cfg.tenant_id.clone(),
        agent_id: cfg.agent_id.clone(),
        token: ctx.token.clone(),
        save_waits: Default::default(),
    };
    let _renewal_task = AbortOnDrop(tokio::spawn(crate::token_renewal::run(
        renewal.clone(),
        remote_cfg.clone(),
        ctx.renewal,
        ctx.renewal_connected.clone(),
    )));
    // FR-155 P3-3 — the registry this loop's key orders read live work from:
    // the daemon's own, as every `busy::now` reads it. Inert handles keep none.
    ctx.key_orders.bind(rc_sessions.clone());
    // FR-155 P3-2 — what this loop's re-key reads, where it carries one.
    ctx.rekey.bind(crate::credential_rotation::Bound {
        label: ctx.label.clone(),
        slot: ctx.token.clone(),
        tokens: remote_cfg.clone(),
        rc_sessions,
        horizon: ctx.renewal.horizon,
    });
    // FR-103 — the previous attempt was a recovery's prompt retry (see the
    // `AuthRejected` arm): a second refusal in a row waits out the ladder.
    let mut recovered_last = false;
    // FR-22 P5b — the socket a hand-over left for the next connection.
    let mut handed: Option<crate::handover::Replacement> = None;
    loop {
        if *shutdown.borrow() {
            info!("shutdown signalled; exiting signaling loop");
            // FR-22 P5b — a socket a hand-over left says why it goes unused.
            if let Some(replacement) = handed.take() {
                crate::handover::Spare::unused(replacement);
            }
            table.close_all(ConnExit::Shutdown.label()).await;
            close_side(&mut side, ConnExit::Shutdown.label()).await;
            return Ok(());
        }
        // FR-55 P4 — after a goodbye before a sleep, no dial until the wake:
        // one inside the window the OS gave the device to go to sleep would
        // say hello again and erase the notice. Returns at once while awake.
        let hold = crate::sleep_notice::hold_while_asleep();
        tokio::pin!(hold);
        // FR-138 — a hold means the computer is going to sleep, which ends
        // every session: what the last connection kept closes now. (A hold
        // that is over at its first look is not polled again.)
        if futures::poll!(&mut hold).is_pending() {
            // FR-22 P5b — nor a hello on a socket a hand-over left: it would
            // erase the notice as a dial would, on a socket the sleep ends.
            if let Some(replacement) = handed.take() {
                crate::handover::Spare::unused(replacement);
            }
            table.close_all(ConnExit::Sleep.label()).await;
            close_side(&mut side, ConnExit::Sleep.label()).await;
            // #4690 — and every setup goes. A setup's deadline is a monotonic
            // `Instant`, which stops during a suspend on Linux and macOS, so its
            // time limit cannot be trusted across a sleep; and the server's
            // 30 s negotiating window has ended for all but the shortest sleeps.
            setups.clear();
            tokio::select! {
                _ = serving_delegated(&mut hold, &mut side) => {},
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        close_side(&mut side, ConnExit::Shutdown.label()).await;
                        return Ok(());
                    }
                },
            }
        }

        // FR-155 P3-2 — step 1 of the re-key, where this loop carries one: the
        // look before each connect attempt that dials, with what the last
        // connection kept served meanwhile. An attempt that starts on a
        // hand-over's socket (FR-22 P5b) takes no look, so it keeps both of
        // that socket's properties: it starts at once, and on the token its
        // upgrade carried, which the offer checked against this loop's. Step 2
        // ends that connection for the re-key once the look may ask. A permit
        // that step 2 carries follows only a `Rekey` exit, after which
        // `handed` is None, so no permit waits on an attempt with no look.
        // FR-155 P3-3 (R1) — live work counts what this loop's table holds:
        // on a one-row Mac the GUI worker's sessions are there, and in no
        // registry of this process.
        if ctx.rekey.active() && handed.is_none() {
            tokio::select! {
                () = serving_kept(ctx.rekey.before_connect(table.len()), &mut table, &mut side, &mut kill_rx, &mut idle_rx, &indicator) => {},
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        table.close_all(ConnExit::Shutdown.label()).await;
                        close_side(&mut side, ConnExit::Shutdown.label()).await;
                        return Ok(());
                    }
                },
            }
        }

        // #2221 — how long this attempt runs decides whether its drop
        // restarts the ladder (see `ladder_after_drop`).
        let attempt_started = std::time::Instant::now();
        // FR-22 P6 — only an upgrade from here on can cut this attempt's wait
        // short: one before it says nothing of the path this attempt meets.
        if let Some(upgrades) = upgrades.as_mut() {
            upgrades.mark_unchanged();
        }
        let attempt = connect_once(
            &ctx,
            &cfg,
            &remote_cfg,
            encoder_preference,
            shutdown.clone(),
            indicator.clone(),
            consent_broker.clone(),
            connected.clone(),
            overlay_view_tx.clone(),
            rtt_sample_slot.clone(),
            crate::relay_probe::DerpTicketConn::new(derp_ticket_slot.clone()),
            tunnel_hub.clone(),
            &mut slowness_cycles,
            &mut delegation,
            &mut kill_rx,
            &mut consent_rx,
            &tunnel_reap_tx,
            &mut tunnel_reap_rx,
            &quic_setup_tx,
            &mut quic_setup_rx,
            &idle_tx,
            &mut idle_rx,
            &carrier_ready_tx,
            &mut carrier_ready_rx,
            &mut table,
            &mut side,
            &mut setups,
            &mut tunnel_peers,
            &mut tunnel_quic_peers,
            &mut kept_quic_peers,
            handed.take(),
        )
        .await;
        // FR-22 P5a — a race this connection started learns how it ended and
        // when, before anything here takes time. An exit that skipped its arm
        // names none. The next connection's server has said nothing yet.
        let conn_end = table.take_end();
        ctx.handover
            .ended(conn_end.map(|(exit, at)| (exit.label(), at)));
        // FR-138 — an exit that skipped its arm (a `?`) strands no session.
        table.close_stranded().await;
        // FR-158 P3a — nor a kept one: what it claimed and had not seen
        // answered waits again with its own deadline, and with a window every
        // peer it left ends here. With none, R3's park below runs as before.
        kept_quic_peers.detach(&mut tunnel_quic_peers, None);
        // FR-158 P3b — and the client's half: a terminal exit ends every
        // session the flows kept, and an exit that skipped its arm ends what
        // its socket's loss kept.
        tunnel_hub.connection_ended(conn_end.map(|(exit, _)| exit));
        // #4592 — nor a tunnel peer: what it left in the maps closes here, and
        // this dial does not wait for it.
        close_stranded_tunnel_peers(&mut tunnel_peers, &mut tunnel_quic_peers, &cfg.tenant_id)
            .await;
        // #4690 — a session still waiting for its offer keeps its setup for
        // the next connection; one whose peer this exit closed is gone.
        setups.sweep(std::time::Instant::now(), |s| {
            session_held(&table, &side, s)
        });
        if !matches!(attempt, Err(ConnectError::AuthRejected)) {
            recovered_last = false;
        }
        // FR-28 — only a connection that lived earns the next outage its flat
        // redials: #2221's bar, on every way a connection can end.
        if ctx.ws_is_up() {
            flat_redial.connection_ended(attempt_started.elapsed());
        }
        match attempt {
            Ok(()) => {
                info!("signaling connection closed cleanly, reconnecting");
                backoff = Duration::from_secs(1);
                slowness_cycles = 0;
                if auth_failures > 0 {
                    info!(
                        prior_auth_failures = auth_failures,
                        "auth recovered; clearing attention sentinel"
                    );
                    // Multi-org P1: sentinels are primary-owned (no per-org
                    // files) — a secondary's recovery must not clear one.
                    if ctx.is_primary {
                        notify::clear_attention();
                    }
                    auth_failures = 0;
                }
            }
            Err(ConnectError::AuthRejected) => {
                // FR-138 — a refused token: the device's credential is gone,
                // so the sessions it kept go with it.
                table.close_all("token_refused").await;
                // #4690 — and their setups with them, by the sweep. A session
                // still waiting for its offer keeps its own: the token may be
                // replaced within a second (a newer one in the config file, or a
                // renewal), and the device's standing goes on. A GUI worker's
                // delegated sessions keep theirs while its side holds their peers.
                setups.sweep(std::time::Instant::now(), |s| {
                    session_held(&table, &side, s)
                });
                // FR-103 — before the ladder: a newer token in the config file
                // (re-enrolled while this ran), else a renewal, which the
                // server grants up to 90 days past expiry. Either puts a
                // different token in use, worth ONE prompt retry; a refusal
                // right after a recovery waits out the ladder, so a server
                // that renews a token its socket then refuses cannot spin
                // this loop.
                if !recovered_last
                    && crate::token_renewal::recover(&renewal, &remote_cfg, ctx.renewal).await
                {
                    recovered_last = true;
                    tokio::select! {
                        _ = serving_delegated(tokio::time::sleep(Duration::from_secs(1)), &mut side) => {},
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                close_side(&mut side, ConnExit::Shutdown.label()).await;
                                return Ok(());
                            }
                        },
                    }
                    continue;
                }
                recovered_last = false;
                auth_failures = auth_failures.saturating_add(1);
                let auth_backoff = auth_backoff_for(auth_failures);
                warn!(
                    consecutive = auth_failures,
                    retry_in_secs = auth_backoff.as_secs(),
                    "agent token rejected; will retry — re-enrollment may be required"
                );
                // Raise the attention sentinel after the third
                // consecutive 401 — by then a transient server-side
                // JWT-cache miss has had time to recover and the
                // operator genuinely needs to act. Multi-org P1: the
                // sentinel is primary-only; a secondary org's auth death
                // is surfaced via the LocalAPI `OrgStatus` + logs.
                if auth_failures == 3 && ctx.is_primary {
                    match notify::raise_attention_with_reason(notify::REASON_AUTH, AUTH_NOTICE) {
                        Ok(path) => warn!(
                            path = %path.display(),
                            "wrote needs-attention sentinel"
                        ),
                        Err(e) => warn!(error = %e, "failed to write needs-attention sentinel"),
                    }
                }
                tokio::select! {
                    _ = serving_delegated(tokio::time::sleep(auth_backoff), &mut side) => {},
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            close_side(&mut side, ConnExit::Shutdown.label()).await;
                            return Ok(());
                        }
                    },
                }
            }
            Err(ConnectError::FatalGoodbye { reason, message }) => {
                // Multi-org P1: a SECONDARY org's goodbye (row deleted /
                // policy refused in THAT org) terminates only its own loop.
                // No sentinel (primary-owned), no exit-route purge (the
                // primary's overlay owns those routes), no process exit —
                // the supervisor in `run_cmd` records the terminal error
                // for the LocalAPI `OrgStatus`.
                if !ctx.is_primary {
                    // #1750 — the ONE line this org gets per start; the
                    // goodbye arm and the supervisor stay at DEBUG for it.
                    let gone = SecondaryGoodbye {
                        label: ctx.label.clone(),
                        reason,
                        message,
                    };
                    warn!(
                        org = %ctx.label,
                        "{gone} — stopping this org's loop (other orgs unaffected)"
                    );
                    close_side(&mut side, "loop_ended").await;
                    return Err(gone.into());
                }
                // rc.53: server told us to stop reconnecting. The
                // teardown of in-flight peers already ran in the
                // `handle_server_msg::ServerMsg::Goodbye` arm
                // (the session table + close_all_tunnel_peers) — this
                // arm only writes the operator sentinel + exits.
                // #2293 — the last line names what brings this install back:
                // systemd never restarts exit 7.
                let after =
                    crate::service::Install::detect(remote_cfg.config_path()).after_removal();
                let body = goodbye_notice(reason, &message, after);
                match notify::raise_attention_machine_aware_with_reason(
                    notify::REASON_GOODBYE,
                    &body,
                ) {
                    Ok(path) => warn!(
                        path = %path.display(),
                        ?reason,
                        "wrote needs-attention sentinel for FatalGoodbye"
                    ),
                    Err(e) => warn!(
                        error = %e,
                        ?reason,
                        "failed to write needs-attention sentinel for FatalGoodbye"
                    ),
                }
                // Exit with the documented code so the SCM supervisor's rc.53
                // code-7 fast-alarm fires on this FIRST exit (not after 8), with
                // the run marked clean first: a removal is no crash (#4292).
                // Operator sees the structured error within <1 minute.
                // P5/A2 — a fatal goodbye is a PERMANENT stop (the row is gone);
                // no restart will run the boot reconciler, so drop any exit-node
                // split-default now or the host stays blackholed until reboot.
                crate::purge_exit_routes();
                crate::run_end::exit_removed();
            }
            Err(ConnectError::KeyRotated {
                secret_base64,
                key_epoch,
            }) => {
                // FR-40 — the handler already persisted the new key (persist
                // FIRST, or a restart would bring the retired key back). Adopt
                // it here, in the one snapshot `connect_once` reads, and go
                // straight back: this is one device re-joining, not a fleet
                // event, so no stagger. `overlay::maybe_start` sees the
                // fingerprint change (it includes the public key) and rebuilds
                // the runtime; the join carries the new key + epoch.
                cfg.overlay_wg_secret_key = Some(secret_base64);
                cfg.overlay_wg_key_epoch = key_epoch;
                info!(
                    org = %ctx.label,
                    key_epoch,
                    "overlay key rotated — reconnecting under the new identity"
                );
                tokio::select! {
                    _ = serving_delegated(tokio::time::sleep(Duration::from_millis(500)), &mut side) => {},
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            close_side(&mut side, ConnExit::Shutdown.label()).await;
                            return Ok(());
                        }
                    },
                }
            }
            Err(ConnectError::Rekey) => {
                // FR-155 P3-2 — the look at the loop's top runs next, then the
                // dial: no ladder.
                backoff = Duration::from_secs(1);
            }
            Err(ConnectError::ReplacedByNewer { message }) => {
                let now = std::time::Instant::now();
                // Drop events older than the rolling window BEFORE pushing
                // the new one (so escalation depends only on what's actually
                // within the window). W4(d): 30 min, not 5 — the backoff
                // ladder below reaches 15 min, and a 5 min window would have
                // emptied mid-sleep and reset a live duel back to full speed.
                recent_replacements
                    .retain(|t| now.duration_since(*t) < Duration::from_secs(30 * 60));
                recent_replacements.push(now);
                let displacements = recent_replacements.len();
                warn!(
                    reason = %message,
                    count = displacements,
                    "server signalled this connection was replaced; staggering reconnect to break the duel"
                );

                // Legacy escalation (`ws_replaced_exit = true`): sentinel +
                // process exit at the 3rd displacement, as before W4(d), and
                // no crash since #4292. Off by default — see below.
                if displacements >= 3 && cfg.ws_replaced_exit.unwrap_or(false) {
                    // Multi-org P1: a secondary org's duel terminates only
                    // its own loop (see the FatalGoodbye arm's rationale).
                    if !ctx.is_primary {
                        warn!(
                            org = %ctx.label,
                            displacements,
                            "duplicate-instance duel on this org — stopping its loop \
                             (other orgs unaffected)"
                        );
                        close_side(&mut side, "loop_ended").await;
                        return Err(anyhow::anyhow!(
                            "duplicate-instance duel: displaced {displacements}× in the \
                             window — another process is using this org's agent_id ({message})",
                        ));
                    }
                    write_replaced_sentinel(&message, displacements);
                    // P5/A2 — bypasses RAII; drop any exit-node split-default so
                    // a duel-losing instance doesn't leave the host blackholed.
                    crate::purge_exit_routes();
                    crate::run_end::exit_duel_lost();
                }

                // W4(d) — NO process exit by default. Field (winhost-a, every
                // VPN transition): displacement storms on TLS-inspected paths
                // are ZOMBIE half-open WSes — self-limiting once the server's
                // receive-liveness reaps them — and each exit tore down the
                // WHOLE overlay (carriers, TUN, routes) for an event that
                // needed none of it. A TRUE duplicate-instance duel (copied
                // config.toml on another machine) isn't fixed by exiting
                // either: the supervisor respawns straight back into the
                // duel. Instead the operator sentinel is raised once per
                // storm and the ladder parks the loser at 15 min; the
                // overlay keeps running on its last netmap throughout.
                if displacements == 3 && ctx.is_primary {
                    write_replaced_sentinel(&message, displacements);
                }

                // 60 s minimum — long enough that two duelling instances
                // stagger out of phase and one wins; sustained duels climb
                // the ladder instead of escalating to an exit.
                tokio::select! {
                    _ = serving_delegated(tokio::time::sleep(replaced_backoff_for(displacements)), &mut side) => {},
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            close_side(&mut side, ConnExit::Shutdown.label()).await;
                            return Ok(());
                        }
                    },
                }
                // Reset the transient backoff — the next reconnect
                // attempt is paced by the 60 s above, not by the
                // exponential ladder.
                backoff = Duration::from_secs(1);
            }
            Err(ConnectError::HandedOver(replacement)) => {
                // FR-22 P5b — no outage began: the server has the device on
                // its books until the replacement's hello takes the old
                // socket's place, and what the old connection held is kept
                // as a net change keeps it. So the outage clock is not
                // stamped, and there is no ladder, no wait and no dial: the
                // next connection starts on the socket that is open.
                backoff = Duration::from_secs(1);
                handed = Some(*replacement);
            }
            Err(ConnectError::Transient(e)) => {
                // A5 — first failure of this outage stamps the clock the
                // reconnect-recovery update check keys off.
                let started_outage = ctx.note_ws_down();
                // #2221 — a session that lived ends with a 1 s first retry.
                // The ladder used to survive a successful reconnect, so every
                // later drop waited out the PREVIOUS outage's step (8 s in the
                // field after a pod roll; up to 60 s).
                backoff = ladder_after_drop(backoff, started_outage, attempt_started.elapsed());
                // rc.58: log the full `source()` chain alongside the
                // top-level Display — `tokio_tungstenite::Error`'s top
                // message is just "ws connect" / "ws read" without the
                // underlying TLS / DNS / ECONNREFUSED detail. Field
                // repro 2026-05-24: a flaky WSS handshake produced
                // identical-looking `error=ws connect` lines for
                // every failure mode, blocking root-cause analysis.
                // #3530 — a session that ended because this agent did not run
                // (frozen, or asleep) tried no connect, and none failed.
                if e.downcast_ref::<AgentDidNotRun>().is_some() {
                    warn!(
                        why = %e,
                        "signaling: the session ended while this agent did not run; reconnecting"
                    );
                } else {
                    let cause = error_chain(e.as_ref());
                    warn!(error = %e, %cause, "signaling connect failed; backing off");
                }
                // FR-28 — the load balancer answered 502: this tenant's pod is
                // rolling. A flat wait, and the ladder stays where it is.
                let flat_wait = flat_redial.step(
                    e.downcast_ref::<tokio_tungstenite::tungstenite::Error>()
                        .is_some_and(crate::ws_connect::is_lb_502),
                );
                if let Some(wait) = flat_wait {
                    info!(
                        wait_ms = wait.as_millis() as u64,
                        left = flat_redial.left(),
                        "signaling: the load balancer has no pod for this org yet; redialling flat (FR-28)"
                    );
                }
                // FR-138 — the wait serves what the last connection kept: a
                // deadline closes on time, and the person's Disconnect or the
                // idle limit ends a kept session at once.
                let wait = tokio::time::sleep(flat_wait.unwrap_or(backoff));
                tokio::pin!(wait);
                // FR-22 P6 — the path wake, on a ladder wait after a dial that
                // got no HTTP answer. One draw a wait, so a second upgrade
                // never brings the dial forward again (`path_wake_after`).
                let path_wake = upgrades.is_some()
                    && flat_wait.is_none()
                    && e.downcast_ref::<NoHttpAnswer>().is_some();
                let wake_draw = Duration::from_millis(rand::random_range(
                    crate::ws_connect::FLAT_REDIAL_WAIT_MS,
                ));
                loop {
                    let kept = table.has_kept() || side_holds_any(&side);
                    tokio::select! {
                        _ = &mut wait => {
                            if flat_wait.is_none() {
                                backoff = (backoff * 2).min(Duration::from_secs(60));
                            }
                            break;
                        },
                        // netstate PR-2b — the network moved: retry NOW with a
                        // reset ladder instead of waiting out a backoff sized
                        // for the network that no longer exists.
                        _ = next_major_netchange(&mut ladder_net_rx) => {
                            info!("network changed during reconnect backoff — retrying immediately");
                            backoff = Duration::from_secs(1);
                            flat_redial.restart();
                            // New network = new throttle regime: the slowness
                            // treadmill re-earns its verdict from scratch.
                            slowness_cycles = 0;
                            break;
                        },
                        // FR-22 P6 — a socket of this daemon reached the server,
                        // so the path is back: the wait ends sooner. Nothing
                        // else changes, and the timer above still doubles the
                        // ladder and leads to the dial.
                        _ = next_upgrade(&mut upgrades), if path_wake => {
                            let now = tokio::time::Instant::now();
                            let left = wait.deadline().saturating_duration_since(now);
                            if let Some(after) =
                                path_wake_after(left, attempt_started.elapsed(), wake_draw)
                            {
                                wait.as_mut().reset(now + after);
                                info!(
                                    saved_ms = left.saturating_sub(after).as_millis() as u64,
                                    "signaling: a socket of this daemon reached the server, so the reconnect wait is cut short (FR-22 P6)"
                                );
                            }
                        },
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                table.close_all(ConnExit::Shutdown.label()).await;
                                close_side(&mut side, ConnExit::Shutdown.label()).await;
                                return Ok(());
                            }
                            break;
                        },
                        event = table.next_event() => table.serve(event).await,
                        // FR-138 P2b (B4) — and the worker's delegated side.
                        event = next_side(&mut side) => serve_side(&mut side, event).await,
                        Some((sid, end)) = device_end(&mut kill_rx, &mut idle_rx), if kept => {
                            end_in_gap(&mut table, &mut side, sid, end, &indicator).await;
                        },
                    }
                }
            }
        }
    }
}

/// Auth-rejection backoff ladder. Tuned for "transient server JWT
/// cache miss recovers fast; persistent revocation gets surfaced to
/// the operator without burning CPU on retry storms."
///
/// 1st failure → 30 s (server might just be deploying)
/// 2nd → 60 s
/// 3rd → 5 min (sentinel raises here too)
/// 4th and beyond → 1 hour (stable steady-state)
pub(crate) fn auth_backoff_for(consecutive_failures: u32) -> Duration {
    match consecutive_failures {
        0 | 1 => Duration::from_secs(30),
        2 => Duration::from_secs(60),
        3 => Duration::from_secs(5 * 60),
        _ => Duration::from_secs(60 * 60),
    }
}

/// W4(d) — ReplacedByNewer backoff ladder (displacements counted over a
/// 30 min rolling window). Zombie half-open WSes self-limit once the
/// server reaps them, so early rungs stay quick; a sustained TRUE duel
/// parks the loser at the 15 min cap with the operator sentinel raised —
/// it never exits the process (the overlay keeps carrying traffic on its
/// last netmap; `ws_replaced_exit = true` restores the legacy exit).
///
/// 1st/2nd → 60 s (stagger two live dialers out of phase)
/// 3rd → 2 min, 4th → 4 min, 5th → 8 min, 6th+ → 15 min
pub(crate) fn replaced_backoff_for(displacements: usize) -> Duration {
    match displacements {
        0..=2 => Duration::from_secs(60),
        3 => Duration::from_secs(120),
        4 => Duration::from_secs(240),
        5 => Duration::from_secs(480),
        _ => Duration::from_secs(900),
    }
}

/// The ReplacedByNewer operator sentinel — written once per storm (at the
/// 3rd displacement in the window), whether or not the legacy exit is on.
fn write_replaced_sentinel(message: &str, displacements: usize) {
    let body = replaced_notice(message, displacements);
    match notify::raise_attention_machine_aware_with_reason(notify::REASON_DUPLICATE, &body) {
        Ok(path) => warn!(
            path = %path.display(),
            displacements,
            "wrote needs-attention sentinel for ReplacedByNewer escalation"
        ),
        Err(e) => warn!(
            error = %e,
            "failed to write needs-attention sentinel for ReplacedByNewer escalation"
        ),
    }
}

/// FR-133 — what this loop's sentinels say, held here so a test reads each one whole.
pub(crate) const AUTH_NOTICE: &str = "roomlerd: re-enrollment required.\n\nThe server is rejecting this \
    device's token. Either the device was removed or re-enrolled elsewhere, or its token expired and \
    could not be renewed. Run:\n\n\troomlerd re-enroll --token <new-jwt>\n\nwith a fresh enrollment \
    JWT from the admin UI to restore service.";
pub(crate) fn goodbye_notice(reason: AgentCloseReason, message: &str, after: &str) -> String {
    let why = notify::goodbye_words(reason);
    format!(
        "roomlerd: server-side close — {why}.\n\n{message}\n\nThe daemon will not reconnect. Re-enrol \
         with a fresh enrollment JWT from the admin UI:\n\n\troomlerd re-enroll --token <new-jwt>\n\n{after}"
    )
}
pub(crate) fn replaced_notice(message: &str, displacements: usize) -> String {
    format!(
        "roomlerd: duplicate-instance duel detected.\n\n{message}\n\nThis connection has been displaced \
         {displacements} times in the current window — another process (different physical host with a \
         copy of this config.toml, or a stale half-open connection through a TLS-inspecting middlebox) is \
         using the same agent_id. The daemon stays up and backs off; if this persists, stop the duplicate \
         or re-enrol THIS host with a fresh enrollment JWT to mint a new agent_id."
    )
}

/// #1750 — a SECONDARY org's loop ended because that org's server refuses this
/// enrollment for good (`AgentDeleted` / `PolicyRejected`).
///
/// Typed so the supervisors in `run_cmd` can tell it from a fault by
/// [`is_secondary_goodbye`] — never by the text — and log it ONCE: before, a
/// dead secondary org cost two ERRORs and a WARN on every daemon start, for a
/// machine whose primary was perfectly healthy (field: a MacBook carried three
/// such enrollments for a month). The text is also what `roomler status`
/// shows for the org, so it names every way out.
///
/// Nothing here removes the enrollment: `AgentDeleted` also covers a
/// QUARANTINED row (`auth_agent::refusal_reason`), which an admin can lift, so
/// dropping the org is the owner's call.
#[derive(Debug, thiserror::Error)]
#[error(
    "server goodbye ({reason:?}): {message} — org {label:?} refuses this machine \
     (removed, quarantined or refused by policy there). Re-enroll it with \
     `roomlerd re-enroll --org {label} --token <new-jwt>`, or stop serving it: \
     `roomlerd org disable {label}` (kept; `roomlerd org enable {label}` restores it) \
     or `roomlerd org rm {label}`. Restart the daemon to apply"
)]
pub struct SecondaryGoodbye {
    pub label: String,
    pub reason: AgentCloseReason,
    pub message: String,
}

/// Whether an org loop ended on a [`SecondaryGoodbye`] — an outcome the loop
/// has already reported as its one WARN, not a fault. Sees through
/// `anyhow::Context` layers.
pub fn is_secondary_goodbye(e: &anyhow::Error) -> bool {
    e.downcast_ref::<SecondaryGoodbye>().is_some()
}

#[derive(Debug, thiserror::Error)]
enum ConnectError {
    #[error("auth rejected")]
    AuthRejected,
    /// rc.53: server explicitly told us to stop reconnecting (row
    /// deleted, policy refused, or any unknown future-variant reason
    /// which `AgentCloseReason::Deserialize` rounds to
    /// `PolicyRejected`). The outer `run()` loop responds with a
    /// needs-attention sentinel + `process::exit(AGENT_DELETED_EXIT_CODE)`
    /// so the SCM supervisor's code-7 fast-alarm fires immediately.
    #[error("fatal goodbye: {reason:?}: {message}")]
    FatalGoodbye {
        reason: AgentCloseReason,
        message: String,
    },
    /// rc.53: server told us a newer WS connection displaced us
    /// (duplicate-instance duel). The outer loop backs off ≥60 s on
    /// the first 1-2 events (so two duelling instances stagger out
    /// of phase and one wins); escalates to fatal +
    /// process::exit(AGENT_DELETED_EXIT_CODE) on the 3rd event
    /// within a 5 min rolling window.
    #[error("replaced by newer connection: {message}")]
    ReplacedByNewer { message: String },
    /// FR-40 — the `rc:agent.key_rotate` handler minted + PERSISTED a new
    /// overlay key for this org. The outer `run()` loop adopts it in its
    /// config snapshot (the only copy `connect_once` ever reads) and
    /// reconnects at once: the overlay runtime's fingerprint includes the
    /// public key, so the reconnect rebuilds it and joins under the new
    /// identity. Carries the secret in-process only — it never crosses a
    /// socket.
    #[error("overlay key rotated (epoch {key_epoch}); reconnecting under the new identity")]
    KeyRotated {
        secret_base64: String,
        key_epoch: u32,
    },
    /// FR-22 P5b — the hand-over: this connection gave its place to a
    /// replacement whose upgrade has already answered. The outer loop starts
    /// the next connection on that socket, with no wait and no dial. Nothing
    /// was lost: the device stays registered until the replacement's hello
    /// takes the old socket's place.
    #[error("handed over to the replacement socket")]
    HandedOver(Box<crate::handover::Replacement>),
    /// FR-155 P3-2 — step 2 of the re-key ended this connection, so that the
    /// look before the next one asks for new credentials. The outer loop
    /// dials again at once; what the connection held is kept as at a lost
    /// path.
    #[error("ended for the re-key; the look before the next connection asks")]
    Rekey,
    #[error(transparent)]
    Transient(#[from] anyhow::Error),
}

#[allow(clippy::too_many_arguments)]
async fn connect_once(
    ctx: &OrgCtx,
    cfg: &AgentConfig,
    // Remote config — the live `exec_enabled` and the persist path.
    remote_cfg: &crate::remote_config::RemoteConfigServices,
    encoder_preference: crate::encode::EncoderPreference,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    indicator: ViewerIndicator,
    consent_broker: crate::consent::ConsentBroker,
    connected: Arc<AtomicBool>,
    overlay_view_tx: tokio::sync::watch::Sender<OverlayView>,
    // B1 — this connection publishes its downgraded overlay event sender
    // here (the RTT prober bridge reads it).
    rtt_sample_slot: RttSampleSlot,
    // #4569 — this connection's part in the DERP ticket; its slot spans reconnects (see run()).
    mut derp_ticket: crate::relay_probe::DerpTicketConn,
    tunnel_hub: crate::tunnel::client_mgr::TunnelClientHub,
    // Slowness-cycle treadmill counter (see [`WS_SLOWNESS_TREADMILL_CAP`]) —
    // lives in `run`'s loop so it spans reconnects; reset on a clean close
    // and on a netstate Major (new network = new regime).
    slowness_cycles: &mut u32,
    // FR-43 P2b — this process's part in delegation: the daemon's channel, the
    // worker's two ends, or neither.
    delegation: &mut crate::delegate::Delegation,
    // Overlay "Disconnect" → session ObjectId to tear down. Borrowed
    // (not owned) so the same receiver survives across reconnects.
    kill_rx: &mut mpsc::Receiver<crate::rc_sessions::KillOrder>,
    // FR-27 — Approve/Deny from a NATIVE consent panel.
    consent_rx: &mut mpsc::Receiver<(String, bool)>,
    // #1754 — the tunnel-peer reap channel: the sender every new tunnel
    // peer gets a clone of, and the receiver the reap arm drains. Both
    // borrowed from `run` so they span reconnects (see the channel's doc).
    tunnel_reap_tx: &crate::tunnel::reap::ReapSender,
    tunnel_reap_rx: &mut mpsc::Receiver<crate::tunnel::reap::TunnelReap>,
    // #1761 — the QUIC-setup outcome channel: the sender each spawned
    // TURN-relayed setup reports on, and the receiver the outcome arm
    // drains. Both borrowed from `run` so they span reconnects.
    quic_setup_tx: &crate::tunnel::quic_setup::QuicSetupSender,
    quic_setup_rx: &mut crate::tunnel::quic_setup::QuicSetupReceiver,
    // FR-101 P4b-2 — the idle-limit channel: the sender each live session's
    // watcher gets a clone of, and the receiver the device-end arm drains
    // beside `kill_rx`. Both borrowed from `run` so they span reconnects.
    idle_tx: &mpsc::Sender<bson::oid::ObjectId>,
    idle_rx: &mut mpsc::Receiver<bson::oid::ObjectId>,
    // FR-102 P9d — handed (cloned) to every live session's peer so its carrier
    // observation can signal this loop, and the receiver the `carrier_ready_rx`
    // arm drains. Both borrowed from `run` so they span reconnects (see the
    // channel's doc).
    carrier_ready_tx: &mpsc::Sender<bson::oid::ObjectId>,
    carrier_ready_rx: &mut mpsc::Receiver<bson::oid::ObjectId>,
    // FR-138 P2a — the org's sessions, borrowed from `run` so a kept one
    // outlives this connection. Every exit below detaches or closes them.
    peers: &mut SessionTable,
    // FR-138 P2b (B1) — a GUI worker's delegated sessions the daemon will
    // claim, borrowed from `run`: this connection's exits leave them alone,
    // but for the machine's own (B8).
    side: &mut Option<DelegatedSide>,
    // #4690 — the org's session setups, borrowed from `run`: what a request
    // on this connection resolved, for an offer on this one or a later one.
    setups: &mut Setups,
    // #4592 — this org's tunnel peers, owned by `run` and swept by it after
    // every connection, so no way out of this function can leave one unclosed.
    // T2.10d: one `AgentTunnelPeer` per active `roomler` session. Distinct
    // map from the remote-control sessions because the namespaces don't
    // overlap and the lifecycles differ — tunnel peers live until
    // `TunnelTerminate` / disconnect; rc peers live until session-end.
    tunnel_peers: &mut HashMap<bson::oid::ObjectId, Arc<crate::tunnel::peer::AgentTunnelPeer>>,
    // Phase 1d (quic-v1): one `AgentQuicPeer` per active tunnel session
    // negotiated onto the QUIC transport. Separate map from `tunnel_peers`
    // (WebRTC DC) because a session uses exactly one data plane —
    // `TcpForwardForward` dispatch checks this map first and falls back to
    // the WebRTC `tunnel_peers` map. Same lifecycle: live until
    // `TunnelTerminate` / WS disconnect.
    tunnel_quic_peers: &mut TunnelQuicPeers,
    // FR-158 P3a — `run`'s kept table: this connection claims what it holds
    // and hands it what it keeps.
    kept_quic_peers: &mut KeptQuicPeers,
    // FR-22 P5b — the socket the last connection's hand-over left: this
    // connection starts on it. Its upgrade answered and the server accepted
    // the token it carried, so there is no dial, and what follows is the
    // same hello every connection says.
    handed: Option<crate::handover::Replacement>,
) -> Result<(), ConnectError> {
    let (mut ws, token) = if let Some(replacement) = handed {
        info!(
            server = %cfg.ws_url(),
            "continuing on the control socket the hand-over opened (role=agent)"
        );
        replacement.into_parts()
    } else {
        // FR-103 — the token as of THIS connect, never the startup copy.
        let token = ctx.token.get();
        let control = control_dial(&cfg.ws_url(), &cfg.tenant_id, &token);
        info!(server = %cfg.ws_url(), "connecting to signaling server (role=agent)");

        // rc.58: each dial has a hard timeout. A hung TLS handshake (rustls
        // refusing renegotiation against an LB that requests it mid-stream is
        // one observed mode) would otherwise sit here indefinitely, never
        // giving the outer backoff loop a chance to fire. The timeout becomes
        // another `Transient` so the backoff handles it like any other
        // connection failure.
        // #2187 — the server's address comes from `ctl_dns`: a name resolved
        // before never waits on a resolver that has stopped answering (an exit
        // whose DNS died kept a dropped control WS from ever reconnecting).
        // #3656 — the token rides `Authorization: Bearer`; a server older than
        // that hears it once more in the query (`ws_connect::dial`), and the
        // arms below read the last answer.
        // FR-138 — and the dial serves what the last connection kept meanwhile.
        let dial = crate::ws_connect::dial(&control, WS_CONNECT_TIMEOUT);
        let dialled = serving_kept(dial, peers, side, kill_rx, idle_rx, &indicator).await;
        let (ws, response) = match dialled {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                if let tokio_tungstenite::tungstenite::Error::Http(ref resp) = e
                    && resp.status().as_u16() == 401
                {
                    // #2512 — the server refuses this token: say so on the
                    // slot, so the DERP dialer and the log uploader stop
                    // spending requests it will only 401, until a new token
                    // or the next accepted upgrade.
                    if ctx.token.mark_refused(&token) {
                        info!(
                            org = %ctx.label,
                            "agent token refused; DERP dials and log uploads for this \
                             enrollment wait until it is accepted again or replaced"
                        );
                    }
                    return Err(ConnectError::AuthRejected);
                }
                // FR-22 P6 — marked where no HTTP answer came; the text is
                // today's either way.
                return Err(ConnectError::Transient(dial_failed(e)));
            }
            Err(_elapsed) => {
                return Err(ConnectError::Transient(dial_timed_out()));
            }
        };
        debug!(status = ?response.status(), "ws upgrade complete");
        (ws, token)
    };
    // FR-156 P2b1b — the address this control socket reached, a dialled one
    // or the hand-over's: netstate looks up the route toward it, and a move
    // of that route is a move of the control path.
    crate::ws_connect::note_control_peer(&cfg.ws_url(), &ws);

    // rc.58: now that the WS handshake is done, flip the watchdog's
    // `signaling` pump on for the lifetime of this connection. The
    // RAII guard ensures EVERY return path (Ok, ?-propagated Err,
    // explicit `return Err(...)`) also flips it back off, so the next
    // backoff-reconnect cycle isn't counted against the 90 s stall
    // threshold. See the type-level comment on `SignalingPumpGuard`.
    let _pump_guard = SignalingPumpGuard::activate(ctx.pump);
    // #2551 — the setup below awaits too (the hello, the overlay start) while
    // the pump already counts: name it, so a stall here is not blamed on the
    // select loop. Dropped where the loop starts; its arms name their own.
    let setup_stage = watchdog::enter(ctx.pump, "setup");
    // Unification P1 — mark the daemon connected for the LocalAPI; the guard
    // clears it on every return path (like `_pump_guard`), stamping the loss's
    // time first (#4367). Sentinel clearing is primary-only (see
    // `ConnectedGuard::mark`).
    let _connected_guard =
        ConnectedGuard::mark(connected, ctx.control_lost_at_ms.clone(), ctx.is_primary);

    // Fleet RPC — teach the redactor THIS org's agent token before any exec
    // can run. Registered per-org (the registry is process-wide) so a command
    // asked for by org A can never leak org B's token in its output.
    crate::exec::register_secret(&token);
    // FR-103 — the server accepted this token: the renewal task looks now.
    ctx.renewal_connected.notify_one();
    // #2512 — and the loops that held their requests on its refusal resume.
    if ctx.token.mark_accepted(&token) {
        info!(
            org = %ctx.label,
            "agent token accepted again; DERP dials and log uploads resume"
        );
    }

    // Say hello.
    // #3439 — subscribed before the generation is read, so an answer that lands
    // after this wakes the loop, which announces it at once.
    let mut caps_news = crate::encode::caps::news();
    // FR-138 — the switch, read once for this connection: with it on, the
    // hello says `rc-resume` (P4-0: it asks for a window, and nothing else
    // changes before one) and claims what the last connection kept. P2b
    // (A11): a loop that holds the delegation host reads it as every loop
    // does; its delegated sessions are kept as records, one it cannot keep unclaimed.
    let survive = crate::session_table::connection_keeps(
        crate::session_table::survive_enabled(),
        delegation.host().is_some(),
    );
    let kept_sessions = peers.begin_connection(survive).await;
    // FR-158 P3a — the tunnel switch, read once for this connection like the
    // one above: with it on, the hello says `tunnel-resume` and claims the
    // tunnel sessions this device kept as their exit.
    let keep_tunnels = ctx
        .tunnel_keep
        .unwrap_or_else(tunnel_sessions_survive_enabled);
    let kept_tunnel_ids = kept_quic_peers.begin_connection(keep_tunnels);
    // FR-158 P3b — and the sessions this device's flows kept as their client,
    // claimed after the exit's, so the hello claims 256 at most.
    let kept_client_tunnels = tunnel_hub.begin_connection(
        keep_tunnels,
        crate::tunnel::kept::MAX_CLAIMS.saturating_sub(kept_tunnel_ids.len()),
    );
    // FR-22 Part 5 — this connection's server has said nothing about a
    // hand-over yet, which reads `off`. The hello says the verb where the
    // device's own key allows one (`control_ws_handover`), read once here
    // like the switch above: the same word for the connection's whole life.
    let handover_word = ctx.handover.began(remote_cfg.control_ws_handover());
    // #3992 — the hello says every word the heartbeat would: one read
    // (`Announcer::now`) and one builder (`Announcer::caps`) for both. So a
    // supervised Mac's hello carries what its attached worker has already
    // said, its permissions and, on one row, the person's floor included,
    // rather than the root daemon's own `no-gui-session` for the 30 s until
    // the first beat, after every reconnect. Only a loop that holds the host
    // passes it: the primary, and on a one-row Mac every org (FR-43 P3b).
    // Each such loop subscribes to what the worker says after the hello before
    // the hello reads its words.
    let announcer = Announcer {
        agent_id: &cfg.agent_id,
        ssh_enabled: cfg.ssh_on_this_run(),
        multi_org_tun: cfg.overlay_multi_org,
        is_primary: ctx.is_primary,
        survive,
        // FR-158 P3a — `tunnel-resume`, exactly while the switch is on.
        tunnel_resume: keep_tunnels,
        handover: handover_word,
        // FR-157 P1 (D1) — a Mac's daemon says the screen-worker word on every
        // loop, the worker none, and no other platform one.
        gui_worker: crate::macos_supervisor::word_without_host(
            cfg!(target_os = "macos"),
            crate::supervision::current(),
            cfg.macos_one_row,
        ),
    };
    let announced::Hello {
        caps: hello_caps,
        last: hello_announced,
        mut worker_news,
    } = announcer.hello(delegation.host());
    let hello_permissions = hello_caps.permissions.clone();
    let hello_session_policy = hello_caps.session_policy;
    let (arch, arch_emulated) = crate::arch::native();
    let hello = ClientMsg::AgentHello {
        machine_name: cfg.machine_name.clone(),
        os: detect_os(),
        // FR-97 P0d — the hardware's architecture, not this build's.
        arch,
        arch_emulated,
        agent_version: env!("CARGO_PKG_VERSION").to_string(),
        displays: stub_displays(),
        caps: Box::new(hello_caps),
        // Tunnel mesh subnet-router: advertise the CIDRs this host offers to
        // route — explicit `advertise_routes` config unioned with auto-detected
        // local subnets. Admin-gated server-side (untrusted until an admin
        // approves them into this agent's `routes`).
        advertised_routes: crate::subnet_detect::local_advertised_routes(cfg),
        // Multi-region relay PoPs: advertise the probe capability so the
        // server may push `rc:relay.regions` (it never sends the variant to
        // an agent that didn't flag it — our deserializer would error).
        supports_relay_regions: crate::relay_probe::probing_enabled(),
        // P6 — publish the host key's PUBLIC half so a caller can verify what
        // it dialled. Empty here is meaningful ("this device cannot prove
        // itself"), never "trust anything".
        ssh_host_pubkey: ssh_host_pubkey_for(cfg),
        // FR-100 P1a — THIS enrollment's device key, on every org's
        // connection (one key per org, never shared): made on the first
        // hello, kept beside the config, and offered only once it is on disk.
        peer_auth_key: crate::peer_auth::hello_key(remote_cfg.config_path(), &cfg.tenant_id),
        // FR-138 — the sessions kept through the last socket's loss, claimed
        // back. Empty unless the switch is on and a window was announced.
        kept_sessions,
        // FR-158 P3a — the tunnel sessions this device kept as their exit
        // through the last socket's loss, claimed back: each once, oldest
        // first, at most 256. Empty unless the switch is on. P3b: then the
        // ones it kept as their client.
        kept_tunnels: kept_tunnel_ids
            .into_iter()
            .map(
                |session_id| roomler_ai_remote_control::signaling::KeptTunnel {
                    session_id,
                    role: roomler_ai_remote_control::signaling::KeptRole::Exit,
                },
            )
            .chain(kept_client_tunnels)
            .collect(),
    };
    // FR-138 P2a-2 (L8) — the send can take `WS_SEND_TIMEOUT`, and what the
    // last connection kept is served meanwhile: its deadlines, its ends.
    serving_kept(
        send_msg(&mut ws, &hello),
        peers,
        side,
        kill_rx,
        idle_rx,
        &indicator,
    )
    .await
    .context("sending hello")?;
    // rc.58: explicit tick on hello — the 25 s keepalive timer hasn't
    // fired yet, and a slow first server response (no inbound frame
    // for 30+ s) would otherwise leave the pump's `last_tick` at the
    // gate-activation instant. Belt-and-suspenders: the gate already
    // reset the timer, so this only matters when the server stalls
    // immediately after upgrade.
    watchdog::tick(ctx.pump);
    info!(
        permissions = ?hello_permissions,
        session_policy = ?hello_session_policy,
        "rc:agent.hello sent"
    );
    // FR-55 P4 — this connection says goodbye when the computer is going to
    // sleep. After the hello, because the server keys the notice by the
    // hello's connection; one that comes up inside an announced sleep is told
    // at once (`sleep_notice::register_control`).
    let (_sleep_goodbye, mut goodbye_rx) = crate::sleep_notice::register_control();
    // A5 — if this connect ended a ≥1 h outage, the fleet may have shipped a
    // fix (or a forced update push) we never saw; check now, not in ≤4 h.
    ctx.note_ws_up_and_maybe_recheck_update();

    // Outbound channel shared by all per-session peers. Peers push their
    // locally-gathered ICE candidates and state-change terminates here;
    // the main loop flushes them to the WS.
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<ClientMsg>(PEER_OUTBOUND_CAP);
    // Multi-region relay probing: the server's last region push (per
    // connection) + the periodic re-prober (exits with the connection —
    // its sends fail once `outbound_rx` drops).
    let relay_regions_slot: crate::relay_probe::RegionSlot = Default::default();
    if crate::relay_probe::probing_enabled() {
        tokio::spawn(crate::relay_probe::periodic_reprobe(
            relay_regions_slot.clone(),
            outbound_tx.clone(),
        ));
    }
    // P3b-2 PR-C: publish this connection's egress so tunnel-client flow
    // supervisors can open sessions over it; the guard clears it to `None` on
    // every exit path (like `_connected_guard`), so a supervisor holding the
    // dead egress re-waits for the next connection's sink.
    // FR-40 P1c — if the PREVIOUS session of this org ended in a key
    // rotation, say so again on this healthy socket: the copy sent on the
    // dying session can be lost (it was, in the second field run).
    drain_pending_rotation_report(&cfg.tenant_id, &outbound_tx);
    // FR-138 — and what the device ended while no socket was up.
    peers.connected(&outbound_tx);
    // FR-99 P1d — the curtains the previous process died holding, reported as
    // `worker_exit` on the first healthy connection of the org each belonged to.
    crate::privacy::drain_leftovers(&cfg.tenant_id, &outbound_tx);
    let _sink_guard = tunnel_hub.publish_sink(outbound_tx.clone());
    // FR-43 P2b — point the delegation channel at THIS connection's outbound
    // queue, so a worker's `SdpAnswer` / `Ice` reach the server.
    //
    // Re-set on every reconnect, deliberately: the sender belongs to the
    // connection, not the daemon. A worker reply that arrives while no WS is
    // up is dropped rather than queued, because a session without a control
    // plane is a session the server has already forgotten — queueing it would
    // deliver an answer to a question nobody is still asking.
    // Cloned FIRST so its borrow of `delegation` ends here — the worker's
    // receiver below is borrowed for the whole connection, and a process is
    // one role or the other, so only one of these is ever `Some`.
    //
    // FR-43 P3b — each org's loop that holds the host points it at its own WS,
    // and a worker reply goes back on the WS of the org whose session it is.
    // A secondary holds the host only on a one-row Mac's daemon.
    let delegate = delegation.host().cloned();
    if let Some(delegate) = delegate.as_ref() {
        delegate.set_outbound(
            crate::delegate::org_key(ctx.is_primary, &ctx.label),
            outbound_tx.clone(),
        );
    }
    // FR-43 P2c, #3992 — what we last told the server: the words the hello
    // carried, never a value read again afterwards, until a beat carries newer
    // ones. So the first beat sends no caps unless something changed since the
    // hello. Per CONNECTION, not per process: a reconnect's hello is built from
    // a fresh read, and the server replaces what it held with it. Only a hello
    // makes this value: there is no other to start from.
    let mut last_announced = hello_announced;
    // FR-43 P2b-2 — the WORKER's ends. The receiver is borrowed for this
    // connection; the sender is cloned so a delegated session can hold it.
    let (mut delegated_in, delegated_out) = match delegation.worker_mut() {
        Some((rx, tx)) => (Some(rx), Some(tx.clone())),
        None => (None, None),
    };
    // Phase 3b: if overlay is enabled, start the node runtime (relay mode)
    // and capture the channel its `rc:overlay.*` events flow into. The
    // runtime sends its `ClientMsg`s back through `outbound_tx`, like any
    // peer, and tears down when this connection's `overlay_evt_tx` drops.
    // #2551 — a re-attach to a persistent runtime awaits that runtime's
    // event channel, unbounded. FR-138 P2a-2 (L8) — so what the last
    // connection kept is served meanwhile, as at the dial.
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    watchdog::stage(ctx.pump, "setup.overlay");
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    let mut overlay_evt_tx = serving_kept(
        crate::overlay::maybe_start(
            cfg,
            ctx.token.clone(),
            outbound_tx.clone(),
            overlay_view_tx.clone(),
            derp_ticket.slot(),
            crate::ssh::SessionServices {
                power_activity: Some(crate::power::shared_activity().clone()),
                asker: crate::ssh::Asker::Here {
                    broker: consent_broker.clone(),
                    indicator: indicator.clone(),
                    companion: crate::companion::Companion::System,
                },
                activity: crate::ssh::ActivitySink::new(cfg, outbound_tx.clone()),
            },
        ),
        peers,
        side,
        kill_rx,
        idle_rx,
        &indicator,
    )
    .await;
    // #4690 — a session the device ended while this connection came up (its
    // deadline, or the person, in `serving_kept`) leaves no setup for an offer
    // on it.
    setups.sweep(std::time::Instant::now(), |s| session_held(peers, side, s));
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    watchdog::stage(ctx.pump, "setup");
    // B1 — install THIS connection's RTT-sample sink: a hook wrapping a
    // WEAK handle to the runtime's event channel. `None` when overlay is
    // off; a stale hook is harmless (weak upgrade fails once the runtime
    // is gone).
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    {
        *rtt_sample_slot.write().unwrap_or_else(|e| e.into_inner()) =
            overlay_evt_tx.as_ref().map(|t| {
                let weak = t.downgrade();
                let hook: crate::localapi_state::RttSampleHook =
                    Arc::new(move |node_hex: &str, rtt_ms: u32| {
                        let Ok(node_id) = bson::oid::ObjectId::parse_str(node_hex) else {
                            return;
                        };
                        if let Some(tx) = weak.upgrade() {
                            let _ = tx.try_send(
                                tunnel_core::overlay::runtime::OverlayEvent::RttSample {
                                    node_id,
                                    rtt_ms,
                                },
                            );
                        }
                    });
                hook
            });
    }
    // Without an overlay surface nothing publishes the view; keep the params
    // used so the LocalAPI wiring stays feature-agnostic in `run_cmd`.
    #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
    let _ = (&overlay_view_tx, &rtt_sample_slot);
    // 2026-07-27 — this connect iteration starts with only what the last one
    // kept (FR-138); release any GPU-clock pin a previous iteration left
    // engaged for sessions that have since ended.
    crate::gpu_clock::on_sessions_changed(peers.len());
    // #4690 — what each session's request resolved lives in `setups`, which
    // `run` owns: the offer that builds the peer reads it, on this connection
    // or a later one, and the session's end removes it.
    // The tunnel peers' two maps are `run`'s (#4592), empty at this point.
    // R3 — reclaim any QUIC peers stashed by a prior session's TRANSIENT exit
    // (empty unless `tunnel_peers_survive_reattach` is on ⇒ pre-R3 identical).
    // FR-158 P3a — and what the hello claimed from the kept table, in the map
    // before the first frame, so a forward for a claimed session finds its
    // peer before the server's answer as after it (empty unless the switch
    // is on).
    for (sid, peer) in reclaim_survived_quic_peers(&cfg.tenant_id)
        .into_iter()
        .chain(kept_quic_peers.adopt())
    {
        hold_tunnel_quic_peer(tunnel_quic_peers, sid, peer);
    }
    // #1761 — the TURN-relayed QUIC setups this connection has in flight,
    // each on its own task, with the candidates that arrived meanwhile and
    // a cancel flag. Fresh per connection like the maps above: a setup
    // that outlives the connection reports to the next one, which holds no
    // entry for it and closes what it built.
    let mut pending_quic_setups = crate::tunnel::quic_setup::PendingQuicSetups::default();

    // Keepalive. nginx + K8s ingress commonly idle-close WSes at 60-120s of
    // silence; send an application-level Ping every 25s so the connection
    // survives quiet periods between sessions.
    let mut keepalive = tokio::time::interval(WS_KEEPALIVE_EVERY);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await; // Swallow the immediate first tick.

    // Phase 7: heartbeat telemetry. The server uses this to refresh
    // `agents.last_seen_at` so a quiet but connected agent doesn't
    // appear "online forever" if its WS dies silently. 30 s cadence
    // pairs with a "online if last_seen_at > now - 90 s" rule on the
    // server side. active_sessions comes straight from the peer map.
    // Stats PR-5: the promised sysinfo follow-up — every heartbeat now
    // carries an `AgentSysStats` block (process rss/cpu, host net
    // counters, overlay carrier tallies + median peer RTT from the
    // published view). The legacy top-level rss/cpu fields are filled
    // too, but the server reads only the block.
    let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await; // Swallow the immediate first tick.
    // FR-155 P3-2 — step 2 of the re-key, where this loop carries one: a poll
    // while connected.
    let rekey_poll = tokio::time::sleep(ctx.rekey.poll_every());
    tokio::pin!(rekey_poll);
    let mut sys_sampler = crate::telemetry::SysSampler::new();
    // #3439 — session requests that came before the probe's first answer.
    let mut held = crate::held_requests::HeldRequests::default();
    // FR-155 P3-3 — the look at a kept key order: first `LOOK_EVERY` after the
    // connection opens, so the server's delivery at connect is handled first.
    let mut key_order_look = crate::key_order::look_interval();
    // FR-155 P3b (W14) — the retry of a key order kept while another run held
    // the one-row lock.
    let mut write_kept_retry = crate::one_row::write::retry_interval();

    // Receive-liveness stamp: refreshed on EVERY inbound frame (the Pongs the
    // server auto-sends for our keepalive Pings count), checked against
    // `WS_RX_DEADLINE` on the keepalive tick. See the const's doc for why
    // send-success is not a liveness signal.
    let mut last_rx = std::time::Instant::now();
    // Pong-RTT detector state: pings stamp `ws_epoch`-relative millis into
    // their payload; the echoed pong yields an exact application-level RTT.
    let ws_epoch = std::time::Instant::now();
    let mut slow_pongs: u32 = 0;
    // Send time of the newest keepalive ping still awaiting its pong.
    // `None` once any stamped pong arrives (the RTT verdict then comes from
    // the stamp itself). Checked at each keepalive tick: still outstanding
    // past the degradation bound = a strike WITHOUT waiting for the late
    // pong to crawl back.
    let mut outstanding_ping: Option<std::time::Instant> = None;

    // A5 — resume detection. Every timer here runs on the MONOTONIC clock,
    // which excludes suspend on Linux and macOS (`CLOCK_MONOTONIC`,
    // `CLOCK_UPTIME_RAW`) — so after a sleep the RX deadline picks up where
    // it left off and a socket that died during the nap stays trusted for up
    // to ~80 more seconds. Wall-vs-monotonic skew at the keepalive tick
    // catches the nap (the overlay runtime uses the same trick) and cycles
    // the WS immediately: a fresh connect is cheap, a post-resume zombie
    // socket is not. #3530: Windows' QPC counts the sleep, so there this
    // check stays quiet and the RX deadline trips at once instead, as it does
    // after a freeze on any OS (SIGSTOP, a cgroup freeze). The late keepalive
    // tick then words that line.
    let mut skew_wall = std::time::SystemTime::now();
    let mut skew_mono = std::time::Instant::now();
    // #3530 — the keepalive tick's pause, for a send or read that fails after
    // that tick ran at a thaw, which restarts `skew_mono`. Per session.
    let mut pause = RememberedPause::default();

    // netstate PR-2 — probe-then-cycle on Major network changes. `Some` =
    // a probe ping is out: (window start, missed windows so far); verdict
    // at the next keepalive tick (pulled forward to the deadline).
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    let mut net_rx: Option<NetDeltaRx> =
        tunnel_core::overlay::netstate::handle().map(|h| h.subscribe());
    // A build with no monitor hears only a simulated change ([`simulate`]).
    #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
    let mut net_rx: Option<NetDeltaRx> = Some(simulate::changes_for(&cfg.tenant_id));
    let mut netchange_probe: Option<(std::time::Instant, u8)> = None;
    // FR-22 P5b — a frame the hand-over's last look read off the socket,
    // for the arm that reads the socket ([`next_inbound`]).
    let mut looked: Option<Inbound> = None;

    // FR-121 — the primary org's connection tells the server about the
    // device's loopback relay: what it is now, then every change.
    let mut local_relay_rx = ctx.is_primary.then(crate::rc_local_turn::subscribe);
    if let Some(rx) = local_relay_rx.as_mut() {
        let relay = rx.borrow_and_update().clone();
        if relay.is_some() {
            send_local_relay(&outbound_tx, relay);
        }
    }

    // #2551 — setup is done: from here each arm names its own stage.
    drop(setup_stage);
    loop {
        tokio::select! {
            relay = next_local_relay(&mut local_relay_rx) => {
                let _stage = watchdog::enter(ctx.pump, "local_relay");
                send_local_relay(&outbound_tx, relay);
                watchdog::tick(ctx.pump);
            }
            _ = shutdown.changed() => {
                // #2551 — every arm names its stage, so a stall says where.
                let _stage = watchdog::enter(ctx.pump, "shutdown");
                if *shutdown.borrow() {
                    info!("shutdown signalled; closing ws");
                    peers.end_connection(ConnExit::Shutdown).await;
                    close_side(side, ConnExit::Shutdown.label()).await;
                    close_all_tunnel_peers(tunnel_peers, ConnExit::Shutdown).await;
                    // FR-158 P3a — and never keep them: what the kept table
                    // holds ends, its claims out of the map first.
                    kept_quic_peers.end_all(tunnel_quic_peers, ConnExit::Shutdown);
                    // Terminal: a daemon shutdown must tear peers down, never
                    // stash them (the process is going away).
                    close_all_tunnel_quic_peers(tunnel_quic_peers).await;
                    close_control_socket(&mut ws).await;
                    return Ok(());
                }
            }
            // FR-55 P4 — the computer is going to sleep, and its viewers have
            // been told (P5h runs first). The goodbye goes out, the hook hears
            // it went, and then this connection closes like one the server
            // closed: every peer closed, never just dropped, or its UDP
            // sockets outlive it. `run` holds the next dial until the wake.
            Some(goodbye) = goodbye_rx.recv() => {
                let _stage = watchdog::enter(ctx.pump, "sleep");
                let crate::sleep_notice::Goodbye { power, sent } = goodbye;
                info!(
                    policy = %power.policy,
                    on_ac = ?power.on_ac,
                    held = power.held,
                    "the computer is going to sleep: saying goodbye to the server (FR-55 P4)"
                );
                match send_msg(&mut ws, &ClientMsg::AgentSleeping { power }).await {
                    Ok(()) => {
                        let _ = sent.send(());
                    }
                    Err(e) => warn!(%e, "the sleep goodbye did not go out (FR-55 P4)"),
                }
                peers.end_connection(ConnExit::Sleep).await;
                close_side(side, ConnExit::Sleep.label()).await;
                // #4690 — and every setup goes. A setup's deadline is a
                // monotonic `Instant`, which stops during a suspend on Linux and
                // macOS, so its time limit cannot be trusted across a sleep; and
                // the server's 30 s negotiating window has ended for all but the
                // shortest sleeps.
                setups.clear();
                close_all_tunnel_peers(tunnel_peers, ConnExit::Sleep).await;
                park_survived_quic_peers(
                    tunnel_quic_peers,
                    kept_quic_peers,
                    &cfg.tenant_id,
                    ConnExit::Sleep,
                )
                .await;
                close_control_socket(&mut ws).await;
                return Ok(());
            }
            due = keepalive.tick() => {
                // #3530 — how late this tick came: for at least that long the
                // loop read nothing, whatever the network did.
                let late = due.elapsed();
                pause.tick(late);
                let _stage = watchdog::enter(ctx.pump, "keepalive");
                // W4(a) — TUN-death self-heal. The overlay runtime EXITS when
                // its TUN dies (a contract the runtime tests pin), and before
                // this the only respawner was the NEXT control-WS reconnect
                // discovering the closed slot — a healthy WS + a dead TUN
                // meant silently no mesh, indefinitely. A closed event sender
                // IS the death signal and `maybe_start` IS the respawner
                // (fingerprint/slot logic included); the 25 s keepalive
                // cadence is the natural retry backoff. (The B1 RTT hook
                // stays bound to the old runtime until the next reconnect —
                // harmless: its weak upgrade fails and samples drop.)
                #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
                if overlay_evt_tx.as_ref().is_some_and(|t| t.is_closed()) {
                    warn!(
                        "overlay runtime exited mid-session (TUN death?) — respawning now \
                         instead of waiting for the next reconnect"
                    );
                    overlay_evt_tx = crate::overlay::maybe_start(
                        cfg,
                        ctx.token.clone(),
                        outbound_tx.clone(),
                        overlay_view_tx.clone(),
                        derp_ticket.slot(),
                        crate::ssh::SessionServices {
                            power_activity: Some(crate::power::shared_activity().clone()),
                            asker: crate::ssh::Asker::Here {
                                broker: consent_broker.clone(),
                                indicator: indicator.clone(),
                                companion: crate::companion::Companion::System,
                            },
                            activity: crate::ssh::ActivitySink::new(cfg, outbound_tx.clone()),
                        },
                    )
                    .await;
                }
                let wall_gap = skew_wall.elapsed().unwrap_or_default();
                let mono_gap = skew_mono.elapsed();
                skew_wall = std::time::SystemTime::now();
                skew_mono = std::time::Instant::now();
                if wall_gap > mono_gap + RESUME_SKEW_MIN {
                    warn!(
                        napped_s = (wall_gap - mono_gap).as_secs(),
                        "suspend/resume detected at keepalive — cycling the control WS"
                    );
                    peers.end_connection(ConnExit::ResumeFromSuspend).await;
                    close_side(side, ConnExit::ResumeFromSuspend.label()).await;
                    // #4690 — and every setup goes. A setup's deadline is a
                    // monotonic `Instant`, which stopped during the suspend, so
                    // its time limit cannot be trusted now; and the server's 30 s
                    // negotiating window has ended for every session but one
                    // whose consent came in the nap's last 30 s.
                    setups.clear();
                    close_all_tunnel_peers(tunnel_peers, ConnExit::ResumeFromSuspend).await;
                    park_survived_quic_peers(
                        tunnel_quic_peers,
                        kept_quic_peers,
                        &cfg.tenant_id,
                        ConnExit::ResumeFromSuspend,
                    )
                    .await;
                    return Err(ConnectError::Transient(anyhow::Error::new(AgentDidNotRun(
                        format!(
                            "resume-from-suspend (napped ~{} s)",
                            (wall_gap - mono_gap).as_secs()
                        ),
                    ))));
                }
                if last_rx.elapsed() > WS_RX_DEADLINE {
                    let silent = last_rx.elapsed();
                    // #3530 — after a freeze the silence is the agent's own,
                    // and blaming a middlebox sends whoever reads it hunting
                    // for a TLS-inspecting proxy that is not there.
                    let paused =
                        tunnel_core::frozen::did_not_run_for(silent, late, WS_QUIET_WHILE_RUNNING);
                    match paused {
                        Some(paused) => warn!(
                            silent_s = silent.as_secs(),
                            paused_s = paused.as_secs(),
                            "no inbound WS frames within the RX deadline, but this agent did not \
                             run for ~{} s of it (frozen or suspended): the silence is its own, \
                             not the network's; reconnecting",
                            paused.as_secs()
                        ),
                        None => warn!(
                            silent_s = silent.as_secs(),
                            "no inbound WS frames within the RX deadline — half-open socket \
                             (middlebox still ACKs our pings); reconnecting"
                        ),
                    }
                    // FR-138 P2a-2 (M2) — Windows' monotonic clock counts a
                    // sleep, so a resume from suspend lands here, not in the
                    // wall-clock check above: a pause that long ends the
                    // connection as the resume it is.
                    peers.end_connection(ConnExit::after_rx_deadline(paused)).await;
                    if ConnExit::after_rx_deadline(paused) == ConnExit::ResumeFromSuspend {
                        close_side(side, ConnExit::ResumeFromSuspend.label()).await;
                        // #4690 — and every setup goes, as at the wall-clock
                        // check. After a pause this long (`RESUME_SKEW_MIN`), a
                        // setup's monotonic deadline cannot be trusted where it
                        // stops during a suspend (Linux and macOS), and the
                        // server's 30 s negotiating window has ended for every
                        // session but one whose consent came in the pause's
                        // last 30 s.
                        setups.clear();
                    }
                    close_all_tunnel_peers(tunnel_peers, ConnExit::after_rx_deadline(paused))
                        .await;
                    park_survived_quic_peers(
                        tunnel_quic_peers,
                        kept_quic_peers,
                        &cfg.tenant_id,
                        ConnExit::after_rx_deadline(paused),
                    )
                    .await;
                    let why = format!("ws rx deadline: no inbound frames for {} s", silent.as_secs());
                    return Err(ConnectError::Transient(match paused {
                        Some(paused) => anyhow::Error::new(AgentDidNotRun(format!(
                            "{why}: this agent did not run for ~{} s of it (frozen or suspended)",
                            paused.as_secs()
                        ))),
                        None => anyhow::anyhow!(why),
                    }));
                }
                // netstate PR-2 — the net-change probe verdict. Answered =
                // its pong cleared `outstanding_ping`, or ANY frame arrived
                // after the probe went out (both prove the socket survived
                // the transition). Unanswered for
                // `WS_NETCHANGE_PROBE_STRIKES` windows of
                // `WS_NETCHANGE_PROBE_DEADLINE` (2 × 10 s) = cycle: the
                // network moved under the socket, and every second of blind
                // trust stalls the whole grants/netmap plane behind a dead
                // WS. One window is no verdict: a throttled corporate path
                // answers in 6-15 s (the deadline's own comment).
                if let Some((probed, misses)) = netchange_probe {
                    if probe_answered(outstanding_ping, last_rx, probed) {
                        netchange_probe = None;
                    } else if probed.elapsed() >= WS_NETCHANGE_PROBE_DEADLINE {
                        let misses = misses + 1;
                        if misses >= WS_NETCHANGE_PROBE_STRIKES {
                            warn!(
                                unanswered_s = probed.elapsed().as_secs(),
                                misses,
                                "control WS unresponsive after a MAJOR network change — cycling now"
                            );
                            peers.end_connection(ConnExit::NetChangeProbe).await;
                            close_all_tunnel_peers(tunnel_peers, ConnExit::NetChangeProbe)
                                .await;
                            park_survived_quic_peers(
                                tunnel_quic_peers,
                                kept_quic_peers,
                                &cfg.tenant_id,
                                ConnExit::NetChangeProbe,
                            )
                            .await;
                            return Err(ConnectError::Transient(anyhow::anyhow!(
                                "net-change probe: {} windows of {} s unanswered after a \
                                 Major network change",
                                misses,
                                WS_NETCHANGE_PROBE_DEADLINE.as_secs()
                            )));
                        }
                        // One more chance: a throttled-but-alive corp path
                        // legitimately answers slower than one window.
                        warn!(
                            unanswered_s = probed.elapsed().as_secs(),
                            "net-change probe window missed once — re-probing (2-strike rule)"
                        );
                        if let Err(e) =
                            send_frame(&mut ws, Message::Ping(ping_payload(ws_epoch).into())).await
                        {
                            warn!(%e, "net-change re-probe ping failed — reconnecting");
                            peers.end_connection(ConnExit::NetChangeReprobe).await;
                            close_all_tunnel_peers(tunnel_peers, ConnExit::NetChangeReprobe)
                                .await;
                            park_survived_quic_peers(
                                tunnel_quic_peers,
                                kept_quic_peers,
                                &cfg.tenant_id,
                                ConnExit::NetChangeReprobe,
                            )
                            .await;
                            return Err(ConnectError::Transient(e.context("net-change re-probe")));
                        }
                        netchange_probe = Some((std::time::Instant::now(), misses));
                        keepalive.reset_after(WS_NETCHANGE_PROBE_DEADLINE);
                    }
                }
                // Missing-pong strike: a ping still unanswered past the
                // degradation bound is the SAME verdict as a late pong,
                // available one zombie round-trip sooner (field: 41 s RTT
                // priced conviction at ~90 s when every verdict waited for
                // its pong to crawl back). A ping still WITHIN its window
                // rides — sending a replacement would reset its clock and
                // the deadline could never accrue under the accelerated
                // cadence.
                let send_fresh_ping = match outstanding_ping {
                    Some(sent) if sent.elapsed() >= WS_PONG_RTT_DEGRADED => {
                        slow_pongs += 1;
                        warn!(
                            unanswered_s = sent.elapsed().as_secs(),
                            strikes = slow_pongs,
                            "control WS keepalive ping unanswered past the degradation bound"
                        );
                        if slow_pongs >= WS_PONG_RTT_STRIKES {
                            if slowness_treadmill_holds(slowness_cycles, ws_epoch.elapsed()) {
                                warn!(
                                    unanswered_s = sent.elapsed().as_secs(),
                                    treadmill_cycles = *slowness_cycles,
                                    "control WS degraded but HELD — fresh connections re-throttled repeatedly, cycling is not improving the path; keeping the alive-but-slow WS (deadness still convicts via the rx deadline)"
                                );
                                slow_pongs = 0;
                            } else {
                                peers.end_connection(ConnExit::KeepaliveUnanswered).await;
                                close_all_tunnel_peers(
                                    tunnel_peers,
                                    ConnExit::KeepaliveUnanswered,
                                )
                                .await;
                                park_survived_quic_peers(
                                    tunnel_quic_peers,
                                    kept_quic_peers,
                                    &cfg.tenant_id,
                                    ConnExit::KeepaliveUnanswered,
                                )
                                .await;
                                return Err(ConnectError::Transient(anyhow::anyhow!(
                                    "control WS degraded: keepalive ping unanswered for {} s \
                                     ({} strikes) — cycling to a fresh connection",
                                    sent.elapsed().as_secs(),
                                    slow_pongs
                                )));
                            }
                        }
                        true
                    }
                    Some(_) => false, // in flight and inside its window
                    None => true,
                };
                if send_fresh_ping {
                    if let Err(e) =
                        send_frame(&mut ws, Message::Ping(ping_payload(ws_epoch).into())).await
                    {
                        warn!(%e, "keepalive ping failed — will reconnect");
                        peers.end_connection(ConnExit::KeepaliveSendFailed).await;
                        close_all_tunnel_peers(tunnel_peers, ConnExit::KeepaliveSendFailed)
                            .await;
                        park_survived_quic_peers(
                            tunnel_quic_peers,
                            kept_quic_peers,
                            &cfg.tenant_id,
                            ConnExit::KeepaliveSendFailed,
                        )
                        .await;
                        return Err(ConnectError::Transient(e.context("ws ping")));
                    }
                    outstanding_ping = Some(std::time::Instant::now());
                }
                if slow_pongs > 0 {
                    // One strike in: check again quickly instead of waiting
                    // out the full keepalive interval (only the CADENCE
                    // accelerates; each ping keeps its full window).
                    keepalive.reset_after(WS_PING_RETRY_ACCEL);
                } else if netchange_probe.is_some() {
                    // A probe is out: pull the next tick to its deadline.
                    keepalive.reset_after(WS_NETCHANGE_PROBE_DEADLINE);
                }
                // Liveness: a successful keepalive proves the WS pump
                // is healthy even during long quiet periods between
                // sessions. Without this tick the watchdog would flag
                // a stall after 90 s of no inbound traffic.
                watchdog::tick(ctx.pump);
            }
            summary = next_major_netchange(&mut net_rx) => {
                let _stage = watchdog::enter(ctx.pump, "netchange");
                // New network = new throttle regime — the slowness treadmill
                // re-earns its hold verdict from scratch.
                *slowness_cycles = 0;
                // netstate PR-2 — the network materially moved. Probe the
                // WS immediately (one ping now, its verdict at the pulled-
                // forward keepalive ticks, two windows of
                // `WS_NETCHANGE_PROBE_DEADLINE`) instead of trusting a
                // socket the transition may have killed for another
                // 45-90 s. A probe already in flight rides — its verdict
                // covers this change.
                if netchange_probe.is_none() {
                    info!(change = %summary, "MAJOR network change — probing the control WS now");
                    // FR-22 P5a — this ping's stamp tells its pong from the
                    // pong of a keepalive sent before the change.
                    let probe_ping = ping_stamp(ws_epoch);
                    if let Err(e) =
                        send_frame(&mut ws, Message::Ping(stamped_ping(probe_ping).into())).await
                    {
                        warn!(%e, "net-change probe ping failed — reconnecting");
                        peers.end_connection(ConnExit::NetChangePingFailed).await;
                        close_all_tunnel_peers(tunnel_peers, ConnExit::NetChangePingFailed)
                            .await;
                        park_survived_quic_peers(
                            tunnel_quic_peers,
                            kept_quic_peers,
                            &cfg.tenant_id,
                            ConnExit::NetChangePingFailed,
                        )
                        .await;
                        return Err(ConnectError::Transient(e.context("net-change probe ping")));
                    }
                    if outstanding_ping.is_none() {
                        outstanding_ping = Some(std::time::Instant::now());
                    }
                    netchange_probe = Some((std::time::Instant::now(), 0));
                    keepalive.reset_after(WS_NETCHANGE_PROBE_DEADLINE);
                    // FR-22 Part 5 — and where the device's key and this
                    // connection's server both say so, a replacement is
                    // dialled beside it and timed against the old socket's
                    // answer. At `shadow` it is closed unused. At `act` it is
                    // kept, and offered below if this socket is still silent
                    // at the rule's moment. Nothing here waits on it, and the
                    // verdict at the ticks is today's, unchanged.
                    ctx.handover.probe(
                        remote_cfg.control_ws_handover(),
                        peers.window_open(),
                        probe_ping,
                        &ctx.label,
                        |budget, keep| {
                            let token = ctx.token.get();
                            let replacement = control_dial(&cfg.ws_url(), &cfg.tenant_id, &token);
                            crate::handover::dial_replacement(replacement, token, budget, keep)
                        },
                    );
                }
            }
            // FR-22 P5b — the race this connection's probe started offers its
            // replacement: its upgrade answered, and this socket has said
            // nothing since the probe, for at least 2 s and twice the dial.
            // The loop listens only while a race may hand over.
            offer = ctx.handover.offered(), if ctx.handover.may_offer() => {
                let _stage = watchdog::enter(ctx.pump, "handover");
                // One more look at this socket. A frame it has ready is its
                // answer, and is kept for the arm that reads the socket. A
                // socket that has ended, failed or is closing is no answer:
                // the replacement is what this device has.
                let ready = last_look(&mut ws);
                let answered = answers(&ready)
                    || netchange_probe
                        .is_none_or(|(probed, _)| probe_answered(outstanding_ping, last_rx, probed));
                let why = if answered {
                    Some("answered")
                } else if !peers.window_open() {
                    Some("no_window")
                } else if offer.socket().token() != ctx.token.get() {
                    Some("token")
                } else {
                    None
                };
                if let Some(why) = why {
                    debug!(why, "control socket hand-over: the replacement is not taken");
                    ctx.handover.declined(offer, why);
                    looked = ready;
                    continue;
                }
                info!(
                    org = %ctx.label,
                    silent_ms = netchange_probe.map(|(probed, _)| probed.elapsed().as_millis() as u64),
                    // Whether the last look found this socket ending.
                    ending = ready.is_some(),
                    "control socket hand-over: this socket is silent since the network changed \
                     and its replacement is ready, so the next connection starts on that one \
                     (FR-22 P5b)"
                );
                // The take first: from here this socket is only read, for an
                // answer that comes after all. No close is said on it, and
                // the hello on the replacement is the next connection's, so
                // the server replaces this connection and detaches nothing.
                let next = ctx.handover.took(offer, ws);
                peers.end_connection(ConnExit::Handover).await;
                close_all_tunnel_peers(tunnel_peers, ConnExit::Handover).await;
                park_survived_quic_peers(
                    tunnel_quic_peers,
                    kept_quic_peers,
                    &cfg.tenant_id,
                    ConnExit::Handover,
                )
                .await;
                return Err(ConnectError::HandedOver(Box::new(next)));
            }
            // #3439 — the answer in force moved: the probe's first answer, which
            // replaces the interim one this connection may have said hello with,
            // or a later try's (#3280). The heartbeat announces it now, not within
            // its 30 s, and a session asked for before the first answer is handled
            // now, as if it had arrived now.
            Ok(()) = caps_news.changed() => {
                let _stage = watchdog::enter(ctx.pump, "caps.news");
                heartbeat.reset_immediately();
                if crate::encode::caps::answered() && !held.is_empty() {
                    for request in held.release(std::time::Instant::now()) {
                        handle_server_msg(
                            ctx,
                            &cfg.tenant_id,
                            &mut ws,
                            request,
                            peers,
                            setups,
                            tunnel_peers,
                            tunnel_quic_peers,
                            kept_quic_peers,
                            &outbound_tx,
                            tunnel_reap_tx,
                            &mut pending_quic_setups,
                            quic_setup_tx,
                            idle_tx,
                            encoder_preference,
                            &indicator,
                            &consent_broker,
                            &cfg.forward_acl,
                            &relay_regions_slot,
                            &mut derp_ticket,
                            cfg,
                            remote_cfg,
                            delegate.as_ref(),
                            // Held off our own control WS: its replies belong here.
                            None,
                            carrier_ready_tx,
                        )
                        .await?;
                    }
                }
                watchdog::tick(ctx.pump);
            }
            // FR-155 P3-3 — a key order kept until the host's live work ends. Each
            // look hands it to the same arm as an order that arrives now: once no
            // live work is left it runs on FR-40's path, in FR-40's order, and
            // while some is it stays kept. Only on a loop whose key orders can wait.
            _ = key_order_look.tick(), if ctx.key_orders.active() => {
                let _stage = watchdog::enter(ctx.pump, "key_order.look");
                if let Some(request_id) = ctx.key_orders.kept() {
                    handle_server_msg(
                        ctx,
                        &cfg.tenant_id,
                        &mut ws,
                        ServerMsg::KeyRotate { request_id },
                        peers,
                        setups,
                        tunnel_peers,
                        tunnel_quic_peers,
                        kept_quic_peers,
                        &outbound_tx,
                        tunnel_reap_tx,
                        &mut pending_quic_setups,
                        quic_setup_tx,
                        idle_tx,
                        encoder_preference,
                        &indicator,
                        &consent_broker,
                        &cfg.forward_acl,
                        &relay_regions_slot,
                        &mut derp_ticket,
                        cfg,
                        remote_cfg,
                        delegate.as_ref(),
                        // Delivered on our own control WS: its replies belong here.
                        None,
                        carrier_ready_tx,
                    )
                    .await?;
                }
                watchdog::tick(ctx.pump);
            }
            // FR-155 P3b (W14) — a key order kept while another run held the one-row
            // lock: each retry hands it to the same arm as an order that arrives now,
            // which carries it out once the lock is free and keeps it while it is not.
            _ = write_kept_retry.tick(), if ctx.write_kept.kept().is_some() => {
                let _stage = watchdog::enter(ctx.pump, "key_order.write_kept");
                if let Some(request_id) = ctx.write_kept.kept() {
                    handle_server_msg(
                        ctx,
                        &cfg.tenant_id,
                        &mut ws,
                        ServerMsg::KeyRotate { request_id },
                        peers,
                        setups,
                        tunnel_peers,
                        tunnel_quic_peers,
                        kept_quic_peers,
                        &outbound_tx,
                        tunnel_reap_tx,
                        &mut pending_quic_setups,
                        quic_setup_tx,
                        idle_tx,
                        encoder_preference,
                        &indicator,
                        &consent_broker,
                        &cfg.forward_acl,
                        &relay_regions_slot,
                        &mut derp_ticket,
                        cfg,
                        remote_cfg,
                        delegate.as_ref(),
                        // Delivered on our own control WS: its replies belong here.
                        None,
                        carrier_ready_tx,
                    )
                    .await?;
                }
                watchdog::tick(ctx.pump);
            }
            // #3992 — the attached worker said a word after the hello: its caps,
            // the person's floor, or its leaving. FR-157 P1 — or the
            // screen-worker word moved: the channel attached or ended, or the
            // supervisor decided anew. The heartbeat announces it now, not
            // within its 30 s. The beat decides what is sent, so a word that
            // changes nothing the row says costs no caps. Never on a loop that
            // does not hold the host.
            Ok(()) = next_worker_news(&mut worker_news) => {
                let _stage = watchdog::enter(ctx.pump, "worker.news");
                debug!("the worker said a word after the hello; the heartbeat announces it now");
                heartbeat.reset_immediately();
                watchdog::tick(ctx.pump);
            }
            // FR-155 P3-2 — step 2 of the re-key: once the loop's entry may ask
            // and the one-row lock is free, this connection ends as at a lost
            // path, and the look before the next one asks. This socket is
            // closed before the request. Live work counts what this loop's
            // table holds (FR-155 P3-3, R1).
            () = &mut rekey_poll, if ctx.rekey.active() => {
                let _stage = watchdog::enter(ctx.pump, "rekey");
                if ctx.rekey.reconnect_due(peers.len()).await {
                    info!(
                        org = %ctx.label,
                        "re-key: ending this connection; the look before the next one asks for new credentials (FR-155 P3-2)"
                    );
                    peers.end_connection(ConnExit::Rekey).await;
                    close_all_tunnel_peers(tunnel_peers, ConnExit::Rekey).await;
                    park_survived_quic_peers(
                        tunnel_quic_peers,
                        kept_quic_peers,
                        &cfg.tenant_id,
                        ConnExit::Rekey,
                    )
                    .await;
                    close_control_socket(&mut ws).await;
                    return Err(ConnectError::Rekey);
                }
                rekey_poll
                    .as_mut()
                    .reset(tokio::time::Instant::now() + ctx.rekey.poll_every());
                watchdog::tick(ctx.pump);
            }
            _ = heartbeat.tick() => {
                let _stage = watchdog::enter(ctx.pump, "heartbeat");
                // #4690 — a setup whose offer did not come in time, or whose
                // session no peer holds any more, goes.
                setups.sweep(std::time::Instant::now(), |s| session_held(peers, side, s));
                // #2551 — the first named stall froze in this arm, so each
                // step of it is a stage of its own.
                watchdog::stage(ctx.pump, "heartbeat.flows");
                // Wave 3 — tunnel volume the server cannot see for itself
                // (the payload rides the P2P data channel). Cumulative for
                // each forward's life, so the server treats it like the
                // other byte counters: store per bucket, difference on read.
                let tunnel_bytes = tunnel_hub.flows_snapshot().iter().fold(
                    (0u64, 0u64),
                    |(rx, tx), f| {
                        (rx.saturating_add(f.bytes_in), tx.saturating_add(f.bytes_out))
                    },
                );
                // The borrow guards are dropped before the send await. No OS
                // read here: the host counters come from the sampler thread's
                // cache (#2551), so the view guard is held for a pure walk.
                watchdog::stage(ctx.pump, "heartbeat.sys");
                let sys = sys_sampler.sample(&overlay_view_tx.borrow(), tunnel_bytes);
                // NAT-traversal health. `None` only while the overlay runtime
                // hasn't published a gather yet — once it has, a measured 0 is
                // reported as 0, which is the value the server actually needs
                // (it means this node can't hole-punch at all).
                let srflx_count = overlay_view_tx
                    .borrow()
                    .srflx
                    .as_ref()
                    .map(|s| s.candidates.len().min(u8::MAX as usize) as u8);
                // C4 stage 2 — advertise the live warm allocation's relayed
                // address so the server holds it pair-less: a peer whose
                // pair to this node dies can dial it WITHOUT a coordination
                // round-trip through this (possibly captured) WS.
                let warm_relay = overlay_view_tx
                    .borrow()
                    .warm_relay
                    .as_ref()
                    .filter(|w| w.state == "live")
                    .and_then(|w| w.relayed.clone());
                // FR-43 P2c — announce capabilities only when they have
                // CHANGED since the hello or the last beat that carried them:
                // a worker that attaches after the hello, or leaves (the GUI
                // worker comes when someone logs in, often after the hello),
                // an owner's live switch, a new answer. #3992 — what
                // `Announcer::now` reads is compared whole, and only a changed
                // beat builds caps, with the builder the hello used.
                //
                // ⚠️ Sending them every beat would be ~200 bytes of nothing on
                // a frequent message. `None` means "no news", not "no caps".
                watchdog::stage(ctx.pump, "heartbeat.caps");
                let caps = announcer
                    .beat(&mut last_announced, delegate.as_ref())
                    .map(|c| {
                        info!(
                            permissions = ?c.permissions,
                            record = ?c.record,
                            apps = ?c.apps,
                            audio = ?c.audio,
                            desktop = ?c.desktop,
                            // FR-157 P1 — the screen-worker word it carries.
                            gui_worker = ?c.gui_worker,
                            video_cells = c.video_cells.len(),
                            last_install = c.last_install.as_ref().map_or("-", |w| w.status.as_str()),
                            crash_health = c.crash_health.as_ref().map_or("-", |w| w.state.as_str()),
                            "announcing changed capabilities on the heartbeat (FR-43 P2c)"
                        );
                        Box::new(c)
                    });
                let hb = ClientMsg::AgentHeartbeat {
                    // #2551 — no block until the sampler's first read lands.
                    rss_mb: sys.as_ref().map_or(0, |s| s.rss_mb),
                    cpu_pct: sys.as_ref().map_or(0.0, |s| s.cpu_pct),
                    active_sessions: peers.len().min(u8::MAX as usize) as u8,
                    sys,
                    srflx_count,
                    warm_relay,
                    // FR-27 — cached for 10 min inside, so this is a map lookup
                    // on all but one heartbeat in twenty.
                    companion_version: crate::companion::installed_version(),
                    caps,
                    // FR-92 P5b — where keep busy runs, for the device list.
                    keep_busy: crate::keep_busy::brief(),
                    // FR-55 P4 — the power keeper's posture, for the same.
                    power: crate::power::brief(),
                };
                watchdog::stage(ctx.pump, "heartbeat.send");
                // #3530 — read before the send, which can wedge for
                // `WS_SEND_TIMEOUT`: the lateness is the loop's, not the send's.
                let (silent, since_keepalive) = (last_rx.elapsed(), skew_mono.elapsed());
                if let Err(e) = send_msg(&mut ws, &hb).await {
                    warn!(%e, "heartbeat send failed — will reconnect");
                    peers.end_connection(ConnExit::HeartbeatSendFailed).await;
                    close_all_tunnel_peers(tunnel_peers, ConnExit::HeartbeatSendFailed).await;
                    park_survived_quic_peers(
                        tunnel_quic_peers,
                        kept_quic_peers,
                        &cfg.tenant_id,
                        ConnExit::HeartbeatSendFailed,
                    )
                    .await;
                    return Err(ConnectError::Transient(session_ended(
                        "heartbeat send",
                        e,
                        silent,
                        since_keepalive,
                        pause,
                    )));
                }
                // Wave 2 — one `rc:session.stats` per LIVE session, on the
                // heartbeat's own 30 s tick (no extra timer, and it stops
                // by construction when the session map empties). The
                // server folds these into `remote_sessions.stats`, which
                // recorded zeros for every session before this.
                for (session_id, peer) in peers.iter() {
                    // FR-102 P9d — one helper, shared with the carrier-ready
                    // arm, and it queues on EACH PEER'S OWN sender (the FR-43
                    // seam), never on this loop's WS: a delegated session's
                    // sample must reach the server under the daemon's
                    // identity, the one its row carries. Peers may therefore
                    // hold different senders, so one peer's full or closed
                    // queue — or its telemetry timing out — skips that peer
                    // and never stops the others.
                    watchdog::stage(ctx.pump, "heartbeat.stats");
                    send_one_session_stats(*session_id, peer, ctx.pump).await;
                }
                // FR-138 P2b (B7) — and the delegated table's, each on its link.
                if let Some(s) = side.as_ref() {
                    for (session_id, peer) in s.table.iter() {
                        watchdog::stage(ctx.pump, "heartbeat.stats");
                        send_one_session_stats(*session_id, peer, ctx.pump).await;
                    }
                }
                watchdog::tick(ctx.pump);
            }
            Some(mut outbound_msg) = outbound_rx.recv() => {
                let _stage = watchdog::enter(ctx.pump, "outbound");
                // FR-52 P4 — the choke point for answers this process did not
                // build itself: a GUI worker's (FR-43), relayed up by the
                // delegation host. An external session's answer is sealed
                // here; one that cannot be sealed is replaced by the
                // session's end — never sent bare.
                if !crate::extauth::seal_outbound(remote_cfg, &mut outbound_msg)
                    && let ClientMsg::SdpAnswer { session_id, .. } = outbound_msg
                {
                    crate::extauth::end_session(remote_cfg, session_id);
                    outbound_msg = ClientMsg::Terminate {
                        session_id,
                        reason: EndReason::AgentHangup,
                        limit: None,
                    };
                }
                // FR-100 P1b — and an in-org answer is signed here, with the
                // device key the worker never holds, against the offer the
                // daemon noted before delegating it. Whatever the worker put
                // in `peer_auth` is replaced. (A Terminate passes untouched.)
                crate::peer_auth::sign_outbound(
                    remote_cfg.peer_auth_offers(),
                    remote_cfg.config_path(),
                    &cfg.tenant_id,
                    &cfg.agent_id,
                    remote_cfg.peer_auth_policy(),
                    &mut outbound_msg,
                );
                if let Err(e) = send_msg(&mut ws, &outbound_msg).await {
                    // A failed control-WS write means the connection is
                    // done — warn-and-continue only deferred the cycle to
                    // the RX deadline (~80 s of dead air), and a WEDGED
                    // send never surfaces on the read side at all. Same
                    // teardown as every other fatal arm.
                    warn!(%e, "failed to flush peer-originated message — will reconnect");
                    peers.end_connection(ConnExit::OutboundFlushFailed).await;
                    close_all_tunnel_peers(tunnel_peers, ConnExit::OutboundFlushFailed).await;
                    park_survived_quic_peers(
                        tunnel_quic_peers,
                        kept_quic_peers,
                        &cfg.tenant_id,
                        ConnExit::OutboundFlushFailed,
                    )
                    .await;
                    return Err(ConnectError::Transient(e.context("outbound flush")));
                }
                watchdog::tick(ctx.pump);
            }
            Some(sid) = carrier_ready_rx.recv() => {
                let _stage = watchdog::enter(ctx.pump, "carrier_ready");
                // FR-102 P9d — the carrier observation for a LIVE session just
                // landed (`session_carrier::observe` recorded it and
                // signalled; FR-148 AC33: or the viewer's report reconciled
                // it). Send ONE `rc:session.stats` for it NOW, by the
                // SAME road the 30 s tick uses: this loop's `peers` to find
                // the peer, and the peer's OWN sender (the FR-43 seam) to
                // carry the sample — this loop's `outbound_tx`, which the arm
                // above flushes to the WS one hop later, or the delegation
                // channel for a delegated session, relayed by the daemon
                // under its own identity. So a session that ends before the
                // next tick still records its carrier. The 30 s tick is
                // unchanged and keeps re-sending it (the server's `$set` is
                // idempotent).
                //
                // A session already gone — ended between the signal and here —
                // is no longer in `peers`: nothing to send, which is exactly
                // the weak-handle property P9c kept. A full or closed sender
                // is logged by the shared helper, never fatal, and the next
                // tick retries.
                // FR-138 P2b (B7) — or the delegated table's.
                if let Some(peer) = peers
                    .get(&sid)
                    .or_else(|| side.as_ref().and_then(|s| s.table.get(&sid)))
                {
                    send_one_session_stats(sid, peer, ctx.pump).await;
                }
                watchdog::tick(ctx.pump);
            }
            Some((session_hex, allow)) = consent_rx.recv() => {
                let _stage = watchdog::enter(ctx.pump, "consent");
                // FR-149 P1 (D3) — a one-row Mac's screen worker shows the
                // root daemon's questions on its panel too. A click on one its
                // own broker is not asking takes the person's app's road to
                // the root half, whose person socket asks the seat again
                // before its broker takes it: on a task, since that answer can
                // take `DECIDE_WITHIN`, and this loop reads on. A click the
                // root half did not take is said to the root daemon, whose
                // question then goes to the app (`panel_answered`).
                if let Some(road) = crate::consent_relay::panel_road(&consent_broker, &session_hex) {
                    let (broker, ind) = (consent_broker.clone(), indicator.clone());
                    tokio::spawn(async move {
                        let recorded = crate::consent_relay::panel_answered(
                            &broker,
                            Some(&*road),
                            &session_hex,
                            allow,
                            |state| crate::indicator::session_panel::tell_the_root(&session_hex, state),
                        )
                        .await;
                        info!(
                            session = %session_hex, allow, recorded, road = "root_half",
                            "native consent panel decision"
                        );
                        // Down either way, as below: a refusal is logged by
                        // `panel_clicked`, and its panel does not stay up.
                        ind.hide_prompt(&session_hex);
                    });
                } else {
                    // FR-27 — an Approve/Deny from the NATIVE panel. Routed
                    // through the broker, not applied here, so it passes the
                    // same live-prompt gate as a LocalAPI or CLI decision: an
                    // answer only counts for a question the broker is actively
                    // asking, which is what makes pre-approval
                    // unrepresentable.
                    let recorded = consent_broker.record_decision(&session_hex, allow);
                    info!(
                        session = %session_hex, allow, recorded,
                        "native consent panel decision"
                    );
                    // Take the panel down either way. If the broker refused
                    // it, the prompt it belonged to is already over, and a
                    // panel left on screen for a resolved session is its own
                    // bug.
                    indicator.hide_prompt(&session_hex);
                }
                watchdog::tick(ctx.pump);
            }
            // FR-138 — what the last connection kept waits for its claim here:
            // a deadline, a kept peer's own end, a net change's close.
            event = peers.next_event() => {
                let _stage = watchdog::enter(ctx.pump, "kept_sessions");
                peers.serve(event).await;
                crate::gpu_clock::on_sessions_changed(peers.len());
                watchdog::tick(ctx.pump);
            }
            // FR-138 P2b (B4) — the daemon's orders about the delegated
            // sessions it will claim, and their table's events.
            event = next_side(side) => {
                let _stage = watchdog::enter(ctx.pump, "delegated_sessions");
                serve_side(side, event).await;
                watchdog::tick(ctx.pump);
            }
            Some((sid, end)) = device_end(kill_rx, idle_rx) => {
                let _stage = watchdog::enter(ctx.pump, "device_end");
                // FR-138 P2b (B7) — a session of the worker's delegated table:
                // its end, and the audit's last sample before it, go up the
                // channel through that table, which never waits (F3). The road
                // comes from the table, never from the peer's sender, which is
                // its link's. #4010 — logged as every device end is.
                if let Some(s) = side.as_mut()
                    && s.table.holds(&sid)
                {
                    end_delegated_by_device(&mut s.table, sid, end, true).await;
                    setups.end(&sid);
                    crate::extauth::end_session(remote_cfg, sid);
                    watchdog::tick(ctx.pump);
                    continue;
                }
                // #3245 — a pump with no encoder asks through the kill channel too,
                // and its end says something else. FR-138 P2a-2 (L10): a kept
                // session's pump too.
                let no_video = peers.no_video(&sid);
                let end = if no_video { DeviceEnd::NoVideo } else { end };
                // FR-101 P4b-2 — a hand-back from an idle watcher races the
                // session's own end; one this connection no longer holds has
                // nothing left to end (a disconnect closed every peer).
                if end == DeviceEnd::Idle && !peers.holds(&sid) {
                    debug!(session_id = %sid, "idle limit reached for a session no longer held — nothing to end");
                    continue;
                }
                // The person at the device ended the session, and the line
                // names what asked (`rc_sessions::Via`, #4001). Or
                // (P4b-2) the session sat idle past its limit: the same end,
                // said the same way, under its own reason.
                //
                // FR-27 P10 — SAY it first, then close. The hub forwards the
                // Terminate to the controller before it echoes it back here
                // (the echo handler is idempotent), so the viewer learns that
                // the person at the device ended the session BEFORE its peer
                // dies, closes as such, and does not reconnect on its own.
                // Closing first made the browser read a plain drop and come
                // back within 3 s, hanging the old session up itself — which
                // is why the audit used to say `controller_hangup` (the P10
                // field log). The peer closes after a short grace, in a task
                // of its own, so this loop is never held.
                log_device_end(sid, end);
                // FR-138 — a session the last connection kept, its claim not
                // answered yet: it ends as in a gap, and its end goes out here.
                if peers.end_kept_by_device(sid, end.terminate(sid), end.label(), host_disconnect_grace()) {
                    setups.end(&sid);
                    crate::gpu_clock::on_sessions_changed(peers.len());
                    watchdog::tick(ctx.pump);
                    continue;
                }
                // FR-85 P3b-3 — the person at the device sent the controller
                // away: a recording of this session STOPS now, rather than
                // wait for the controller to come back (a drop does wait). An
                // idle end is final in the same way: the viewer does not
                // reconnect from it.
                #[cfg(feature = "recording")]
                crate::recording::remote::host_ended(sid);
                // Control ends at the click, not after the grace: no input,
                // clipboard, files or frames from here on, while the bare
                // connection waits for the viewer to hear why.
                let peer = peers.take(&sid, "device_end");
                // A delegated session (a supervised Mac) speaks through the
                // daemon's WS, the way its answer and its ICE did. A worker's
                // own session speaks on its own: from the daemon the hub
                // answers `not a party`, ends nothing and tells no viewer.
                // Everywhere else there is no delegation channel at all.
                let delegated = crate::delegate::delegation_for_session(
                    delegated_out.as_ref(),
                    peer.as_ref().map(AgentPeer::outbound),
                );
                if let Some(peer) = &peer {
                    peer.stop_serving();
                    // FR-101 P3 — the audit's last sample, while the server
                    // still holds the session live (the terminate follows).
                    //
                    // ⚠️ Deliberately NOT the per-peer road the live samples
                    // take (`send_one_session_stats`, FR-102 P9d): this one
                    // must land BEFORE the terminate directly below it, and
                    // the server drops a sample once `ended_at` is set — on
                    // the peer's queue, the direct terminate write would
                    // overtake it.
                    if let Some(stats) = final_session_stats(sid, peer).await
                        && let Err(e) = reply_for_session(&mut ws, delegated, &stats).await
                    {
                        debug!(session_id = %sid, %e, "final session stats send failed");
                    }
                }
                let said = end.terminate(sid);
                let grace = match reply_for_session(&mut ws, delegated, &said).await {
                    Ok(()) => host_disconnect_grace(),
                    Err(e) => {
                        warn!(
                            session_id = %sid, %e, reason = end.label(),
                            "host disconnect: could not tell the server — closing the peer now"
                        );
                        Duration::ZERO
                    }
                };
                // The FR-27 field logs key on the host-disconnect line as it
                // reads; the others name their reason.
                let grace_ms = grace.as_millis() as u64;
                match end {
                    DeviceEnd::HostDisconnect(_) => info!(
                        session_id = %sid,
                        reason = end.label(),
                        grace_ms,
                        "host disconnect: told the server; the peer closes after the grace"
                    ),
                    DeviceEnd::Idle | DeviceEnd::NoVideo => info!(
                        session_id = %sid,
                        reason = end.label(),
                        grace_ms,
                        "device end: told the server; the peer closes after the grace"
                    ),
                }
                if let Some(peer) = peer {
                    let label = end.label();
                    tokio::spawn(async move {
                        tokio::time::sleep(grace).await;
                        close_within_budget(peer.close(), sid, label).await;
                    });
                }
                crate::gpu_clock::on_sessions_changed(peers.len());
                setups.end(&sid);
                crate::extauth::end_session(remote_cfg, sid);
                indicator.hide_session(sid.to_hex());
                watchdog::tick(ctx.pump);
            }
            Some(reap) = tunnel_reap_rx.recv() => {
                let _stage = watchdog::enter(ctx.pump, "tunnel_reap");
                // #1754 — a tunnel peer reports its client gone (a pool DC
                // closed, the peer connection Failed, the QUIC connection
                // ended). Until now only `rc:tunnel.terminate` and the WS
                // ending removed a peer, so a client that never sent its
                // terminate left its sockets in these maps for the life of
                // the connection.
                //
                // Both maps at once: a session is on exactly one data plane,
                // and the helper says which. A report for a session neither
                // map holds is the ordinary case, not an error — a peer
                // closed by the terminate arm reports its OWN close (the
                // DCs' EOF, then `Closed`), and a parked QUIC peer's report
                // can arrive after the reclaim already ended it.
                let sid = reap.session_id;
                // FR-158 P3a — a claim still waiting for its answer leaves
                // the kept table with its peer. A kept deadline's report for
                // a claim settled, ended or replaced meanwhile is stale.
                if !kept_quic_peers.reaped(
                    sid,
                    reap.signal == crate::tunnel::reap::ReapSignal::KeptDeadline,
                    tunnel_quic_peers,
                ) {
                    debug!(session_id = %sid, signal = %reap.signal, "tunnel reap: a kept deadline for a session no longer kept (FR-158)");
                    continue;
                }
                let Some(held) = take_reaped_tunnel_peer(sid, tunnel_peers, tunnel_quic_peers) else {
                    debug!(session_id = %sid, signal = %reap.signal, "tunnel reap for a session no map holds — already gone");
                    continue;
                };
                info!(
                    session_id = %sid,
                    signal = %reap.signal,
                    transport = held.transport(),
                    "tunnel peer's client is gone — reaping the session (#1754)"
                );
                match held {
                    ReapedTunnelPeer::WebRtc(peer) => {
                        // Same bound as every other close site: a webrtc
                        // close on a captured network must not stall this
                        // loop into the watchdog.
                        close_within_budget(peer.close(), sid, "tunnel_remote_gone").await;
                    }
                    ReapedTunnelPeer::Quic(peer) => reap_quic_peer(&cfg.tenant_id, sid, &peer),
                }
                // Tell the server, which relays it to the client if one is
                // somehow still registered (the server does not clean the
                // session up on our word — the client's own terminate does
                // that, and its echo back to us finds an empty map).
                let _ = send_msg(
                    &mut ws,
                    &ClientMsg::TunnelTerminate {
                        session_id: sid,
                        reason: CloseReason::IoError,
                    },
                )
                .await;
                watchdog::tick(ctx.pump);
            }
            Some(outcome) = quic_setup_rx.recv() => {
                let _stage = watchdog::enter(ctx.pump, "quic_setup");
                // #1761 — a TURN-relayed QUIC setup finished on its task.
                // `settle` decides against this connection's in-flight
                // entries: the attempt still held and not cancelled is
                // inserted; a cancelled or late one (a terminate arrived
                // meanwhile, or the setup outlived the connection that
                // started it) has been closed inside `settle` — never
                // inserted, never merely dropped (#1754). The candidates
                // that arrived while the peer was being built are
                // permitted BEFORE the ready goes out, so the client's
                // opening Initials meet their TURN permission.
                let sid = outcome.session_id;
                match pending_quic_setups.settle(outcome) {
                    Settled::Ready { peer, candidates } => {
                        crate::tunnel::quic_setup::permit_candidates(&peer, sid, &candidates).await;
                        let ready = ClientMsg::TunnelQuicReady {
                            session_id: sid,
                            cert_fingerprint: peer.cert_fingerprint().to_string(),
                            addrs: peer.addrs(),
                            derp_pubkey: None,
                        };
                        hold_tunnel_quic_peer(tunnel_quic_peers, sid, peer);
                        let _ = outbound_tx.send(ready).await;
                        info!(session_id = %sid, buffered_candidates = candidates.len(), "agent QUIC peer ready; rc:tunnel.quic.ready sent");
                    }
                    Settled::Failed(QuicSetupError::Allocate(e)) => {
                        warn!(session_id = %sid, %e, "tunnel quic: TURN allocate failed — no QUIC relay this session");
                    }
                    Settled::Failed(QuicSetupError::Setup(e)) => {
                        warn!(session_id = %sid, %e, "tunnel quic: AgentQuicPeer setup failed");
                    }
                    Settled::Closed { verdict, had_peer } => {
                        info!(session_id = %sid, ?verdict, had_peer, "tunnel quic: setup result not inserted — closed (#1761)");
                    }
                }
                watchdog::tick(ctx.pump);
            }
            // FR-43 P2b-2 — an rc message the root daemon delegated to us.
            //
            // It runs through the SAME `handle_server_msg` with the SAME
            // session state as our own sessions: the session ids come from the
            // daemon's device row and cannot collide with ours, and everything
            // downstream differs only in the sender the peer is built with.
            //
            // The argument list is duplicated from the `ws.next()` arm below
            // rather than hoisted, because hoisting it would mean restructuring
            // that arm's nested parse/intercept chain — a bigger change than
            // this feature. Divergence is a compile error, so the duplication
            // cannot rot silently.
            Some(inbound) = next_delegated(&mut delegated_in) => {
                let _stage = watchdog::enter(ctx.pump, "delegated");
                watchdog::tick(ctx.pump);
                let delegated_msg = match inbound {
                    // The parameters the daemon resolved, arriving ahead of the
                    // offer that reads them. Storing the SAME setup the
                    // `Request` arm would have means the `SdpOffer` handler
                    // needs no delegation-specific branch at all.
                    crate::delegate::WorkerInbound::Params(p) => {
                        match bson::oid::ObjectId::parse_str(&p.session_id) {
                            Ok(sid) => {
                                // FR-138 P2b (B2) — the daemon will claim this
                                // one: its messages go to the delegated table.
                                if let Some(s) = side.as_mut() {
                                    s.note_params(sid, p.keepable);
                                }
                                // FR-85 P1e-mac — the record context the daemon
                                // resolved. This worker is the half that records:
                                // it owns the peer, and its recorder runs as the
                                // person, in their GUI session. None from an older
                                // daemon (or an unparseable id): the channel then
                                // refuses `unavailable`, as before.
                                let record = p.record.and_then(|r| {
                                    Some(RecordMeta {
                                        controller_user_id: bson::oid::ObjectId::parse_str(
                                            &r.controller_user_id,
                                        )
                                        .ok()?,
                                        prompt_window: r.prompt_window_ms.map(Duration::from_millis),
                                    })
                                });
                                // #4690 — kept as the `Request` arm keeps its
                                // own, for the session's life: the offer this
                                // worker is handed reads it. The params carry no
                                // consent window, so it waits out the longest
                                // one a request is taken at its word for.
                                setups.store(
                                    sid,
                                    SessionSetup {
                                        codec: PendingCodec {
                                            chosen: p.codec,
                                            browser_caps: None,
                                        },
                                        transport: p.transport,
                                        chroma: p.chroma,
                                        chunk_framing: p.chunk_framing,
                                        audio: p.audio,
                                        permissions: p.permissions,
                                        meta: (
                                            p.controller_name,
                                            p.input_mode,
                                            p.asking_org,
                                            record,
                                            // #1882 — the daemon's overlay
                                            // decision, with its overlay blocks:
                                            // this worker runs no overlay to read
                                            // them from. An older daemon sends
                                            // none, which is the default — off.
                                            p.rc_overlay.unwrap_or_default(),
                                            // FR-101 P4b-2 — the idle limit is
                                            // this worker's to keep: it owns the
                                            // peer, the input and the screen. An
                                            // older daemon sends none.
                                            p.idle_secs,
                                            // FR-99 P3b — and so is the lock ask.
                                            p.lock_on_end,
                                            // FR-135 §7.1 — the daemon's legacy
                                            // entries, added to this worker's own
                                            // at the offer.
                                            p.media_legacy,
                                        ),
                                    },
                                    setup_wait(None),
                                    std::time::Instant::now(),
                                );
                                info!(session_id = %sid, "delegation: session params received");
                            }
                            Err(e) => {
                                warn!(%e, sid = %p.session_id, "delegation: unparseable session id");
                            }
                        }
                        continue;
                    }
                    crate::delegate::WorkerInbound::Msg(m) => *m,
                };
                info!(
                    kind = crate::delegate::server_msg_kind(&delegated_msg),
                    "delegation: serving a delegated rc message"
                );
                // FR-138 P2b (B2) — a session the daemon will claim is served
                // on the delegated table; everything else as today.
                let on_side = side.as_ref().is_some_and(|s| s.serves(&delegated_msg));
                let served_id = crate::delegate::server_session_id(&delegated_msg);
                let ended = matches!(delegated_msg, ServerMsg::Terminate { .. });
                let table: &mut SessionTable = match side.as_mut() {
                    Some(s) if on_side => &mut s.table,
                    _ => &mut *peers,
                };
                handle_server_msg(
                    ctx,
                    &cfg.tenant_id,
                    &mut ws,
                    delegated_msg,
                    table,
                    setups,
                    tunnel_peers,
                    tunnel_quic_peers,
                    kept_quic_peers,
                    &outbound_tx,
                    tunnel_reap_tx,
                    &mut pending_quic_setups,
                    quic_setup_tx,
                    idle_tx,
                    encoder_preference,
                    &indicator,
                    &consent_broker,
                    &cfg.forward_acl,
                    &relay_regions_slot,
                    &mut derp_ticket,
                    cfg,
                    remote_cfg,
                    delegate.as_ref(),
                    delegated_out.as_ref(),
                    carrier_ready_tx,
                )
                .await?;
                if on_side
                    && let Some(s) = side.as_mut()
                    && let Some(sid) = served_id
                {
                    s.served(sid, ended);
                }
            }
            maybe_msg = next_inbound(&mut ws, &mut looked) => match maybe_msg {
                Some(Ok(Message::Text(text))) => {
                    let _stage = watchdog::enter(ctx.pump, "ws.text");
                    last_rx = std::time::Instant::now();
                    ctx.handover.frame(None);
                    watchdog::tick(ctx.pump);
                    // FR-43 P3a — the stand-in sends none, so a text frame here
                    // is something else on its port. This process holds the
                    // person's capture grants, and it takes a session from the
                    // root's delegation channel alone.
                    if ctx.unenrolled {
                        warn!("a text frame on the stand-in control plane's socket; dropped");
                        continue;
                    }
                    match serde_json::from_str::<ServerMsg>(&text) {
                        Ok(parsed) => {
                            // #2551 — which message this arm is handling: the
                            // dispatch below awaits per message.
                            watchdog::stage(
                                ctx.pump,
                                format!("ws.text:{}", server_msg_tag(&text).unwrap_or("?")),
                            );
                            // Phase 3b: route `rc:overlay.*` to the node
                            // runtime; everything else falls through to the
                            // normal dispatch below.
                            #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
                            let parsed = match &overlay_evt_tx {
                                Some(tx) => match crate::overlay::intercept(tx, parsed, ctx.is_primary) {
                                    Some(p) => p,
                                    None => continue,
                                },
                                None => parsed,
                            };
                            // P3b-2 PR-C: route client-bound tunnel replies to
                            // this daemon's originated flows; everything else
                            // (incl. the target-side tunnel messages) falls
                            // through to `handle_server_msg` unchanged.
                            let parsed = match crate::tunnel::client_mgr::intercept_server_msg(
                                &tunnel_hub,
                                parsed,
                            ) {
                                Some(p) => p,
                                None => continue,
                            };
                            // #3439 — a session asked for before the probe's first
                            // answer waits for it (the `caps.news` arm hands it on),
                            // and one that ends meanwhile is forgotten.
                            if let ServerMsg::Terminate { session_id, .. } = &parsed {
                                held.forget(*session_id);
                            }
                            let parsed = if crate::encode::caps::answered() {
                                parsed
                            } else {
                                match held.hold(parsed, std::time::Instant::now()) {
                                    None => continue,
                                    Some(other) => other,
                                }
                            };
                            handle_server_msg(
                                ctx,
                                &cfg.tenant_id,
                                &mut ws,
                                parsed,
                                peers,
                                setups,
                                tunnel_peers,
                                tunnel_quic_peers,
                                kept_quic_peers,
                                &outbound_tx,
                                tunnel_reap_tx,
                                &mut pending_quic_setups,
                                quic_setup_tx,
                                idle_tx,
                                encoder_preference,
                                &indicator,
                                &consent_broker,
                                &cfg.forward_acl,
                                &relay_regions_slot,
                                &mut derp_ticket,
                                cfg,
                                remote_cfg,
                                delegate.as_ref(),
                                // A message off our OWN control WS is never a
                                // delegated one — its replies belong here.
                                None,
                                carrier_ready_tx,
                            )
                            .await?;
                        }
                        // A parse failure has TWO causes that this arm used to
                        // report as one, and the difference is the difference
                        // between noise and an outage.
                        //
                        // Something that is not ours at all (a proxy's keepalive,
                        // a future frame family) is genuinely ignorable — debug.
                        //
                        // But a frame whose `t` starts with `rc:` IS ours and
                        // failed to decode, which means the server sent
                        // something this build cannot read and the frame is
                        // being dropped whole. For an `rc:overlay.netmap` that
                        // is the entire mesh: no address, no peers, and — at
                        // debug — no sign of it. That is not hypothetical: a
                        // REQUIRED field the client never reads (`epoch`) is
                        // enough to trigger it, and the message would have
                        // claimed the frame was "non-rc:*" while naming an
                        // `rc:` tag in its own payload.
                        //
                        // Deliberately not fatal: dropping one frame is still
                        // better than exiting, and an old agent meeting a new
                        // frame family must keep running. It just has to SAY so.
                        Err(e) => {
                            match undecodable_frame_tag(&text) {
                                Some(t) if t.starts_with("rc:") => warn!(
                                    %e, %t,
                                    "DROPPED a roomler frame this build cannot decode — the \
                                     server sent a shape we do not understand; anything it \
                                     carried (a netmap, a session) did not arrive"
                                ),
                                _ => debug!(%e, text = %text.as_str(), "ignoring non-rc:* frame"),
                            }
                        }
                    }
                }
                Some(Ok(Message::Ping(data))) => {
                    let _stage = watchdog::enter(ctx.pump, "ws.ping");
                    last_rx = std::time::Instant::now();
                    ctx.handover.frame(None);
                    if let Err(e) = send_frame(&mut ws, Message::Pong(data)).await {
                        warn!(%e, "pong reply failed — will reconnect");
                        peers.end_connection(ConnExit::PongReplyFailed).await;
                        close_all_tunnel_peers(tunnel_peers, ConnExit::PongReplyFailed).await;
                        park_survived_quic_peers(
                            tunnel_quic_peers,
                            kept_quic_peers,
                            &cfg.tenant_id,
                            ConnExit::PongReplyFailed,
                        )
                        .await;
                        return Err(ConnectError::Transient(e.context("ws pong")));
                    }
                    watchdog::tick(ctx.pump);
                }
                Some(Ok(Message::Close(_))) | None => {
                    let _stage = watchdog::enter(ctx.pump, "ws.close");
                    info!("ws closed by peer");
                    peers.end_connection(ConnExit::ServerClosed).await;
                    close_all_tunnel_peers(tunnel_peers, ConnExit::ServerClosed).await;
                    park_survived_quic_peers(
                        tunnel_quic_peers,
                        kept_quic_peers,
                        &cfg.tenant_id,
                        ConnExit::ServerClosed,
                    )
                    .await;
                    return Ok(());
                }
                Some(Err(e)) => {
                    // #3530 — read before the closes below await.
                    let (silent, since_keepalive) = (last_rx.elapsed(), skew_mono.elapsed());
                    let _stage = watchdog::enter(ctx.pump, "ws.error");
                    peers.end_connection(ConnExit::ReadError).await;
                    close_all_tunnel_peers(tunnel_peers, ConnExit::ReadError).await;
                    park_survived_quic_peers(
                        tunnel_quic_peers,
                        kept_quic_peers,
                        &cfg.tenant_id,
                        ConnExit::ReadError,
                    )
                    .await;
                    return Err(ConnectError::Transient(session_ended(
                        "ws read",
                        anyhow::Error::new(e),
                        silent,
                        since_keepalive,
                        pause,
                    )));
                }
                Some(Ok(Message::Pong(payload))) => {
                    let _stage = watchdog::enter(ctx.pump, "ws.pong");
                    last_rx = std::time::Instant::now();
                    ctx.handover.frame(pong_stamp(&payload));
                    outstanding_ping = None;
                    // Zombie-slow WS detector (see [`WS_PONG_RTT_DEGRADED`]):
                    // a pong echoing one of OUR stamped pings measures the
                    // true application round trip. Two consecutive verdicts
                    // over the bound mean the path is unusable for the
                    // request/reply traffic that rides it (relay grants,
                    // exec) — cycle to a fresh connection; the persistent
                    // overlay runtime rides through WS reconnects untouched.
                    if let Some(rtt) = pong_rtt(&payload, ws_epoch) {
                        if rtt >= WS_PONG_RTT_DEGRADED {
                            slow_pongs += 1;
                            warn!(
                                rtt_s = rtt.as_secs(),
                                strikes = slow_pongs,
                                "control WS pong RTT degraded"
                            );
                            if slow_pongs >= WS_PONG_RTT_STRIKES {
                                if slowness_treadmill_holds(slowness_cycles, ws_epoch.elapsed()) {
                                    warn!(
                                        rtt_s = rtt.as_secs(),
                                        treadmill_cycles = *slowness_cycles,
                                        "control WS degraded but HELD — fresh connections re-throttled repeatedly, cycling is not improving the path; keeping the alive-but-slow WS (deadness still convicts via the rx deadline)"
                                    );
                                    slow_pongs = 0;
                                } else {
                                    peers.end_connection(ConnExit::PongRttDegraded).await;
                                    close_all_tunnel_peers(
                                        tunnel_peers,
                                        ConnExit::PongRttDegraded,
                                    )
                                    .await;
                                    park_survived_quic_peers(
                                        tunnel_quic_peers,
                                        kept_quic_peers,
                                        &cfg.tenant_id,
                                        ConnExit::PongRttDegraded,
                                    )
                                    .await;
                                    return Err(ConnectError::Transient(anyhow::anyhow!(
                                        "control WS degraded: pong rtt {} s ({} consecutive over \
                                         the {} s bound) — cycling to a fresh connection",
                                        rtt.as_secs(),
                                        slow_pongs,
                                        WS_PONG_RTT_DEGRADED.as_secs()
                                    )));
                                }
                            }
                        } else {
                            slow_pongs = 0;
                        }
                    }
                    watchdog::tick(ctx.pump);
                }
                // Binary / raw frames — any inbound frame proves the link
                // is alive.
                Some(Ok(_)) => {
                    let _stage = watchdog::enter(ctx.pump, "ws.other");
                    last_rx = std::time::Instant::now();
                    ctx.handover.frame(None);
                }
            }
        }
    }
}

/// Tell the server what this device did with a pushed desired-config
/// (`docs/remote-config.md`).
///
/// Fire-and-forget, mirroring `ssh::ActivitySink::report` and for the same
/// reason: a full outbound queue means the connection is already struggling,
/// and losing a status line must never be allowed to stall the WS receive path
/// that produced it. The daemon log always has the same information.
///
/// `detail` is redacted and capped BEFORE it leaves the host — it is an error
/// string we did not compose, so it gets the same treatment as any other text
/// this daemon ships off the machine.
fn report_config_status(
    outbound_tx: &mpsc::Sender<ClientMsg>,
    revision: u64,
    outcome: roomler_ai_remote_control::models::ConfigOutcome,
    detail: Option<&str>,
) {
    use roomler_ai_remote_control::models::ConfigReport;

    let detail = detail.map(|d| {
        let mut s = crate::exec::redactor().apply(d);
        if s.chars().count() > ConfigReport::MAX_DETAIL {
            s = s.chars().take(ConfigReport::MAX_DETAIL).collect();
            s.push('…');
        }
        s
    });
    let msg = ClientMsg::ConfigStatus {
        revision,
        outcome,
        live: Vec::new(),
        needs_restart: Vec::new(),
        detail,
    };
    if outbound_tx.try_send(msg).is_err() {
        debug!("rc:agent.config_status dropped (outbound queue full or closed)");
    }
}

/// FR-40 — the device's answer to `rc:agent.key_rotate`, on every outcome.
/// Same fire-and-forget rule as [`report_config_status`]; `detail` is
/// redacted and capped before it leaves the host. Only PUBLIC keys are ever
/// passed here — the frame has no field for anything else, by construction.
fn report_key_rotated(
    outbound_tx: &mpsc::Sender<ClientMsg>,
    request_id: &str,
    outcome: roomler_ai_remote_control::models::KeyRotationOutcome,
    old_public_key: Option<&str>,
    new_public_key: Option<&str>,
    key_epoch: u32,
    detail: Option<&str>,
) {
    use roomler_ai_remote_control::models::KeyRotationReport;

    let detail = detail.map(|d| {
        let mut s = crate::exec::redactor().apply(d);
        if s.chars().count() > KeyRotationReport::MAX_DETAIL {
            s = s.chars().take(KeyRotationReport::MAX_DETAIL).collect();
            s.push('…');
        }
        s
    });
    let msg = ClientMsg::KeyRotated {
        request_id: request_id.to_string(),
        outcome,
        old_public_key: old_public_key.map(str::to_string),
        new_public_key: new_public_key.map(str::to_string),
        key_epoch,
        detail,
    };
    if outbound_tx.try_send(msg).is_err() {
        debug!("rc:agent.key_rotated dropped (outbound queue full or closed)");
    }
}

/// FR-40 P1c — a `rotated` report to re-send on the NEXT session of the org
/// that rotated. The first copy rides the session that is about to end and
/// can be lost — in the second field run the server never received it and
/// resolved `delivered` for a rotation it had itself verified at the join.
/// The re-send rides a healthy socket; the server's conditional write makes
/// the duplicate harmless.
struct PendingRotationReport {
    request_id: String,
    old_public_key: Option<String>,
    new_public_key: String,
    key_epoch: u32,
}

/// Keyed per org (tenant id): every org loop lives in this one daemon and
/// must only re-send its OWN rotation.
fn pending_rotation_reports() -> &'static std::sync::Mutex<HashMap<String, PendingRotationReport>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<HashMap<String, PendingRotationReport>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn drain_pending_rotation_report(tenant_id: &str, outbound_tx: &mpsc::Sender<ClientMsg>) {
    let pending = pending_rotation_reports()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(tenant_id);
    if let Some(p) = pending {
        info!(
            request_id = %p.request_id,
            key_epoch = p.key_epoch,
            "rc:agent.key_rotated — re-sending the rotation report on the new session"
        );
        report_key_rotated(
            outbound_tx,
            &p.request_id,
            roomler_ai_remote_control::models::KeyRotationOutcome::Rotated,
            p.old_public_key.as_deref(),
            Some(&p.new_public_key),
            p.key_epoch,
            None,
        );
    }
}

/// FR-40 — the device's own floor between two rotations of ONE org's key.
/// The server enforces the same ceiling; this one survives a server that
/// does not.
const KEY_ROTATION_MIN_INTERVAL: Duration = Duration::from_secs(60);

/// `true` (and stamps now) when no rotation for `tenant_id` ran inside
/// [`KEY_ROTATION_MIN_INTERVAL`]. Process-wide, keyed per org, since every
/// org loop lives in this one daemon.
fn key_rotation_ceiling_ok(tenant_id: &str) -> bool {
    static LAST: std::sync::OnceLock<std::sync::Mutex<HashMap<String, std::time::Instant>>> =
        std::sync::OnceLock::new();
    let m = LAST.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut last = m.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if let Some(prev) = last.get(tenant_id)
        && now.duration_since(*prev) < KEY_ROTATION_MIN_INTERVAL
    {
        return false;
    }
    last.insert(tenant_id.to_string(), now);
    true
}

/// The pushed config's answer on the primary loop of a device that opted in:
/// reconcile against the file on DISK, and report. Idempotent — an
/// already-matching desired state writes nothing, which matters because this
/// runs on every single reconnect.
///
/// FR-155 P3b (W13) — the write takes the one-row lock first. While another
/// run holds it, a push that matches the file is answered at once, since it
/// writes nothing, and one that differs writes nothing and is not answered:
/// the newest such push is parked, then written and answered once the lock
/// is free ([`write_parked_push`]), and an older one never is. A push
/// supersedes any parked one of its revision or below. Every answer runs
/// inside the parked slot's lock, so a parked push is never written over a
/// newer push's answer.
pub(crate) async fn answer_config_push(
    remote_cfg: &crate::remote_config::RemoteConfigServices,
    revision: u64,
    desired: &roomler_ai_remote_control::models::DesiredConfig,
    outbound_tx: &mpsc::Sender<ClientMsg>,
) {
    let mut parked = remote_cfg.parked_pushes().await;
    if parked
        .newest
        .as_ref()
        .is_some_and(|push| push.revision <= revision)
    {
        parked.newest = None;
    }
    let taken = remote_cfg.write_gate().try_take();
    let applied = match taken {
        Ok(permit) => remote_cfg.apply_under(desired, &permit).await,
        Err(_) => match remote_cfg.apply_if_no_write(desired).await {
            Ok(Some(applied)) => Ok(applied),
            Ok(None) => {
                info!(
                    revision,
                    lock = crate::one_row::ONE_ROW_LOCK,
                    "rc:agent.config — another run holds the one-row lock and this push differs \
                     from the file: nothing is written yet; the newest such push is written and \
                     answered once the lock is free (FR-155 P3b)"
                );
                if parked.newest.is_none() {
                    parked.newest = Some(crate::remote_config::ParkedPush {
                        revision,
                        desired: desired.clone(),
                        outbound: outbound_tx.clone(),
                    });
                }
                if !std::mem::replace(&mut parked.waiter, true) {
                    tokio::spawn(write_parked_push(remote_cfg.clone()));
                }
                return;
            }
            Err(e) => Err(e),
        },
    };
    drop(parked);
    report_applied(outbound_tx, revision, applied);
}

/// FR-155 P3b (W13) — the wait for the one-row lock on behalf of the parked
/// push: every [`crate::one_row::write::RETRY_EVERY`] it tries the lock, and
/// once it holds it, it writes the newest parked push and answers it on the
/// connection that push came on. It ends when nothing is parked, or when that
/// connection has closed: the server pushes again on the next.
async fn write_parked_push(remote_cfg: crate::remote_config::RemoteConfigServices) {
    let mut every = crate::one_row::write::retry_interval();
    loop {
        every.tick().await;
        let mut parked = remote_cfg.parked_pushes().await;
        let Some(push) = parked.newest.take() else {
            parked.waiter = false;
            return;
        };
        if push.outbound.is_closed() {
            debug!(
                revision = push.revision,
                "rc:agent.config — the parked push's connection has closed: dropped, and the \
                 server pushes again on the next"
            );
            parked.waiter = false;
            return;
        }
        let taken = remote_cfg.write_gate().try_take();
        let Ok(permit) = taken else {
            parked.newest = Some(push);
            continue;
        };
        parked.waiter = false;
        info!(
            revision = push.revision,
            "rc:agent.config — the one-row lock is free: the parked push is written now (FR-155 P3b)"
        );
        let applied = remote_cfg.apply_under(&push.desired, &permit).await;
        drop(permit);
        report_applied(&push.outbound, push.revision, applied);
        return;
    }
}

/// The report of one push's reconcile ([`answer_config_push`]).
fn report_applied(
    outbound_tx: &mpsc::Sender<ClientMsg>,
    revision: u64,
    applied: Result<crate::remote_config::Applied, String>,
) {
    use roomler_ai_remote_control::models::ConfigOutcome;
    match applied {
        Ok(applied) if applied.is_noop() => {
            debug!(revision, "rc:agent.config — already matches; nothing to do");
            // Still reported. A converged device and a device that has
            // not answered look identical otherwise, and the steady
            // state of this feature is "everything already matches" —
            // so the common case would be the one with no evidence.
            report_config_status(outbound_tx, revision, ConfigOutcome::Noop, None);
        }
        Ok(applied) => {
            // Two lists, deliberately never one: `exec_enabled` is in
            // force NOW, while the ssh_* keys are only WRITTEN until
            // the daemon restarts (the SSH server is spliced into the
            // packet path at overlay-runtime build). Reporting them
            // together would tell an operator SSH is on when it isn't.
            info!(
                revision,
                live = ?applied.live,
                needs_restart = ?applied.needs_restart,
                "rc:agent.config applied"
            );
            if !applied.needs_restart.is_empty() {
                warn!(
                    keys = ?applied.needs_restart,
                    "rc:agent.config — these need a daemon restart \
                     to take effect"
                );
            }
            let msg = ClientMsg::ConfigStatus {
                revision,
                outcome: ConfigOutcome::Applied,
                live: applied.live.iter().map(|k| k.to_string()).collect(),
                needs_restart: applied
                    .needs_restart
                    .iter()
                    .map(|k| k.to_string())
                    .collect(),
                detail: None,
            };
            if outbound_tx.try_send(msg).is_err() {
                debug!("rc:agent.config_status dropped (outbound queue full or closed)");
            }
        }
        Err(e) => {
            warn!(revision, %e, "rc:agent.config apply failed");
            report_config_status(
                outbound_tx,
                revision,
                ConfigOutcome::Failed,
                Some(e.as_str()),
            );
        }
    }
}

/// What a key order leaves the connection with ([`key_order`]).
enum KeyOrderStep {
    /// The connection stays: the order was refused or failed (each reported),
    /// kept until the host's live work ends, or answered again.
    Stays,
    /// The new key and its epoch are saved and reported: the connection ends,
    /// and the loop reconnects under them.
    Rotated {
        secret_base64: String,
        key_epoch: u32,
    },
}

/// FR-40 — `rc:agent.key_rotate` on THIS org's overlay key: the checks, the
/// mint, the save and the reports, in that order. The arm runs the teardown
/// on [`KeyOrderStep::Rotated`].
///
/// FR-155 P3-3 — on an active handle ([`crate::key_order`]), an order this
/// loop carried out last is answered again, and one that finds the entry's
/// overlay off and live work on the host is kept, with nothing minted, saved
/// or reported, until the connection's look finds that work ended.
///
/// `table_sessions`, `live_work` and `mint` are the seams: the arm passes the
/// sessions the loop's table holds, FR-156's reading and
/// [`crate::key_rotation::mint_wg_identity`].
#[allow(clippy::too_many_arguments)]
async fn key_order(
    ctx: &OrgCtx,
    tenant_id: &str,
    request_id: &str,
    agent_cfg: &AgentConfig,
    remote_cfg: &crate::remote_config::RemoteConfigServices,
    outbound_tx: &mpsc::Sender<ClientMsg>,
    table_sessions: usize,
    live_work: impl FnOnce() -> crate::busy::Busy,
    mint: impl FnOnce() -> Option<(String, String)>,
) -> KeyOrderStep {
    use roomler_ai_remote_control::models::KeyRotationOutcome;

    if agent_cfg.overlay_key_rotation == Some(false) {
        warn!(
            %request_id,
            "rc:agent.key_rotate refused — overlay_key_rotation=false on this device"
        );
        report_key_rotated(
            outbound_tx,
            request_id,
            KeyRotationOutcome::Disabled,
            None,
            None,
            agent_cfg.overlay_wg_key_epoch,
            Some("overlay_key_rotation=false on the device"),
        );
        return KeyOrderStep::Stays;
    }
    // FR-155 P3-3 — the order this loop carried out last, delivered again: the
    // same answer, and no second rotation.
    if let Some(done) = ctx.key_orders.carried(request_id) {
        info!(
            org = %ctx.label,
            %request_id,
            key_epoch = done.key_epoch,
            "rc:agent.key_rotate — this order was carried out on this entry; its report is sent again"
        );
        report_key_rotated(
            outbound_tx,
            request_id,
            KeyRotationOutcome::Rotated,
            done.old_public_key.as_deref(),
            Some(&done.new_public_key),
            done.key_epoch,
            None,
        );
        return KeyOrderStep::Stays;
    }
    // FR-155 P3-3 — kept while the entry's overlay is off and the host holds
    // live work: carried out by the connection's look when that work ends.
    // Before the ceiling, which stamps when it passes.
    if ctx.key_orders.arrived(
        request_id,
        agent_cfg.overlay_enabled,
        table_sessions,
        live_work,
    ) == crate::key_order::When::AfterLiveWork
    {
        // FR-155 P3b — the look carries it from here, so the one-row lock's
        // retry lets go of it.
        ctx.write_kept.clear();
        return KeyOrderStep::Stays;
    }
    // FR-155 P3b (W14) — the save takes the one-row lock first. While another
    // run holds it, nothing is minted, saved or reported: the order is kept on
    // the loop, and the connection's retry carries it out once the lock is
    // free. Before the ceiling, which stamps when it passes, so a try that
    // wrote nothing does not spend it.
    let taken = remote_cfg.write_gate().try_take();
    let Ok(permit) = taken else {
        if ctx.write_kept.kept().as_deref() != Some(request_id) {
            info!(
                org = %ctx.label,
                %request_id,
                lock = crate::one_row::ONE_ROW_LOCK,
                "rc:agent.key_rotate — kept: another run holds the one-row lock; it is carried \
                 out once the lock is free (FR-155 P3b)"
            );
        }
        ctx.write_kept.keep(request_id);
        return KeyOrderStep::Stays;
    };
    ctx.write_kept.clear();
    // The device's OWN ceiling. The server has one too, but a bound
    // that exists only on the ordering side is not a bound.
    if !key_rotation_ceiling_ok(tenant_id) {
        warn!(
            %request_id,
            "rc:agent.key_rotate refused — a rotation ran less than a minute ago"
        );
        report_key_rotated(
            outbound_tx,
            request_id,
            KeyRotationOutcome::RateLimited,
            None,
            None,
            agent_cfg.overlay_wg_key_epoch,
            Some("rotated less than 60 s ago"),
        );
        return KeyOrderStep::Stays;
    }
    // A build with no overlay surface has nothing to rotate. The mint
    // lives in `crate::key_rotation`, which carries the feature split,
    // so this arm — and `ConnectError::KeyRotated` — compiles the same
    // in every feature set (see that module's doc for why that is not
    // merely tidy).
    let Some((new_secret, new_public)) = mint() else {
        warn!(
            %request_id,
            "rc:agent.key_rotate refused — this build has no overlay surface"
        );
        report_key_rotated(
            outbound_tx,
            request_id,
            KeyRotationOutcome::Unsupported,
            None,
            None,
            0,
            Some("no overlay surface in this build"),
        );
        return KeyOrderStep::Stays;
    };
    let old_public = agent_cfg
        .overlay_wg_secret_key
        .as_deref()
        .and_then(crate::key_rotation::wg_public_of);
    // Persist FIRST. If this fails the identity stays and the
    // device says so: a key that is not written down would be
    // lost at the next restart, and the device would come back as
    // the key it just retired.
    let key_epoch = match remote_cfg
        .rotate_overlay_key(&permit, ctx.is_primary, tenant_id, new_secret.clone())
        .await
    {
        Ok(epoch) => epoch,
        Err(e) => {
            warn!(
                %request_id,
                error = %e,
                "rc:agent.key_rotate failed — identity unchanged"
            );
            report_key_rotated(
                outbound_tx,
                request_id,
                KeyRotationOutcome::Failed,
                old_public.as_deref(),
                None,
                agent_cfg.overlay_wg_key_epoch,
                Some(&e),
            );
            return KeyOrderStep::Stays;
        }
    };
    drop(permit);
    info!(
        org = %ctx.label,
        %request_id,
        old_public_key = old_public.as_deref().unwrap_or("-"),
        new_public_key = %new_public,
        key_epoch,
        "rc:agent.key_rotate — new overlay key persisted; reconnecting under it"
    );
    // P1c — queue the same report for the NEXT session first
    // (the copy below rides a socket that is about to close).
    pending_rotation_reports()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            tenant_id.to_string(),
            PendingRotationReport {
                request_id: request_id.to_string(),
                old_public_key: old_public.clone(),
                new_public_key: new_public.clone(),
                key_epoch,
            },
        );
    report_key_rotated(
        outbound_tx,
        request_id,
        KeyRotationOutcome::Rotated,
        old_public.as_deref(),
        Some(&new_public),
        key_epoch,
        None,
    );
    // FR-155 P3-3 — what was just reported, for a later delivery of this order.
    ctx.key_orders.note_carried(crate::key_order::Carried {
        request_id: request_id.to_string(),
        old_public_key: old_public,
        new_public_key: new_public,
        key_epoch,
    });
    KeyOrderStep::Rotated {
        secret_base64: new_secret,
        key_epoch,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_server_msg(
    ctx: &OrgCtx,
    // R4 — this org's tenant id (OrgCtx carries only the label); the
    // quic-derp-v1 setup arm resolves its DERP mux by tenant.
    tenant_id: &str,
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    msg: ServerMsg,
    peers: &mut SessionTable,
    // #4690 — the org's session setups: a request stores one, an offer reads
    // it, and the session's end removes it.
    setups: &mut Setups,
    tunnel_peers: &mut HashMap<bson::oid::ObjectId, Arc<crate::tunnel::peer::AgentTunnelPeer>>,
    tunnel_quic_peers: &mut HashMap<
        bson::oid::ObjectId,
        Arc<crate::tunnel::quic_peer::AgentQuicPeer>,
    >,
    // FR-158 P3a — `run`'s kept table: the window and the answer to a claim
    // land here, and a terminal arm ends what it holds.
    kept_quic_peers: &mut KeptQuicPeers,
    outbound_tx: &mpsc::Sender<ClientMsg>,
    // #1754 — handed (cloned) to every tunnel peer built here, so it can
    // report its client gone to the reap arm.
    tunnel_reap_tx: &crate::tunnel::reap::ReapSender,
    // #1761 — this connection's TURN-relayed QUIC setups in flight, and the
    // per-org channel their tasks report on.
    pending_quic_setups: &mut crate::tunnel::quic_setup::PendingQuicSetups,
    quic_setup_tx: &crate::tunnel::quic_setup::QuicSetupSender,
    // FR-101 P4b-2 — handed (cloned) to every live session with an idle
    // limit, so its watcher can hand the session back to this org loop's
    // `idle_rx` arm to be ended.
    idle_tx: &mpsc::Sender<bson::oid::ObjectId>,
    encoder_preference: crate::encode::EncoderPreference,
    indicator: &ViewerIndicator,
    consent_broker: &crate::consent::ConsentBroker,
    forward_acl: &crate::tunnel::acl::AgentForwardAcl,
    relay_regions_slot: &crate::relay_probe::RegionSlot,
    derp_ticket: &mut crate::relay_probe::DerpTicketConn,
    // Multi-org: this loop's OWN enrollment — the server_url + machine
    // identity a pushed `rc:agent.join_org` enrolls with. Never a value
    // taken off the wire.
    agent_cfg: &AgentConfig,
    remote_cfg: &crate::remote_config::RemoteConfigServices,
    // FR-43 P2b — the macOS GUI-worker channel, when one is attached. `None`
    // on every other platform and whenever no worker has attached, and the
    // delegation branch below is then unreachable.
    delegate: Option<&crate::delegate::DelegateHost>,
    // FR-43 P2b-2 — set when THIS message was delegated to us by the root
    // daemon, in which case the session's replies belong on the delegation
    // channel and not on our own control WS. `None` is every ordinary session.
    delegated: Option<&mpsc::Sender<ClientMsg>>,
    // FR-102 P9d — handed to every peer built here so its carrier observation
    // can signal this loop (the `carrier_ready_rx` arm) to send one
    // `rc:session.stats` the moment the carrier is known. This is THIS loop's
    // sender, so the signal reaches the loop whose `peers` map holds the peer
    // — the daemon's, a standalone agent's, or the GUI worker's for a
    // delegated session. The sample itself then leaves through the PEER's
    // own sender, the seam chosen at `AgentPeer::new` below (`delegated` or
    // `outbound_tx`), never through this loop's WS: on a worker that would be
    // the wrong identity for a delegated session, and `delegated` is
    // per-message, not per-connection, because the worker serves its own
    // sessions under its own row as well.
    carrier_ready_tx: &mpsc::Sender<bson::oid::ObjectId>,
) -> Result<(), ConnectError> {
    // #1632 — a Terminate takes any consent prompt still standing for its
    // session down with it, and does so AHEAD of the delegation gate below:
    // the prompt is this daemon's (`Request` is never delegated — consent is
    // the enrolled identity's decision), so on a host whose session media was
    // handed to the GUI worker the local `Terminate` arm never runs here, and
    // the prompt would stand for its full window. Not in the arm, then.
    //
    // The broker resolves the prompt task `Cancelled` (which sends no
    // `rc:consent` — the server has already forgotten the session) and its
    // guard removes the `.pending` marker the companion polls. The native
    // panel is hidden here directly rather than waiting for that task to be
    // scheduled; both calls are idempotent and the task hides again anyway.
    if let ServerMsg::Terminate { session_id, .. } = &msg {
        let session_hex = session_id.to_hex();
        if consent_broker.cancel(&session_hex) {
            info!(%session_id, "consent prompt withdrawn — the session was terminated while awaiting consent");
        }
        indicator.hide_prompt(&session_hex);
    }
    // FR-52 P4 — an EXTERNAL session's offer is judged HERE, ahead of the
    // delegation below: its binding lives in this process, and a GUI worker
    // that received the offer would have nothing to check it against. An
    // ordinary session's offer passes untouched. A refused one ends the
    // session rather than being dropped — a controller left waiting for an
    // answer that never comes learns nothing, and neither does the audit.
    if let ServerMsg::SdpOffer {
        session_id,
        sdp,
        extauth_mac,
        ..
    } = &msg
        && let Err(why) =
            crate::extauth::check_offer(remote_cfg, *session_id, sdp, extauth_mac.as_deref())
    {
        warn!(%session_id, why, "external session: offer refused; ending the session");
        crate::extauth::end_session(remote_cfg, *session_id);
        // #4690 — the session ends here, and its setup with it.
        setups.end(session_id);
        let _ = reply_for_session(
            ws,
            delegated,
            &ClientMsg::Terminate {
                session_id: *session_id,
                reason: EndReason::AgentHangup,
                limit: None,
            },
        )
        .await;
        return Ok(());
    }
    // FR-100 P1b — every offer's ask (a nonce) is noted HERE too, ahead of
    // the delegation below: the daemon signs the answer, whichever process
    // builds it, against the offer that passed through the daemon. Not in a
    // GUI worker handling a delegated offer: it holds no key, and the daemon
    // has already noted this one.
    if delegated.is_none()
        && let ServerMsg::SdpOffer {
            session_id,
            sdp,
            peer_auth,
            ..
        } = &msg
    {
        remote_cfg
            .peer_auth_offers()
            .note_offer(*session_id, sdp, peer_auth.as_ref());
        // FR-100 P1c — and the browser behind it is judged HERE, for the same
        // reason: the pins are the daemon's, and a GUI worker holds none.
        remote_cfg.peer_auth_offers().judge_offer(
            *session_id,
            sdp,
            peer_auth.as_ref(),
            &crate::peer_auth::OfferCheck {
                policy: remote_cfg.peer_auth_policy(),
                config_path: remote_cfg.config_path(),
                tenant_id,
                agent_id: &agent_cfg.agent_id,
            },
        );
    }
    // …and a session's end ends its binding HERE, for the same reason: a
    // delegated `Terminate` never reaches the arm below. (A no-op for every
    // session that was not external.) FR-100 P1b's notes end with it.
    // #4690 — and its setup goes with it, here for the same reason: whichever
    // process serves the session, the end removes the setup this one kept.
    if let ServerMsg::Terminate { session_id, .. } = &msg {
        crate::extauth::end_session(remote_cfg, *session_id);
        remote_cfg.peer_auth_offers().forget(*session_id);
        setups.end(session_id);
    }

    // #3280 — a session asked, before anything that could wait on a person: a
    // later caps try gets out of its way. Ahead of the delegation, because the
    // GPU is shared whichever process serves the session. And again at its offer,
    // because a consent wait can outlast the minute a try holds off for
    // (`prompt_then_email` waits minutes), and a peer is about to open an encoder.
    if matches!(msg, ServerMsg::Request { .. } | ServerMsg::SdpOffer { .. }) {
        crate::encode::caps::session_asked();
    }

    // FR-43 P2b — hand a remote-desktop session to the GUI worker, if there is
    // one. This sits ahead of the whole dispatch rather than inside each of
    // the five handlers: one place to read, one place to audit, and no way for
    // a handler to be added later that quietly forgets to check.
    //
    // ⚠️ `send_to_worker` returning false is NOT an error — it means no worker
    // is attached (or its queue is full), and the message then falls through
    // to the local handlers exactly as before. On a root macOS daemon that
    // local path cannot serve pixels, which is the whole reason P2 exists; but
    // failing SOFT is still right, because the alternative is a session that
    // vanishes rather than one that fails the way it always has.
    //
    // ⚠️ ONLY A LOOP THAT HOLDS THE HOST. The GUI worker is host-global — one
    // screen, one keyboard — while the server models policy per org, so off
    // one row a secondary org's admin must not be able to drive it: only the
    // primary's loop is given the host. Same rule, and the same reason, as
    // `rc:agent.update`, exec and the FR-19 relay.
    //
    // FR-43 P3b — on a one-row Mac's daemon every org's loop holds it, because
    // the person's own row, through which a secondary org used to reach the
    // screen, is gone. Each org's session still asks that org's consent, and
    // the prompt names the org (`prompt_org`). The host hands a session over
    // only for the org whose params crossed, so no org reaches into another's.
    //
    // FR-138 P2b (A7) — the server ended a delegated session: the daemon's
    // record of it goes, whether or not the end crosses, and its worker is
    // ordered to end it, on the lane it serves while its own socket is down.
    if let ServerMsg::Terminate {
        session_id,
        reason,
        limit,
    } = &msg
    {
        peers.drop_record(session_id, reason, limit.as_deref());
    }
    // FR-138 P2b (A3, review LOW-1) — the attach generation is read BEFORE an
    // offer crosses: a channel that ends between the send and the record
    // leaves the record under the generation of the worker that got the offer,
    // which is gone, and so never claimed or counted. None off the host.
    let offer_generation = peers.live_generation();
    // FR-138 P2b (A1) — routing first, then delegation: while this loop keeps
    // (P4-0: a window open, or a session still kept), a session its own table
    // holds is served here, and its `Terminate` or `Ice` never crosses to a
    // worker that attached since. Otherwise the gate is today's.
    if let Some(delegate) = delegate
        && crate::delegate::delegable_inbound(&msg)
        && !crate::delegate::served_by_daemon(
            peers.keeping(),
            crate::delegate::server_session_id(&msg).is_some_and(|s| peers.holds(&s)),
        )
        && delegate.send_to_worker(crate::delegate::org_key(ctx.is_primary, &ctx.label), &msg)
    {
        tracing::debug!(
            kind = crate::delegate::server_msg_kind(&msg),
            "delegated an rc message to the GUI worker"
        );
        // FR-138 P2b (A3) — a keepable session's offer crossed: the daemon
        // keeps a record of it, to claim it through this socket's loss.
        if let ServerMsg::SdpOffer { session_id, .. } = &msg {
            // #4690 — and its own setup counts as read: the worker builds the
            // peer from the params it was handed, and the daemon keeps the
            // setup while the session is held, by its record included.
            setups.mark_read(session_id, std::time::Instant::now());
            peers.cross_offer(*session_id, offer_generation);
        }
        return Ok(());
    }
    // #4543 — the daemon serves it here: a session held for its offer whose
    // offer this is, or that ended, is let go, so it never crosses later.
    if let Some(delegate) = delegate {
        delegate.served_here(crate::delegate::org_key(ctx.is_primary, &ctx.label), &msg);
    }

    match msg {
        ServerMsg::Request {
            session_id,
            controller_user_id,
            controller_name,
            permissions,
            consent_timeout_secs,
            browser_caps,
            preferred_transport,
            chroma_pref,
            chunk_framing,
            audio_enabled,
            consent_mode,
            host_prompt_timeout_secs,
            input_mode,
            tenant_name,
            rc_overlay,
            // FR-128 — the device's policy is `auto`; decided per session.
            rc_overlay_auto,
            // FR-101 P2b — the org's policy; applied below with the device's
            // own floor, once the consent mode is resolved.
            session_policy,
            // FR-101 P4b-2 — the idle limit, kept here once the session is live.
            idle_secs,
            // FR-99 P3b — the device's lock ask, taken into the decision at
            // the session's start.
            lock_on_end,
            external,
        } => {
            // FR-138 — sessions kept through the last socket's loss hold the
            // device's capacity until their claim is answered: a new one is
            // refused as busy, never served beside a kept peer.
            if peers.full_beside_kept() {
                info!(
                    %session_id,
                    held = peers.len(),
                    "rc:session.request refused as busy: kept sessions hold this device's capacity (FR-138)"
                );
                // P2a-2 (L7) — never lost to a full queue.
                peers.queue_end(ClientMsg::Terminate {
                    session_id,
                    reason: EndReason::AgentHangup,
                    limit: None,
                });
                return Ok(());
            }
            // #1882 — the device's overlay decision, resolved HERE by the daemon;
            // a delegated session's worker gets this same value. Its filters read
            // this process's footprint (#3359), which a two-row Mac's per-user half
            // learns from its root half (#4591). FR-128: an `auto` policy rides along
            // with its hints, and decides at its offer, where the peer is built.
            let rc_overlay =
                crate::rc_overlay::RcOverlay::resolve_mode(rc_overlay, rc_overlay_auto.as_ref());
            // FR-52 P4 — a controller from OUTSIDE the organization. Admitted
            // by THIS device or not at all: bound to a login it verified, under
            // its own ceiling and its own consent mode, never the server's. A
            // refusal ends the session as the device's own act (`AgentHangup`)
            // — reported as "a human refused you", it would be a lie.
            let (permissions, external_consent) = match &external {
                None => (permissions, None),
                Some(grant) => match crate::extauth::admit_session(
                    ctx.is_primary,
                    remote_cfg,
                    grant,
                    controller_user_id,
                    session_id,
                    permissions,
                )
                .await
                {
                    Ok(admitted) => (admitted.permissions, Some(admitted.consent)),
                    Err(why) => {
                        info!(%session_id, %controller_user_id, why, "external session refused by this device");
                        let _ = outbound_tx.try_send(ClientMsg::Terminate {
                            session_id,
                            reason: EndReason::AgentHangup,
                            limit: None,
                        });
                        return Ok(());
                    }
                },
            };
            // FR-100 P1b — an in-org session's controller, for the device's
            // signature over the answer. Noted here, in the daemon, because a
            // request is never delegated: whichever process builds the
            // answer, the daemon signs it. An outsider's session is bound by
            // FR-52's MAC instead, and is not noted.
            if external_consent.is_none() {
                remote_cfg
                    .peer_auth_offers()
                    .note_request(session_id, controller_user_id);
            }
            // Multi-org — WHICH organization is asking. The server's display
            // name when it sent one; otherwise this loop's own org label,
            // which at least distinguishes secondaries.
            //
            // Shown ONLY on a daemon that actually serves more than one
            // enrollment. The line exists to disambiguate, and on a
            // single-org device there is nothing to disambiguate — every
            // request necessarily comes from the one org, so an "On behalf
            // of …" row would be pure chrome on the majority of installs.
            // A secondary loop is multi-org by definition; the primary
            // checks whether any `[[orgs]]` entry rides alongside it (its
            // config keeps them — only the SYNTHESIZED per-org config has
            // `orgs` cleared).
            //
            // FR-52 P4 — an external controller is ALWAYS labelled, single-org
            // device or not: "which org" has an answer everywhere, and it is
            // "none of yours".
            let multi_org = !ctx.is_primary || !agent_cfg.orgs.is_empty();
            let asking_org: Option<String> = if external_consent.is_some() {
                Some(crate::extauth::OUTSIDE_THE_ORG.to_string())
            } else {
                // #2815 — the one rule, shared with the exec prompt.
                prompt_org(
                    multi_org,
                    tenant_name.as_deref(),
                    ctx.is_primary,
                    &ctx.label,
                )
            };
            // #3439 — a request reaches here only once the probe has answered
            // (`crate::held_requests`), so this is that answer, read without a wait.
            let our_caps = crate::encode::caps::answer_now();

            // Phase Y.3: figure out which video transport this
            // session will use. Honour `preferred_transport` only if
            // the agent's own AgentCaps.transports advertises it
            // (browser × agent intersection). Otherwise fall back to
            // the WebRTC video track silently — older agents had no
            // transports field at all.
            let negotiated_transport = preferred_transport.as_deref().and_then(|t| {
                if our_caps.transports.iter().any(|s| s == t) {
                    Some(t.to_string())
                } else {
                    None
                }
            });
            // Pick the codec for this session. #3245 — after the transport,
            // because the transport decides what can open it: the RTP track's
            // opener knows fewer encoders than `our_caps.codecs` advertises.
            // Kept in the session's setup (#4690, stored below) so the
            // rc:sdp.offer handler reads it when building the peer: that's
            // where the track codec + encoder backend are actually bound. So
            // are the negotiated transport (Y.3: the media pump's branch) and
            // rc.62's chroma override, which reaches the VP9-444 media pump
            // and is ignored on any other transport.
            let chosen = crate::peer::session_codec(
                &browser_caps,
                &our_caps,
                negotiated_transport.as_deref(),
            );
            // Opt-in system audio. Only honour the controller's request
            // when the agent actually advertises an audio codec
            // (`AgentCaps.audio` non-empty ⇒ the `audio` feature is
            // compiled in and cpal/opus are available). Otherwise store
            // `false` so the SdpOffer handler never tries to add a track
            // this build can't feed — matches the transport intersection
            // above.
            //
            // FR-52 P4 — and an EXTERNAL session hears the machine only when
            // its grant carries AUDIO. A ceiling the org or this device set has
            // to bound everything that leaves the host, and system audio does;
            // an ordinary session keeps the historical opt-in unchanged.
            //
            // FR-97 P2a — on a supervised Mac, the GUI worker's offer: it
            // captures a delegated session's sound (only for a loop that holds
            // the host, like the delegation that sends it the session), while
            // this root daemon, in no window-server session, offers none.
            let audio_offered = match delegate.and_then(|d| d.effective_audio()) {
                Some(worker) => !worker.audio.is_empty(),
                None => !our_caps.audio.is_empty(),
            };
            let audio_negotiated = audio_enabled
                && audio_offered
                && (external_consent.is_none()
                    || permissions
                        .contains(roomler_ai_remote_control::permissions::Permissions::AUDIO));
            info!(
                %session_id, %controller_user_id, %controller_name,
                ?permissions, consent_timeout_secs,
                browser_caps = ?browser_caps,
                chosen_codec = %chosen,
                requested_transport = ?preferred_transport,
                negotiated_transport = ?negotiated_transport,
                chroma_pref = ?chroma_pref,
                audio_requested = audio_enabled,
                audio_negotiated,
                consent_mode = ?consent_broker.mode(),
                org = ?asking_org,
                rc_overlay = rc_overlay.allow,
                "incoming session request — running consent broker"
            );
            // FR-27 follow-up (field, 2026-08-30) — the "Being viewed by …"
            // banner + LocalAPI session registry publish are NO LONGER raised
            // here, at request time. They used to go up alongside the consent
            // prompt as defence-in-depth, but "Being viewed by X" is FALSE
            // while consent is still pending — nobody is viewing yet — and next
            // to a "Remote control request" it reads as a contradiction. The
            // `show_session_full` call now fires at PEER-BUILD (`rc:sdp.offer`
            // handler, below), so the banner + registry entry appear only once
            // the session is actually established and pixels flow. That covers
            // every mode uniformly: auto-grant reaches peer-build within ~1 ms
            // (the banner still appears at once, its only defence-in-depth
            // case), while prompt / email / push reach it only after approval.
            // `asking_org` is kept in the session's setup for that call (#4690).
            // Spawn a task to run the broker decision in the
            // background; auto-grant resolves <1ms, prompt mode can
            // take up to 30s — we MUST NOT block the WS read loop.
            // Decision flows back via outbound_tx as a ClientMsg::Consent.
            // Phase 2 — obey the server's per-session consent directive when
            // present; fall back to the broker's startup mode (local
            // `auto_grant_session`) for an older server that sends none.
            //
            // FR-27 — the ON-HOST window is `host_prompt_timeout_secs`, not
            // `consent_timeout_secs`. They coincide for a plain attended
            // prompt and diverge for `prompt_then_email`, whose session waits
            // minutes for the owner's emailed link while the modal on this
            // screen has no business standing there that long. An older server
            // sends no split, and then the two are the same thing — the
            // pre-FR-27 behaviour, byte for byte.
            let host_window = std::time::Duration::from_secs(
                host_prompt_timeout_secs.unwrap_or(consent_timeout_secs) as u64,
            );
            let directed_mode: Option<crate::consent::Mode> = match external_consent {
                // FR-52 P4 — for an EXTERNAL session the server's directive is
                // not consulted at all: gate 5 is this device's, and
                // `external_consent_mode` is its answer. The local floor below
                // still applies — a device that asks about everyone asks about
                // strangers too.
                Some(crate::extauth::ExternalConsent::Auto) => {
                    Some(crate::consent::Mode::AutoGrant)
                }
                Some(crate::extauth::ExternalConsent::Prompt) => {
                    Some(crate::consent::Mode::Prompt {
                        timeout: host_window,
                    })
                }
                None => consent_mode.map(|m| match m {
                    roomler_ai_remote_control::models::ConsentMode::Auto => {
                        crate::consent::Mode::AutoGrant
                    }
                    // Prompt + the async owner-side channels (Email / Push /
                    // PromptThenEmail) all resolve to an on-host prompt at the
                    // agent: the server drives the owner channels itself
                    // (Phase 4) and asks the agent to prompt as the on-console
                    // path/fallback.
                    _ => crate::consent::Mode::Prompt {
                        timeout: host_window,
                    },
                }),
            };
            // FR-27 — resolve directive AGAINST the local setting, taking the
            // stricter. This used to be `directed_mode.unwrap_or(local)`, i.e.
            // the directive simply won — so a device that had set
            // `auto_grant_session = false` was silently overridden by a server
            // `Auto`, inverting the gate-4 property exec and SSH are built on.
            //
            // FR-43 P3b — on a one-row Mac the local setting includes the
            // person's own floor: the row whose broker held their
            // `auto_grant_session` is gone, so the worker said it to the host,
            // and the stricter of theirs and the daemon's is the local one.
            // `None` everywhere else, so the daemon's own stands as before.
            let person_floor = delegate.and_then(|d| d.person_floor());
            let effective_mode = crate::consent::strictest_of(
                directed_mode,
                crate::delegate::PersonFloor::consent(person_floor, consent_broker.mode()),
                host_window,
            );
            // FR-101 P2b — the session policy, the org's (on the request) and
            // the device owner's floor, applied to the grant BEFORE anything
            // below reads it: the setup the channels enforce, the worker's
            // params, the prompt. The stricter wins, and `ask` survives only a
            // prompt the person here answers, which then names it. The hub has
            // stripped what the org refuses already; this is the half that
            // holds when it did not.
            let masked = crate::session_policy::mask(
                permissions,
                audio_enabled,
                session_policy,
                // FR-43 P3b — with the person's `rc_*` floor folded in, the
                // same way.
                crate::delegate::PersonFloor::session_policy(
                    person_floor,
                    crate::session_policy::device_policy(),
                ),
                crate::session_policy::person_asked(
                    consent_mode,
                    matches!(effective_mode, crate::consent::Mode::Prompt { .. }),
                ),
            );
            if !masked.refused.is_empty() || !masked.ask.is_empty() {
                info!(
                    %session_id,
                    refused = ?masked.refused,
                    ask = ?masked.ask,
                    "session policy applied to the grant"
                );
            }
            let permissions = masked.permissions;
            let audio_negotiated = masked.audio_enabled && audio_negotiated;
            let features_line =
                crate::session_policy::consent_line(&masked.ask).unwrap_or_default();
            // FR-85 P3b — a recording's prompt follows the session's own: a
            // session consented ON THE HOST asks the host again (same window)
            // before it may record; an auto-granted one does not ask, its
            // owner having opted into remote recording on the device.
            let record_prompt_window = match effective_mode {
                crate::consent::Mode::AutoGrant => None,
                crate::consent::Mode::Prompt { timeout } => Some(timeout),
            };
            // #4690 — the session's setup, whole: after the mask, with the
            // record context. Kept for the session's life, whichever control
            // connection carries its offer, which is due within the request's
            // consent window and then `session_setup::OFFER_WAIT`.
            setups.store(
                session_id,
                SessionSetup {
                    codec: PendingCodec {
                        chosen: chosen.clone(),
                        browser_caps: Some(browser_caps.clone()),
                    },
                    transport: negotiated_transport.clone(),
                    chroma: chroma_pref.clone(),
                    chunk_framing: chunk_framing.unwrap_or(false),
                    audio: audio_negotiated,
                    permissions,
                    // P6 — controller name (participants rail / ghost labels) +
                    // the device policy's input arbitration mode.
                    meta: (
                        controller_name.clone(),
                        input_mode,
                        asking_org.clone(),
                        Some(RecordMeta {
                            controller_user_id,
                            prompt_window: record_prompt_window,
                        }),
                        rc_overlay.clone(),
                        // FR-101 P4b-2 — `None` from an older server: no limit.
                        idle_secs,
                        // FR-99 P3b — `None` from an older server: no ask.
                        lock_on_end,
                        // FR-135 §7.1 — resolved here, from this process's keys.
                        None,
                    ),
                },
                setup_wait(Some(consent_timeout_secs)),
                std::time::Instant::now(),
            );
            // FR-43 P2b-3 — hand the SAME resolved values to the GUI worker, if
            // one is attached. `Request` is not delegated (consent and the
            // upstream reply belong to the daemon, which is the enrolled
            // identity), but everything it resolves here is consumed by the
            // `SdpOffer` handler — which IS delegated. Without this the worker
            // defaults all seven, and the one that matters silently is
            // `transport`: `None` means the legacy RTP track, so a browser that
            // negotiated `data-channel-h264` gets a black screen while the
            // agent happily encodes into a pipe nobody reads.
            //
            // FR-85 P1e-mac — sent HERE, after the consent mode is resolved, so
            // the record context travels with the rest: a supervised Mac's
            // worker is the half that records, and without it every delegated
            // session's `record` channel refused `unavailable`. Still ahead of
            // the offer that consumes it (the server sends that only after this
            // request is answered), on the same ordered channel.
            //
            // FR-43 P3b — for the org that asked: the host notes it, and hands
            // this session's later messages, and returns its replies, for that
            // org alone.
            if let Some(delegate) = delegate {
                let sent = delegate.send_params(
                    crate::delegate::org_key(ctx.is_primary, &ctx.label),
                    crate::delegate::DelegateFrame::SessionParams(Box::new(
                        crate::delegate::SessionParams {
                            session_id: session_id.to_hex(),
                            codec: chosen.clone(),
                            transport: negotiated_transport.clone(),
                            chroma: chroma_pref.clone(),
                            chunk_framing: chunk_framing.unwrap_or(false),
                            audio: audio_negotiated,
                            permissions,
                            controller_name: controller_name.clone(),
                            input_mode,
                            asking_org: asking_org.clone(),
                            record: Some(crate::delegate::DelegatedRecord {
                                controller_user_id: controller_user_id.to_hex(),
                                prompt_window_ms: record_prompt_window
                                    .map(|w| u64::try_from(w.as_millis()).unwrap_or(u64::MAX)),
                            }),
                            rc_overlay: Some(rc_overlay.clone()),
                            // FR-101 P4b-2 — the worker keeps the idle limit.
                            idle_secs,
                            // FR-99 P3b — and takes the lock ask into the lock:
                            // the session goes live in its process.
                            lock_on_end,
                            // FR-135 §7.1 — and this daemon's legacy entries,
                            // which a push to its row put in force here but
                            // not in the worker that builds the peer.
                            media_legacy: remote_cfg.media_legacy_for_delegate(),
                            // FR-138 P2b (A2) — this session will be claimed through
                            // this loop's control-socket loss: a window open (P4-0,
                            // not the switch alone), a worker that said
                            // `keep-delegated`, and never an external session.
                            keepable: crate::delegate::session_keepable(
                                peers.window_open(),
                                delegate.worker_keeps(),
                                external_consent.is_some(),
                            ),
                        },
                    )),
                );
                if !sent {
                    // No worker, or its queue is full. Not fatal — the daemon
                    // still serves the session itself, which on macOS means a
                    // blank screen but a working, terminable session. #4543 —
                    // with no worker, a one-row Mac's daemon holds them: they
                    // cross with the offer if one has attached by then.
                    tracing::debug!(%session_id, "no worker to hand session params to");
                }
            }
            let session_hex = session_id.to_hex();
            // Phase 4 — Email/Push are OWNER-side modes: the SERVER obtains
            // consent from the device owner (email link / push), so the agent
            // must NOT decide — no prompt, no `.pending`, no `rc:consent`. It
            // just waits; when the owner approves, the server sends `rc:ready`,
            // the controller offers, and the agent builds the peer from the
            // session's setup kept above.
            //
            // ⚠️ FR-52 P4 — never for an external session, whatever the server
            // says: the device decides that one itself, and an offer it did
            // not consent to is refused at `check_offer`.
            let owner_side_consent = external_consent.is_none()
                && matches!(
                    consent_mode,
                    Some(roomler_ai_remote_control::models::ConsentMode::Email)
                        | Some(roomler_ai_remote_control::models::ConsentMode::Push)
                );
            // Phase 3 — when this session will PROMPT on the host, drop a
            // `.pending` marker so the tray can pop a rich Approve/Deny modal
            // (the agent→tray signal). Auto grants + owner-side modes write
            // nothing. The broker's poll loop removes it when the decision
            // resolves. Best-effort; a failure falls back to the CLI path.
            //
            // FR-27 — whether the marker landed is REMEMBERED. It is the only
            // prompt surface this daemon has besides the CLI, so a failure to
            // write it means no human can ever be asked, and that has to reach
            // the controller as "nobody could be asked" rather than as a deny.
            let will_prompt = !owner_side_consent
                && matches!(effective_mode, crate::consent::Mode::Prompt { .. });
            // ⚠️ Armed before anything shows it (#3442), and here on the WS
            // loop, not inside the task below (#1632). `request_with_mode`
            // registers the session as pending synchronously, so an answer
            // counts from the moment the panel, the marker, a companion this
            // may have to start (up to 3 s) or a notification shows the
            // question, and a `Terminate` that is the very next frame this
            // loop reads finds the prompt whether or not the task has been
            // polled yet. (A spawned task has no ordering guarantee against
            // the loop that spawned it.) Armed after the show, an answer given
            // while the surfaces went up was refused. The prompt starts its
            // clock at its first look, in the task, which looks at once since
            // #4000: the window runs from the request. Owner-side consent asks
            // nobody here, and auto-grant arms nothing: its answer is ready at once.
            let prompt = (!owner_side_consent)
                .then(|| consent_broker.request_with_mode(&session_hex, effective_mode));
            // #3857, #3888 — what the consent task below finishes for a
            // prompt: the native panel's verdict, whether the marker landed,
            // the companion's start this loop started if no panel is up, and
            // the marker's word for a notification once one is up.
            let mut surfaces = None;
            if will_prompt {
                // FR-27 — NATIVE surface first, companion as the fallback.
                //
                // The native panel is drawn by the daemon itself, so it needs
                // no second process running, no login-session plumbing and no
                // IPC. It exists on Windows (capture-excluded), on X11, and on
                // macOS; it does NOT exist on a headless host, under GNOME/KDE
                // Wayland (neither exposes `wlr-layer-shell` to arbitrary
                // clients), or in a build without the per-OS feature — and
                // `show_prompt` says which by returning false.
                //
                // FR-52 P4 — an external request says so in its TITLE, not
                // only in the org line: the controller's name is whatever
                // they chose to call themselves, and the one fact the person
                // at the machine must not miss is that they are not a
                // colleague.
                let (prompt_title, prompt_detail) = if external_consent.is_some() {
                    (
                        crate::extauth::EXTERNAL_PROMPT_TITLE,
                        crate::extauth::EXTERNAL_PROMPT_DETAIL,
                    )
                } else {
                    ("Remote control request", "")
                };
                // FR-99 — a grant that may cover the screen says so, on every
                // surface, in the line the person reads before deciding; and
                // only when this device would act on it.
                let privacy_line = crate::privacy::consent_line(
                    permissions,
                    crate::privacy::device_allowed(),
                    crate::privacy::curtain_possible(),
                )
                .unwrap_or_default()
                .to_string();
                // FR-101 P2b — and the features the person is asked about, by
                // name: approving the session is what grants them. One line
                // each; the native panel's detail box holds two.
                //
                // FR-52 P4 — an outsider's line comes LAST: the title already
                // says they are from outside the organization, while the lines
                // above it name what approving grants, which a two-line box
                // must not be the one to cut.
                let privacy_line = [privacy_line.as_str(), features_line.as_str(), prompt_detail]
                    .into_iter()
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let view = crate::indicator::PromptView {
                    session_hex: session_hex.clone(),
                    title: prompt_title.into(),
                    lead: format!("{controller_name} is requesting to control this device."),
                    detail: privacy_line.clone(),
                    permissions: permissions.wire_names(),
                    org: asking_org.clone().unwrap_or_default(),
                    expires_at: std::time::Instant::now() + host_window,
                };
                // FR-149 P1 — on a one-row Mac's root daemon, the screen
                // worker's panel first, `PANEL_WITHIN` at most: the wait
                // #4063's probe had here, never added to it.
                let shown = indicator.show_prompt(view.clone()).await;
                let native = shown.native;
                let prompt = crate::consent::PendingPrompt {
                    kind: crate::consent::PromptKind::RemoteControl,
                    asked_by: &controller_name,
                    permissions: permissions.wire_names(),
                    detail: privacy_line,
                    // The marker is written EITHER WAY — it is the
                    // machine-readable record that a decision is outstanding,
                    // and `roomlerd consent --list` must show a
                    // natively-prompted session too. This field is what stops
                    // the companion from ALSO popping a panel and asking the
                    // same question twice.
                    surface: if native {
                        crate::consent::PromptSurface::Native
                    } else {
                        crate::consent::PromptSurface::Companion
                    },
                    // Multi-org — the desktop modal renders this so the
                    // operator can tell WHICH organization is asking. On a
                    // device enrolled in two orgs, "Alice wants to control
                    // this machine" is not enough to decide on. Absent for a
                    // single-org device (nothing useful to add).
                    org: asking_org.clone().unwrap_or_default(),
                    timeout: host_window,
                };

                let mut marker = true;
                // FR-149 P1 — and read on the session panel's books after it
                // (`session_panel::write_marker`).
                if let Err(e) = crate::indicator::session_panel::write_marker(
                    consent_broker,
                    &session_hex,
                    &prompt,
                    &shown,
                ) {
                    // Only fatal to the SURFACE when the companion was the
                    // plan: with a native panel already up, a human can still
                    // answer — the marker's loss costs the CLI listing, not
                    // the prompt (`rc_surfaces_up`).
                    marker = false;
                    tracing::warn!(session = %session_hex, %e, native, "could not write the .pending consent marker");
                }

                let mut behind = None;
                let mut mark_up: Option<Box<dyn FnOnce() + Send>> = None;
                if !native {
                    // FR-27 — the marker only helps if something is READING it.
                    // Nothing used to start the companion, so a device set to
                    // "Prompt on host" whose operator had quit the menu-bar app
                    // showed nothing, waited out its window, and reported a deny.
                    //
                    // Its verdict is what separates "nobody answered" from
                    // "there is nobody to ask, and there never was" — two
                    // outcomes with different fixes, and the caller cannot tell
                    // them apart afterwards. Bounded so a wedged `launchctl` /
                    // `systemd-run` cannot eat the prompt window; a timeout
                    // means we could not confirm a surface, which is the same
                    // answer as not having one.
                    //
                    // #3888 — STARTED here; the consent task's surfaces read its
                    // verdict, then put up FR-93 P6f's notification where the
                    // companion cannot show the question (#3857), beside the
                    // prompt's window, which since #4000 waits for neither. The
                    // start asks logind, the process list or launchd; we read on.
                    // #4000 — the window's end: a marker rewritten later keeps it.
                    let ends = view.expires_at;
                    behind = Some((crate::companion::start_for_prompt().await, view));
                    // The marker says so once a notification is up.
                    mark_up = marker.then(|| {
                        let (broker, hex) = (consent_broker.clone(), session_hex.clone());
                        let (asked_by, permissions, detail, org) = (
                            controller_name.clone(),
                            prompt.permissions.clone(),
                            prompt.detail.clone(),
                            prompt.org.clone(),
                        );
                        Box::new(move || {
                            let shown = crate::consent::PendingPrompt {
                                kind: crate::consent::PromptKind::RemoteControl,
                                asked_by: &asked_by,
                                permissions,
                                detail,
                                org,
                                timeout: ends.saturating_duration_since(std::time::Instant::now()),
                                surface: crate::consent::PromptSurface::Notification,
                            };
                            if let Err(e) = broker.write_prompt_while_asking(&hex, &shown) {
                                tracing::warn!(session = %hex, %e, "could not mark the consent prompt as shown by a notification");
                            }
                        }) as Box<dyn FnOnce() + Send>
                    });
                }
                surfaces = Some(RcSurfaces {
                    shown,
                    marker,
                    behind,
                    mark_up,
                });
                // FR-34 — a LOCKED host has the panel on the (currently
                // invisible) secure desktop, so the operator must UNLOCK the
                // machine before they can see and approve it. That is the
                // sound flow (unlock proves presence, then approve; 5-minute
                // window since P4) — but the controller has no way to know it
                // is locked, so its "awaiting consent" wait looks like a hang.
                // Tell it. Advisory + best-effort; off Windows only a Mac's
                // lock hint can say locked, so this only fires where a lock
                // screen hides the panel.
                // FR-34 P3b — detect the lock from the SERVICE context.
                // This consent code runs on the SCM service window
                // station (the daemon only switches to WinSta0
                // per-session, when input is wired, AFTER consent), so
                // the `OpenInputDesktop`-based desktop probe reads
                // the service station's own `Default` and ALWAYS reports
                // Unlocked here — the emit could never fire on a
                // perMachine/SYSTEM host (field-confirmed on CORPLAP-1,
                // 0.4.22). WTS answers about the console session directly,
                // from any station. FR-164 — the one answer every caller
                // reads (`lock_state::console_lock`): WTS first, the desktop
                // name (right for a perUser/attended daemon already on
                // WinSta0) only where WTS cannot answer. When neither can,
                // no notice: it is advisory. FR-164 P2a — read on a task of
                // its own ([`tell_if_locked`]): this loop goes on at once.
                tell_if_locked(
                    crate::lock_state::console_lock_soon(crate::lock_state::Caller::Consent),
                    outbound_tx.clone(),
                    session_id,
                    session_hex.clone(),
                );
            }
            if let Some(prompt) = prompt {
                // FR-52 P4 — only an external session carries the config in.
                let external_cfg = external_consent.map(|_| remote_cfg.clone());
                // #4016 — whether a surface was asked at all: an auto-grant
                // asks none, and its answer is ready at once.
                let surfaces_asked = surfaces.is_some();
                let surfaces_up = rc_surfaces_verdict(
                    surfaces,
                    indicator.clone(),
                    consent_broker.clone(),
                    session_hex.clone(),
                    outbound_tx.clone(),
                );
                tokio::spawn(rc_consent_task(
                    prompt,
                    surfaces_up,
                    surfaces_asked,
                    indicator.clone(),
                    outbound_tx.clone(),
                    session_id,
                    session_hex,
                    external_cfg,
                    effective_mode,
                ));
            } else {
                info!(
                    %session_id, ?consent_mode,
                    "owner-side consent (email/push) — agent waits for the server to resolve"
                );
            }
        }

        ServerMsg::SdpOffer {
            session_id,
            sdp,
            ice_servers,
            // FR-52 P4 — already judged, ahead of the delegation branch.
            extauth_mac: _,
            // FR-100 P1b — already noted there too, for the answer's signature.
            peer_auth: _,
        } => {
            info!(%session_id, sdp_len = sdp.len(), "rc:sdp.offer — received");

            // #4690 — the setup the session's request left, on this control
            // connection or an earlier one. An offer for a session the device
            // holds no setup for is refused here, before any peer is built or
            // replaced and before this arm uses its SDP (only the checks every
            // offer meets ahead of the delegation gate have read it): a peer
            // is built only from what a request resolved.
            let Some(setup) = setups.for_offer(&session_id, std::time::Instant::now()) else {
                warn!(
                    %session_id,
                    "rc:sdp.offer — no request for this session; refusing"
                );
                let _ = reply_for_session(
                    ws,
                    delegated,
                    &ClientMsg::Terminate {
                        session_id,
                        reason: EndReason::Error,
                        limit: Some(LIMIT_NO_REQUEST.to_string()),
                    },
                )
                .await;
                return Ok(());
            };

            // Build a fresh peer for this session. If an old one somehow
            // exists (controller retry?), close it first so the browser sees
            // a clean answer.
            if let Some(old) = peers.take(&session_id, "replaced_by_offer") {
                // #3451 — said BEFORE the close: the old peer's `record`
                // channel ending is not the session's end, and a recording
                // launching for it carries on under the new peer.
                //
                // ⚠️ Only when the new peer carries the recording (#3468, from
                // review): RECORD in the session's grant and a record context,
                // both in the setup this offer is built from (#4690). The hub
                // forwards one offer per session (`admit_offer`). Not said,
                // the old channel's end is the session's end for the recording.
                #[cfg(feature = "recording")]
                if reoffer_carries_record(&setup) {
                    crate::recording::remote::peer_replaced(session_id);
                }
                // FR-101 P3 — the session goes on under a new peer, and the
                // old one's drop forgets its counters: carry the transfer
                // readings across, so the cumulative tallies never go back.
                let carried = crate::session_telemetry::counters(session_id).take_transfers();
                // FR-132 P1 — and the decode-error count, for the same reason.
                let carried_decode_errors =
                    crate::session_telemetry::counters(session_id).decode_errors();
                close_within_budget(old.close(), session_id, "replaced_by_offer").await;
                drop(old);
                crate::session_telemetry::counters(session_id).carry_transfers(carried);
                crate::session_telemetry::counters(session_id)
                    .carry_decode_errors(carried_decode_errors);
            }

            // Read back what `rc:session.request` picked. Y.3: the transport too.
            let (chosen_codec, negotiated_transport) = picks_for_the_offer(
                &setup,
                session_id,
                // #3439 — never a wait on the probe inside this loop.
                crate::encode::caps::answer_now,
            );
            // #2231 — the RTP video track's codec, read from this offer: on a
            // DataChannel transport it moves to VP8 when the browser cannot
            // take the pump's codec, so the answer does not fail on a track
            // that will never carry a frame.
            let track_codec =
                crate::peer::rtp_track_codec(&chosen_codec, negotiated_transport.as_deref(), &sdp);
            // The rest of the session's setup. rc.62 — the chroma override:
            // `None` → AgentPeer falls back to the `ROOMLERD_VP9_CHROMA`
            // default. FR-17 — whether this controller parses the framed
            // DataChannel format. The opt-in audio, and the grant the peer's
            // channels enforce, both after the session policy (FR-101 P2b).
            let SessionSetup {
                chroma: chroma_pref,
                chunk_framing,
                audio: audio_enabled,
                permissions,
                meta,
                ..
            } = setup;
            // P6 — controller name + policy input mode for the arbiter
            // registration. #1882 — and the overlay decision. FR-101 P4b-2 —
            // and the idle limit. FR-99 P3b — and the lock ask.
            #[cfg_attr(not(feature = "recording"), allow(unused_variables))]
            let (
                controller_name,
                input_mode,
                asking_org,
                record_meta,
                rc_overlay,
                idle_secs,
                lock_ask,
                delegated_media_legacy,
            ) = meta;
            info!(
                %session_id,
                codec = %chosen_codec,
                transport = ?negotiated_transport,
                chroma = ?chroma_pref,
                chunk_framing,
                audio = audio_enabled,
                permissions = %permissions.wire_names(),
                controller = %controller_name,
                input_mode = ?input_mode,
                idle_secs = ?idle_secs,
                lock_on_end = ?lock_ask,
                "rc:sdp.offer — the peer is built from the session's setup"
            );
            // FR-128 — an `auto` session decides HERE, at its offer, in the
            // process that builds the peer (a delegated GUI worker runs this
            // handler too): one LocalAPI lookup, bounded at 400 ms. The peer
            // then sees a plain on/off, filtered exactly as ever.
            let rc_overlay = rc_overlay.decide(session_id, &ice_servers).await;
            // FR-27 follow-up — capture what the "Being viewed by" banner needs
            // BEFORE `controller_name` is moved into `AgentPeer::new` below.
            // The banner is raised once the peer is established (after
            // `handle_offer`), not at request time. `permissions` is Copy.
            let banner_name = controller_name.clone();
            let banner_org = asking_org.unwrap_or_default();

            // #2251 — on the RTP transport the track IS the picture, so an
            // offer that carries none of its codec cannot be answered: that
            // `create_answer` failed below, the session ended as a bare
            // `Error`, and the viewer asked again into the same failure.
            // Refuse before building the peer, naming the cause the viewer
            // reads as final. The session ends here, and its setup with it below.
            if crate::peer::rtp_track_unanswerable(
                &track_codec,
                negotiated_transport.as_deref(),
                &sdp,
            ) {
                warn!(
                    %session_id,
                    codec = %track_codec,
                    offered = ?crate::peer::offered_video_codecs(&sdp),
                    "rc:sdp.offer — the browser offers no codec the RTP track can send; refusing"
                );
                let _ = reply_for_session(
                    ws,
                    delegated,
                    &ClientMsg::Terminate {
                        session_id,
                        reason: EndReason::Error,
                        limit: Some(LIMIT_NO_COMMON_CODEC.to_string()),
                    },
                )
                .await;
                // #3468, from review — the session ends here, for a recording it held too.
                #[cfg(feature = "recording")]
                crate::recording::remote::session_ended(session_id);
                // #4690 — and its setup goes with it.
                setups.end(&session_id);
                return Ok(());
            }

            // FR-135 §7.1 — which media paths this session runs, old or new:
            // the ONE read of `rc_media_legacy` and `rc_media_canary`, so the
            // session never changes path mid-flight and a push applies from the
            // next session. One log line when either key spoke, none otherwise.
            let media_paths = remote_cfg.media_paths_with(delegated_media_legacy.as_deref());
            media_paths.log(session_id);
            // FR-138 — a session this connection may keep through its loss
            // holds one sender for everything (its link), which the table
            // points at each new connection. A delegated session keeps the
            // road it was handed, and with the switch off every session takes
            // this connection's sender, as before. FR-138 P2b (B3) — one the
            // daemon will claim is built on a GUI worker's delegated table,
            // and its link points at the delegation channel.
            let link = (peers.keeps_sessions() && (delegated.is_none() || peers.is_worker()))
                .then(|| peers.link(session_id, delegated.unwrap_or(outbound_tx)));
            let session_tx = link.as_ref().map_or_else(
                || delegated.unwrap_or(outbound_tx).clone(),
                crate::session_table::SessionLink::sender,
            );
            let peer = match AgentPeer::new(
                session_id,
                &ice_servers,
                // FR-43 P2b-2 — THE seam. Everything this peer later emits
                // (ICE, `SessionStats`, its own `Terminate`) leaves through
                // the sender it is constructed with, so a delegated session
                // needs exactly one decision, taken once, here. Nothing
                // downstream has to know it is delegated.
                session_tx.clone(),
                encoder_preference,
                chosen_codec,
                track_codec,
                negotiated_transport,
                chroma_pref,
                chunk_framing,
                audio_enabled,
                permissions,
                controller_name,
                input_mode.map(|m| {
                    match m {
                        roomler_ai_remote_control::models::InputMode::Free => "free",
                        roomler_ai_remote_control::models::InputMode::Exclusive => "exclusive",
                    }
                    .to_string()
                }),
                rc_overlay,
                // FR-93 P6c — where the media pump ends this session when the
                // person at the screen stops the share with the desktop's own
                // control: the same kill path as their Disconnect.
                indicator.sessions().clone(),
                // FR-102 P9d — so this peer's carrier observation signals the
                // loop that holds it (the clone drops with the peer).
                carrier_ready_tx.clone(),
                media_paths,
                // #4611 — every interface, as `OrgCtx::primary`/`secondary`
                // set it; loopback only in a test that asked for it.
                ctx.rc_gather,
            )
            .await
            {
                Ok(p) => p,
                Err(e) => {
                    warn!(%session_id, %e, "AgentPeer::new failed; terminating");
                    let _ = reply_for_session(
                        ws,
                        delegated,
                        &ClientMsg::Terminate {
                            session_id,
                            reason: EndReason::Error,
                            limit: None,
                        },
                    )
                    .await;
                    // #3468, from review — the session ends here, for a recording it held too.
                    #[cfg(feature = "recording")]
                    crate::recording::remote::session_ended(session_id);
                    // #4690 — and its setup goes with it.
                    setups.end(&session_id);
                    return Ok(());
                }
            };

            // FR-85 P3b — the `record` channel's context, BEFORE the answer:
            // a channel cannot open until the offer is answered, so it can
            // never see this unset. P1e-mac: on a supervised Mac's worker, a
            // delegated session's context came from the daemon
            // (`SessionParams.record`), and the consent broker, indicator and
            // companion are THIS process's — the person's own, in their GUI
            // session. Only a daemon older than P1e-mac sends none, and the
            // channel then refuses `unavailable`.
            // FR-148 P1 — the controlling user names the pair memory's key, set
            // before the answer as the contexts below are.
            if let Some(meta) = record_meta {
                peer.set_pair_user(meta.controller_user_id);
            }
            #[cfg(feature = "recording")]
            if let Some(meta) = record_meta {
                peer.set_record_ctx(crate::recording::remote::SessionCtx {
                    session_id,
                    controller_user_id: meta.controller_user_id,
                    controller_name: banner_name.clone(),
                    org: banner_org.clone(),
                    prompt_window: meta.prompt_window,
                    consent: consent_broker.clone(),
                    indicator: indicator.clone(),
                    outbound: session_tx.clone(),
                    companion: crate::recording::remote::Companion::System,
                });
            }

            // FR-99 P1b — the `privacy` channel's context, BEFORE the answer
            // for the same reason. The curtain is THIS process's overlay: the
            // one in the console session, whose screen it covers.
            peer.set_privacy_ctx(crate::privacy::PrivacyCtx {
                session_id,
                controller_name: banner_name.clone(),
                host: std::sync::Arc::new(indicator.clone()),
                possible: crate::privacy::curtain_possible,
                // P1d — reported on THIS connection: the session belongs to
                // the org that asked, and the server looks it up there.
                report: crate::privacy::Reporter {
                    outbound: session_tx,
                    tenant_id: tenant_id.to_string(),
                    ledger: crate::privacy::ledger(),
                },
                // P4 — the host's speakers, muted while the curtain is up.
                mute: crate::host_mute::host_mute(),
            });

            let answer_sdp = match peer.handle_offer(sdp).await {
                Ok(s) => s,
                Err(e) => {
                    warn!(%session_id, chain = ?e, "handle_offer failed; terminating");
                    close_within_budget(peer.close(), session_id, "offer_failed").await;
                    let _ = reply_for_session(
                        ws,
                        delegated,
                        &ClientMsg::Terminate {
                            session_id,
                            reason: EndReason::Error,
                            limit: None,
                        },
                    )
                    .await;
                    // #3468, from review — the session ends here, for a recording it held too.
                    #[cfg(feature = "recording")]
                    crate::recording::remote::session_ended(session_id);
                    // #4690 — and its setup goes with it.
                    setups.end(&session_id);
                    return Ok(());
                }
            };

            // FR-52 P4 — an external session's answer carries a MAC over THIS
            // device's DTLS certificate, which the browser checks before it
            // trusts the transport: whoever relays the signalling cannot stand
            // in for the device. Sealed before the banner goes up, because an
            // answer that cannot be sealed ends the session instead. (A GUI
            // worker holds no binding, so its answers go up unsealed and the
            // root daemon seals them on the way out — `seal_outbound`.)
            let extauth_mac = match crate::extauth::seal_answer(remote_cfg, session_id, &answer_sdp)
            {
                crate::extauth::Seal::Ordinary => None,
                crate::extauth::Seal::Sealed(mac) => Some(mac),
                crate::extauth::Seal::Refused(why) => {
                    warn!(%session_id, why, "external session: answer withheld; ending the session");
                    let _ = tokio::time::timeout(PEER_CLOSE_BUDGET, peer.close()).await;
                    crate::extauth::end_session(remote_cfg, session_id);
                    let _ = reply_for_session(
                        ws,
                        delegated,
                        &ClientMsg::Terminate {
                            session_id,
                            reason: EndReason::AgentHangup,
                            limit: None,
                        },
                    )
                    .await;
                    // #3468, from review — the session ends here, for a recording it held too.
                    #[cfg(feature = "recording")]
                    crate::recording::remote::session_ended(session_id);
                    // #4690 — and its setup goes with it.
                    setups.end(&session_id);
                    return Ok(());
                }
            };
            // FR-138 D3 — an external session is never kept.
            let external = extauth_mac.is_some();
            // FR-100 P1b — and an in-org session's answer is signed with this
            // enrollment's device key when its offer asked (a nonce). Unsigned
            // otherwise: nothing to sign against, or no key kept. A GUI worker
            // finds nothing noted here and holds no key, so its answer goes up
            // unsigned and the daemon signs it on the way out
            // (`peer_auth::sign_outbound`).
            let peer_auth = crate::peer_auth::sign_answer(
                remote_cfg.peer_auth_offers(),
                remote_cfg.config_path(),
                tenant_id,
                &agent_cfg.agent_id,
                session_id,
                &answer_sdp,
            );
            // FR-100 P1c — and what the device concluded about the browser
            // that offered it, for the hub to record: an outsider's session
            // (sealed above) by FR-52's MAC, an in-org one by its offer.
            let peer_auth_verdict = crate::peer_auth::answer_verdict(
                remote_cfg.peer_auth_offers(),
                remote_cfg.peer_auth_policy(),
                session_id,
                extauth_mac.is_some(),
            );

            // FR-27 follow-up — the session is now established (peer built,
            // answer ready): raise the "Being viewed by …" notice. On Windows
            // that is the overlay's border and badge; on every platform the
            // session enters the LocalAPI session registry, whose banner and
            // Disconnect the desktop companion shows. Deferred to here from
            // request time so it never shows while consent is still pending —
            // "Being viewed by X" is only true once pixels actually flow.
            // FR-99 P3b, FR-164 — the start first, with the device's lock ask
            // and `auto`'s reading off the runtime: `show_session_full` takes it.
            crate::lock_on_end::read_start(session_id, lock_ask).await;
            indicator.show_session_full(
                session_id,
                banner_name,
                permissions.wire_names(),
                banner_org,
            );

            if let Err(e) = reply_for_session(
                ws,
                delegated,
                &ClientMsg::SdpAnswer {
                    session_id,
                    sdp: answer_sdp,
                    extauth_mac,
                    peer_auth,
                    peer_auth_verdict,
                },
            )
            .await
            {
                // The answer never left, so nobody will connect to this peer,
                // and it is in no session table yet: close it here
                // (dropping a WebRTC peer frees none of its sockets) and take
                // down the banner just raised for it (found in review).
                // FR-99 P3: a session that never went live has no say in
                // locking the screen.
                crate::lock_on_end::session_aborted(session_id);
                indicator.hide_session(session_id.to_hex());
                close_within_budget(peer.close(), session_id, "answer_send_failed").await;
                // #3468, from review — the session ends here, for a recording it held too.
                #[cfg(feature = "recording")]
                crate::recording::remote::session_ended(session_id);
                // #4690 — and its setup goes with it.
                setups.end(&session_id);
                return Err(ConnectError::Transient(e.context("sending answer")));
            }
            // FR-101 P4b-2 — the session is live: its idle limit runs from
            // here, not from the request (consent can take minutes). The
            // watcher stops with the peer; at the limit it hands the session
            // to this loop's `idle_rx`, which ends it as the host's
            // Disconnect does. A re-offer for the session builds a new peer
            // and arms a new watcher; the old one stopped with the old peer.
            if let Some(secs) = idle_secs.filter(|s| *s > 0) {
                let (session_end, control) = peer.idle_handles();
                crate::session_idle::arm(
                    session_id,
                    Duration::from_secs(u64::from(secs)),
                    session_end,
                    control,
                    idle_tx.clone(),
                );
            }
            peers
                .insert(session_id, peer, link.filter(|_| !external))
                .await;
            // 2026-07-27 — first live session engages the GPU-clock pin
            // (opt-in, `ROOMLERD_GPU_CLOCK_PIN`; no-op otherwise).
            crate::gpu_clock::on_sessions_changed(peers.len());
            info!(%session_id, "rc:sdp.answer sent; peer is live");
        }

        ServerMsg::Ice {
            session_id,
            candidate,
        } => {
            if let Some(peer) = peers.get(&session_id) {
                if let Err(e) = peer.add_remote_candidate(candidate).await {
                    debug!(%session_id, %e, "add_remote_candidate failed");
                }
            } else {
                debug!(%session_id, "ICE for unknown session; buffering not yet supported");
            }
        }

        // ⚠️ `WARN [] failed to handle_inbound: ErrChunk` immediately BEFORE
        // this line is EXPECTED and benign — it is the teardown, not a fault.
        // The controller hangs up, DTLS goes away, and a final in-flight SCTP
        // packet fails to parse on the way out. Measured on a macOS host
        // 2026-08-24: 14/14 occurrences were followed by this `Terminate`
        // (`reason=ControllerHangup`) within ~25 ms, and NO session ended
        // without one. It is emitted by `webrtc_sctp::association` with an
        // EMPTY name (`[]`), so it carries no `session_id` and reads as
        // unattributable — which is exactly why it invites a wrong story.
        // (It cost one: "sessions die at ~7 s" — they did not; those sessions
        // were disconnected by hand while a healthy one in the same log ran to
        // 8160 frames / 75 MB.)
        //
        // ⚠️ Do NOT "fix" it by filtering `webrtc_sctp::association` — a
        // grep for ErrChunk otherwise lands only on the CHUNKING story
        // (`clipboard.rs` rc.44, `useRemoteControl.ts` rc.23: a single SCTP
        // message ≥ the 65536 `max_message_size` default), and that same warn
        // was the ONLY signal for both of those real bugs, which dropped data
        // silently otherwise. Mid-session it means something; here it does not.
        // Distinguish by what follows: a teardown line, or nothing.
        ServerMsg::Terminate {
            session_id,
            reason,
            limit,
        } => {
            info!(%session_id, ?reason, ?limit, "session terminated by server");
            // A consent prompt still standing for this session was already
            // withdrawn above, ahead of the delegation gate (#1632) — this arm
            // does not run on a delegated session, and the prompt is ours
            // either way.
            //
            // FR-85 P3b-3 — said BEFORE the close: a close that overruns its
            // budget never reaches the `record` channel, which would then
            // stay open and its recording undetached for good. (On a supervised
            // Mac this arm runs in the WORKER for a delegated session, where
            // its recording lives — P1e-mac.)
            #[cfg(feature = "recording")]
            crate::recording::remote::session_ended(session_id);
            // FR-138 — a kept session too: the server refused its claim.
            if let Some(peer) = peers.take(&session_id, "terminate") {
                // FR-101 P3 — the audit's last sample, before the close.
                if let Some(stats) = final_session_stats(session_id, &peer).await
                    && let Err(e) = reply_for_session(ws, delegated, &stats).await
                {
                    debug!(%session_id, %e, "final session stats send failed");
                }
                // FR-138 P2a-2 (C1) — with a window open (P4-0), or on a GUI
                // worker's delegated table, the viewer hears the end peer to
                // peer first: it may not have rejoined since a resume, and a
                // bare close reads as a drop it redials. Else closed here.
                peers
                    .close_terminated(
                        peer,
                        session_id,
                        &reason,
                        limit.as_deref(),
                        host_disconnect_grace(),
                    )
                    .await;
            }
            // 2026-07-27 — last session gone → release the GPU-clock pin
            // (Drop resets the locked clocks).
            crate::gpu_clock::on_sessions_changed(peers.len());
            // #4690 — its setup went ahead of the delegation gate, with its
            // binding, whichever process served the session.
            // (FR-52 P4 — an external session's binding already ended ahead
            // of the delegation branch, which a delegated Terminate never
            // gets past.)
            indicator.hide_session(session_id.to_hex());
        }

        ServerMsg::Error {
            session_id,
            code,
            message,
            open_nonce: _,
        } => {
            warn!(?session_id, %code, reason = %message, "server-side rc error");
        }

        // rc.53: server has decided this WS is over. Tear down every
        // peer cleanly (so the controller side gets clean ICE-restart
        // hints rather than a 10-30 s silence-detect) and surface the
        // reason via a typed ConnectError so the outer `run()` loop
        // can decide between fatal exit (`AgentDeleted` /
        // `PolicyRejected`) and back-off-with-escalation
        // (`ReplacedByNewerConnection`).
        //
        // The teardown invariant lives HERE — not in `run()` — because
        // the existing `connect_once` exit paths only run cleanup at
        // explicit `return` sites and the `?` propagation of this
        // arm's Err would otherwise SKIP the session table's close. SM-1b
        // (delete-agent-with-active-session) checks this invariant
        // explicitly.
        ServerMsg::Goodbye { reason, message } => {
            // #1750 — a secondary org's `run()` arm reports every goodbye
            // reason itself (one WARN), so here it is DEBUG; the primary is
            // unchanged.
            if ctx.is_primary {
                tracing::error!(
                    ?reason,
                    detail = %message,
                    "server-side rc:goodbye received — stopping current session loop"
                );
            } else {
                tracing::debug!(
                    org = %ctx.label,
                    ?reason,
                    detail = %message,
                    "server-side rc:goodbye received — stopping this org's session loop"
                );
            }
            peers.end_connection(ConnExit::Goodbye).await;
            close_all_tunnel_peers(tunnel_peers, ConnExit::Goodbye).await;
            // FR-158 P3a — a goodbye keeps no tunnel session either.
            kept_quic_peers.end_all(tunnel_quic_peers, ConnExit::Goodbye);
            close_all_tunnel_quic_peers(tunnel_quic_peers).await;
            // #4690 — a goodbye that removes this device ends its standing:
            // every session ends, and every setup goes with it. A connection
            // the server replaced keeps the setups of the sessions still
            // waiting for their offer, for the next connection; `run` drops
            // those of the sessions whose peers this exit closed.
            if !matches!(reason, AgentCloseReason::ReplacedByNewerConnection) {
                setups.clear();
            }
            // #4774 — then the socket ends with a close frame before the loop
            // leaves, as at a shutdown or a sleep, within `WS_SEND_TIMEOUT`.
            // The error says what comes next, whatever the close did: a
            // removed or refused device stops (exit 7 on the primary), and a
            // connection a newer one replaced backs off. Before, the loop left
            // without one, and the pod read the socket's end as a failed read
            // (`cause=error kind=eof`).
            return Err(end_on_goodbye(ws, reason, message).await);
        }

        // Controller-oriented messages shouldn't reach us.
        ServerMsg::Ready { session_id, .. }
        | ServerMsg::SessionCreated { session_id, .. }
        | ServerMsg::SdpAnswer { session_id, .. } => {
            debug!(%session_id, "unexpected controller-side msg on agent socket");
        }
        ServerMsg::Pong { .. } => {}

        // FR-138 — how long this device may keep a live session through the
        // loss of its control socket, from the server this connection speaks
        // to; 0 withdraws it. The table caps it at two minutes.
        ServerMsg::AgentResumeWindow { secs } => {
            peers.set_window(secs);
        }
        // FR-158 P3a — how long this device may keep the quic-v1 tunnel
        // sessions it serves as their exit through the loss of its control
        // socket; 0 withdraws it. Ignored with the switch off; the table caps
        // it at two minutes.
        ServerMsg::AgentTunnelResumeWindow { secs } => {
            kept_quic_peers.set_window(secs);
        }
        // FR-158 P3a — the server accepted a tunnel claim: the session goes
        // on under its own id. One this device no longer holds is answered
        // with `rc:tunnel.terminate`. FR-163 P2 — one that goes on is answered,
        // by a device that says `tunnel-flow-end`, with the flows it carries.
        ServerMsg::TunnelResumed { session_id } => {
            if let Some(answer) = answer_tunnel_resumed(
                kept_quic_peers,
                tunnel_quic_peers,
                session_id,
                access_ends(),
            ) {
                let _ = outbound_tx.send(answer).await;
            }
        }
        // FR-22 Part 5 — how far this connection's server accepts a hand-over
        // of the control socket. A server that says nothing reads `off`, and
        // so does a word this build does not know.
        ServerMsg::AgentHandover { level } => {
            ctx.handover
                .server_said(&level, remote_cfg.control_ws_handover());
        }
        // FR-138 — the server accepted a kept session's claim: it goes on
        // under its own id, every sender it holds pointed at this connection.
        // One its deadline already closed, or whose peer died, is said to be
        // gone: by the table, which never loses the answer to a full queue
        // (P2a-2, M1 and L7).
        ServerMsg::SessionResumed { session_id } if peers.keeps_sessions() => {
            peers.resume(session_id, outbound_tx).await;
            crate::gpu_clock::on_sessions_changed(peers.len());
        }

        // Multi-region relay PoPs: stash the pushed region list; probe now
        // when the set actually changed (rev), else let the periodic
        // re-prober use the stored copy.
        ServerMsg::RelayRegions { regions, rev } => {
            // Multi-region DERP (#4569): any region carrying a derp_url ⇒ this
            // control connection asks for an admission ticket of its own, once:
            // at the first list that names one, whatever the org's slot holds,
            // and the reply arm renews that ticket on this connection. A request
            // the queue could not take is asked again at the next list. Only
            // when this build can actually dial regional relays
            // (`DerpTicketConn::on_regions`).
            #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
            if tunnel_core::overlay::direct::derp_enabled()
                && derp_ticket.on_regions(&regions, outbound_tx)
            {
                debug!("derp ticket asked for on this connection");
            }
            if crate::relay_probe::probing_enabled() {
                let changed = {
                    let mut slot = relay_regions_slot.lock().unwrap_or_else(|e| e.into_inner());
                    let changed = slot.as_ref().map(|(_, r)| *r != rev).unwrap_or(true);
                    *slot = Some((regions.clone(), rev));
                    changed
                };
                if changed {
                    debug!(count = regions.len(), rev, "relay regions pushed; probing");
                    tokio::spawn(crate::relay_probe::probe_and_report(
                        regions,
                        outbound_tx.clone(),
                    ));
                }
            }
        }

        // Multi-region DERP: cache the admission ticket in the org's slot (the
        // regional dialer reads it at each connect attempt) and schedule its
        // renewal on THIS connection, at ~90 % of its remaining validity.
        //
        // #4569 — the renewal belongs to this connection: it sends only on this
        // connection's queue and ends when the connection does. So a later
        // connection asks for its own ticket without waiting on it, and no
        // renewal scheduled on an ended connection reaches a live one. With one
        // ask per connection (the `rc:relay.regions` arm above), the tickets
        // minted stay about one per connection, plus one renewal per ~90 % of a
        // ticket's validity while the connection lives (`DerpTicketConn`).
        ServerMsg::DerpTicket { ticket, exp } => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let refresh_in = derp_ticket.on_ticket(ticket, exp, now, outbound_tx);
            debug!(
                exp,
                refresh_in_s = refresh_in.as_secs(),
                "derp ticket cached"
            );
        }

        // rc:tunnel.tcp.forward — server has gated the request, asks
        // the agent to dial dst + reply with Accept/Reject via the
        // outbound channel. The acceptor handles ACL + dial in an
        // async task so the WS read loop is never blocked. Owner is
        // recorded in the audit log but not consulted here (server
        // is authoritative for policy). FR-163 P2 — the flow is held in
        // the process's live flows from this arm on ([`exit_flow`]), before
        // its handler runs, so an end that follows the request finds it.
        ServerMsg::TcpForwardForward {
            session_id,
            flow_id,
            dst_host,
            dst_port,
            owner_user_id: _,
        } => {
            // Dispatch on the session's negotiated data plane: a QUIC
            // session has an entry in `tunnel_quic_peers`, otherwise
            // it's a WebRTC-DC session in `tunnel_peers`. The server
            // negotiates exactly one transport per session, so at most
            // one map matches; QUIC is checked first.
            if let Some(quic_peer) = tunnel_quic_peers.get(&session_id).cloned() {
                let outbound = outbound_tx.clone();
                let acl = forward_acl.clone();
                let live = exit_flow(session_id, flow_id, ProtocolKind::Tcp, &dst_host, dst_port);
                tokio::spawn(async move {
                    crate::tunnel::acceptor::handle_forward_request_quic(
                        session_id,
                        flow_id,
                        &dst_host,
                        dst_port,
                        &acl,
                        TUNNEL_DIAL_TIMEOUT,
                        &quic_peer,
                        outbound,
                        live,
                    )
                    .await;
                });
                return Ok(());
            }
            // Look up the WebRTC tunnel peer for this session — must
            // exist before the server is allowed to relay a forward
            // request for it. If absent (race / bad server), synthesise
            // an AgentError reject so the client doesn't hang.
            let Some(tunnel_peer) = tunnel_peers.get(&session_id).cloned() else {
                warn!(%session_id, %flow_id, "TcpForwardForward for unknown tunnel session — rejecting");
                let reply = ClientMsg::TcpForwardReject {
                    session_id,
                    flow_id,
                    kind: roomler_ai_remote_control::signaling::RejectKind::AgentError,
                    reason: roomler_ai_remote_control::signaling::REJECT_REASON_SESSION_GONE.into(),
                };
                let _ = outbound_tx.send(reply).await;
                return Ok(());
            };
            let outbound = outbound_tx.clone();
            let acl = forward_acl.clone();
            let live = exit_flow(session_id, flow_id, ProtocolKind::Tcp, &dst_host, dst_port);
            tokio::spawn(async move {
                crate::tunnel::acceptor::handle_forward_request(
                    session_id,
                    flow_id,
                    &dst_host,
                    dst_port,
                    &acl,
                    TUNNEL_DIAL_TIMEOUT,
                    &tunnel_peer,
                    outbound,
                    live,
                )
                .await;
            });
        }

        // rc:tunnel.udp.forward — UDP ASSOCIATE analogue of
        // TcpForwardForward. Same dispatch: a QUIC session dials over
        // its quinn peer, a WebRTC-DC session over its DC pool. The
        // acceptor binds a target UDP socket, replies Accept/Reject,
        // and pumps datagrams. FR-163 P2 — held as a TCP flow is.
        ServerMsg::UdpForwardForward {
            session_id,
            flow_id,
            dst_host,
            dst_port,
            owner_user_id: _,
        } => {
            if let Some(quic_peer) = tunnel_quic_peers.get(&session_id).cloned() {
                let outbound = outbound_tx.clone();
                let acl = forward_acl.clone();
                let live = exit_flow(session_id, flow_id, ProtocolKind::Udp, &dst_host, dst_port);
                tokio::spawn(async move {
                    crate::tunnel::acceptor::handle_udp_forward_request_quic(
                        session_id,
                        flow_id,
                        &dst_host,
                        dst_port,
                        &acl,
                        TUNNEL_DIAL_TIMEOUT,
                        &quic_peer,
                        outbound,
                        live,
                    )
                    .await;
                });
                return Ok(());
            }
            let Some(tunnel_peer) = tunnel_peers.get(&session_id).cloned() else {
                warn!(%session_id, %flow_id, "UdpForwardForward for unknown tunnel session — rejecting");
                let reply = ClientMsg::UdpForwardReject {
                    session_id,
                    flow_id,
                    kind: roomler_ai_remote_control::signaling::RejectKind::AgentError,
                    reason: roomler_ai_remote_control::signaling::REJECT_REASON_SESSION_GONE.into(),
                };
                let _ = outbound_tx.send(reply).await;
                return Ok(());
            };
            let outbound = outbound_tx.clone();
            let acl = forward_acl.clone();
            let live = exit_flow(session_id, flow_id, ProtocolKind::Udp, &dst_host, dst_port);
            tokio::spawn(async move {
                crate::tunnel::acceptor::handle_udp_forward_request(
                    session_id,
                    flow_id,
                    &dst_host,
                    dst_port,
                    &acl,
                    TUNNEL_DIAL_TIMEOUT,
                    &tunnel_peer,
                    outbound,
                    live,
                )
                .await;
            });
        }

        // rc:tunnel.sdp.offer — controller's offer for the WebRTC peer. Build an AgentTunnelPeer,
        // accept the offer, ship the answer back as `rc:tunnel.sdp.answer`. The peer trickles its
        // own ICE via the outbound channel and gathers where the loop's sessions do (#4631).
        ServerMsg::TunnelSdpOffer { session_id, sdp } => {
            match crate::tunnel::peer::AgentTunnelPeer::accept_offer(
                session_id,
                &sdp,
                Vec::new(),
                outbound_tx.clone(),
                tunnel_reap_tx.clone(),
                ctx.rc_gather,
            )
            .await
            {
                Ok((peer, answer_sdp)) => {
                    tunnel_peers.insert(session_id, Arc::new(peer));
                    let _ = outbound_tx
                        .send(ClientMsg::TunnelSdpAnswer {
                            session_id,
                            sdp: answer_sdp,
                        })
                        .await;
                    info!(%session_id, "agent tunnel peer constructed; SDP answer sent");
                }
                Err(e) => {
                    warn!(%session_id, %e, "tunnel accept_offer failed");
                }
            }
        }

        // rc:tunnel.quic.setup — QUIC analogue of TunnelSdpOffer. The
        // server's trigger to stand up a quinn server endpoint for this
        // session and authorize the client bearing `quic_auth_token`.
        // We mint an ephemeral cert + bind the endpoint, then reply
        // `rc:tunnel.quic.ready` with the cert fingerprint (for the
        // client to pin — there's no CA) + dialable addrs.
        ServerMsg::TunnelQuicSetup {
            session_id,
            quic_auth_token,
            ice_servers,
            transport,
            client_derp_pubkey,
        } => {
            // R4 — quic-derp-v1: the quinn server rides this node's
            // ESTABLISHED `/derp` WS toward the client's pubkey. No TURN
            // allocation, no permission dance. Any missing precondition
            // logs + sends no ready — the client times out and soft-falls
            // back to webrtc-dc, exactly the TURN-alloc-failure shape.
            if transport.as_deref() == Some(tunnel_core::transport::TRANSPORT_QUIC_DERP_V1) {
                let Some(handle) = crate::tunnel::netwatch::derp_tunnel_handle(tenant_id) else {
                    warn!(%session_id, "tunnel quic-derp: no live derp mux for this tenant — no ready");
                    return Ok(());
                };
                let Some(client_pk) = client_derp_pubkey
                    .as_deref()
                    .and_then(tunnel_core::transport::derp::parse_pubkey_hex)
                else {
                    warn!(%session_id, "tunnel quic-derp: missing/unparseable client_derp_pubkey — no ready");
                    return Ok(());
                };
                let conn = handle.mux.tunnel_conn_for(client_pk);
                let relay_conn: Arc<dyn relay::RelayConn> = Arc::new(conn);
                match crate::tunnel::quic_peer::AgentQuicPeer::setup_over_derp(
                    session_id,
                    quic_auth_token,
                    relay_conn,
                    handle.self_pubkey_hex.clone(),
                    tunnel_reap_tx.clone(),
                ) {
                    Ok(peer) => {
                        let ready = ClientMsg::TunnelQuicReady {
                            session_id,
                            cert_fingerprint: peer.cert_fingerprint().to_string(),
                            addrs: peer.addrs(),
                            derp_pubkey: peer.derp_pubkey_hex().map(str::to_string),
                        };
                        hold_tunnel_quic_peer(tunnel_quic_peers, session_id, Arc::new(peer));
                        let _ = outbound_tx.send(ready).await;
                        info!(%session_id, "agent QUIC-over-DERP peer ready; rc:tunnel.quic.ready sent");
                    }
                    Err(e) => {
                        warn!(%session_id, %e, "tunnel quic-derp: AgentQuicPeer setup failed");
                    }
                }
                return Ok(());
            }
            // Phase 3d: if the server minted coturn creds, ride QUIC over
            // a TURN relay (QUIC-over-TURN) so symmetric-NAT /
            // UDP-restricted hosts are reachable; the relay peer
            // advertises its coturn relayed address. Otherwise bind a
            // direct 0.0.0.0:0 UDP endpoint (same-LAN / directly-
            // reachable; Phase 2a host candidates). A relay allocation
            // failure is non-fatal — we simply don't reply
            // `rc:tunnel.quic.ready`, and the client soft-falls back to
            // webrtc-dc-v1.
            let turn_creds = ice_servers
                .iter()
                .find_map(|s| match (&s.username, &s.credential) {
                    (Some(u), Some(c)) if relay::turn_udp_server(&s.urls).is_some() => {
                        Some((s.urls.clone(), u.clone(), c.clone()))
                    }
                    _ => None,
                });

            if let Some((urls, username, credential)) = turn_creds {
                // #1761 — NOT awaited here. The allocation walks the relay
                // ladder, ~20 s per setup on a UDP-hostile network, and
                // awaiting it on this loop stalled everything behind it —
                // pings, other sessions' setups, ICE, terminates, RC
                // signaling — for that long, per setup. It runs on its own
                // task; the outcome arm in `connect_once` inserts the peer
                // and sends the ready, applying the candidates buffered
                // meanwhile. A refusal spawns nothing and sends no ready:
                // the client soft-falls back exactly as after a failed
                // allocation.
                let req = crate::tunnel::quic_setup::QuicTurnSetup {
                    session_id,
                    quic_auth_token,
                    urls,
                    username,
                    credential,
                };
                match crate::tunnel::quic_setup::begin_quic_turn_setup(
                    pending_quic_setups,
                    req,
                    tunnel_reap_tx.clone(),
                    quic_setup_tx.clone(),
                    crate::tunnel::quic_setup::allocate_turn_relay,
                )
                .await
                {
                    Begin::Started { attempt } => {
                        info!(
                            %session_id,
                            attempt,
                            in_flight = pending_quic_setups.len(),
                            "tunnel quic: TURN-relayed setup started off the signaling loop (#1761)"
                        );
                    }
                    Begin::AlreadyPending => {
                        warn!(%session_id, "tunnel quic: a setup for this session is already in flight — ignoring the duplicate (#1761)");
                    }
                    Begin::AtCapacity => {
                        warn!(
                            %session_id,
                            cap = crate::tunnel::quic_setup::QUIC_SETUP_IN_FLIGHT_CAP,
                            "tunnel quic: too many TURN-relayed setups in flight — refusing this one; the client falls back (#1761)"
                        );
                    }
                }
                return Ok(());
            }

            // Direct bind: synchronous and instant, so it stays inline.
            let peer_result = {
                let bind = match "0.0.0.0:0".parse() {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(%session_id, %e, "tunnel quic: bad bind addr — skipping setup");
                        return Ok(());
                    }
                };
                crate::tunnel::quic_peer::AgentQuicPeer::setup(
                    session_id,
                    quic_auth_token,
                    bind,
                    tunnel_reap_tx.clone(),
                )
            };

            match peer_result {
                Ok(peer) => {
                    let ready = ClientMsg::TunnelQuicReady {
                        session_id,
                        cert_fingerprint: peer.cert_fingerprint().to_string(),
                        addrs: peer.addrs(),
                        derp_pubkey: None,
                    };
                    hold_tunnel_quic_peer(tunnel_quic_peers, session_id, Arc::new(peer));
                    let _ = outbound_tx.send(ready).await;
                    info!(%session_id, "agent QUIC peer ready; rc:tunnel.quic.ready sent");
                }
                Err(e) => {
                    warn!(%session_id, %e, "tunnel quic: AgentQuicPeer setup failed");
                }
            }
        }

        // rc:tunnel.quic.candidate — the tunnel-client's relay
        // address(es), relayed by the server. The agent is the QUIC
        // *server* and never sends first, so for each candidate we
        // install a TURN permission (one bootstrap datagram through our
        // own allocation) — without it coturn drops the client's opening
        // QUIC Initials. No-op for a direct (non-relay) peer. Phase 3d.
        ServerMsg::TunnelQuicCandidate { session_id, addrs } => {
            let parsed = crate::tunnel::quic_setup::parse_candidate_addrs(session_id, &addrs);
            if pending_quic_setups.is_pending(session_id) {
                // #1761 — the peer is still being built on its task. Hold
                // the addresses; the outcome arm permits them the moment
                // the peer lands, before the ready goes out. Dropping them
                // here would be a session that never connects: the client's
                // opening Initials meet no TURN permission.
                for sa in &parsed {
                    pending_quic_setups.buffer_candidate(session_id, *sa);
                }
                debug!(%session_id, count = parsed.len(), "tunnel quic: candidates buffered for a setup in flight (#1761)");
            } else if let Some(peer) = tunnel_quic_peers.get(&session_id) {
                crate::tunnel::quic_setup::permit_candidates(peer, session_id, &parsed).await;
            } else {
                debug!(%session_id, "tunnel quic candidate for unknown session — dropping");
            }
        }

        // rc:tunnel.ice — trickle one ICE candidate into the agent's
        // tunnel peer. Drop silently if the peer is gone (e.g. peer
        // already torn down by a `TunnelTerminate`).
        ServerMsg::TunnelIce {
            session_id,
            candidate,
        } => {
            if let Some(peer) = tunnel_peers.get(&session_id) {
                if let Err(e) = peer.add_remote_ice(candidate).await {
                    debug!(%session_id, %e, "tunnel add_remote_ice failed");
                }
            } else {
                debug!(%session_id, "tunnel ICE for unknown session — dropping");
            }
        }

        // rc:tunnel.terminate from the server (relayed from the
        // client or admin-side teardown). Tear down our peer state.
        ServerMsg::TunnelTerminate {
            session_id,
            reason,
            close_connection,
        } => {
            info!(%session_id, ?reason, close_connection, "rc:tunnel.terminate — closing peer");
            // #1761 — a setup still in flight for this session: its result,
            // when it lands, is closed rather than inserted.
            if pending_quic_setups.cancel(session_id) {
                info!(%session_id, "rc:tunnel.terminate for a QUIC setup still in flight — its result will be closed (#1761)");
            }
            if let Some(peer) = tunnel_peers.remove(&session_id) {
                close_within_budget(peer.close(), session_id, "tunnel_terminate").await;
            }
            // The session may instead be on the QUIC data plane, a claimed
            // one among them (FR-158 P3a).
            terminate_tunnel_quic_session(
                tunnel_quic_peers,
                kept_quic_peers,
                tenant_id,
                session_id,
                close_connection,
            );
        }

        // S1a — an operator's self-update from the web UI. Hand the request
        // to the updater loop's trigger channel; the check/download/install
        // runs there. FR-156 P2b: the push waits for live work until its
        // deadline and waits out the install-storm cooldown; with the switch
        // off it is dropped in the cooldown and skips the live-work gate (#3429).
        ServerMsg::UpdateNow {
            pin,
            deadline_secs,
            push_id,
        } => {
            // FR-156 P2b — the push as the updater keeps it: its deadline (900 s
            // from a server older than P2a, Decision 12) and the id its report
            // answers.
            let push = crate::updater::Push::from_frame(pin, deadline_secs, push_id);
            let pin = push.pin.clone();
            // Multi-org P1: the self-updater is machine-wide, so only the
            // PRIMARY enrollment may drive it — a secondary org's admin
            // must not force-update a binary shared with every other org.
            // The ignore is surfaced (log + LocalAPI OrgStatus counter)
            // rather than silently swallowed. FR-156 P2b: its caps carry no
            // report word, since only the primary's do (W19).
            if !ctx.is_primary {
                let total = ctx
                    .updates_ignored
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1;
                warn!(
                    org = %ctx.label,
                    ?pin,
                    ignored_total = total,
                    "rc:agent.update ignored — only the primary enrollment drives the \
                     machine-wide self-updater"
                );
                return Ok(());
            }
            info!(
                ?pin,
                deadline_secs = push.deadline.as_secs(),
                push_id = push.push_id.as_deref().unwrap_or("-"),
                "rc:agent.update — operator-triggered self-update"
            );
            let taken = crate::updater::request_update_now(push.clone());
            if !taken {
                // Name the config key as well as the env var: the field case
                // (#1689) was `auto_update = false` in config.toml, and an
                // operator greps for the key they set.
                warn!(
                    "update trigger dropped — auto-update is off on this device \
                     (auto_update = false / ROOMLERD_AUTO_UPDATE=0), or 4 triggers \
                     are already queued"
                );
            }
            // FR-156 P2b — a push the updater did not take is answered as
            // dropped (W19).
            if let Some(word) = crate::updater::arrival_report(ctx.is_primary, taken, &push) {
                crate::updater::report(word);
            }
        }

        // FR-92 — this org's keep-busy policy (on every connect, and on
        // change). Honoured from EVERY org, not just the primary: a deny is
        // the safe direction, and the device applies the strictest of all its
        // orgs — any one org's deny stops keep busy here and refuses it until
        // that org allows it again. Persisted, so it holds at boot.
        ServerMsg::KeepBusyPolicy { denied } => {
            info!(org = %ctx.label, denied, "keep-busy: org policy received");
            crate::keep_busy::set_org_policy(tenant_id, denied);
            // P3 — on a supervised Mac keep busy runs in the GUI worker,
            // which hears no org itself: hand it every org's word (the
            // strictest), now and on each attach. Deliberately NOT through
            // `delegable_inbound`: that path is primary-only, and a
            // secondary org's deny must reach the worker too.
            if let Some(delegate) = delegate {
                delegate.note_keep_busy_policy(tenant_id, denied);
            }
        }

        // Remote config (docs/remote-config.md) — reconcile against a pushed
        // desired state, then SAY what happened.
        //
        // Every branch below reports, including both refusals. That is the
        // point of the report rather than a completeness reflex: an operator
        // watching the dashboard cannot otherwise tell a device that declined
        // from one that never received the frame, and the two refusals here
        // are the ones they will actually hit — each with a concrete next
        // action they can only take if somebody tells them.
        ServerMsg::ConfigPush { revision, desired } => {
            use roomler_ai_remote_control::models::ConfigOutcome;

            // Machine-wide keys, so only the PRIMARY enrollment may drive
            // them — the identical rule `UpdateNow` applies to the
            // machine-wide self-updater. `AgentConfig::for_org` scopes none
            // of exec_enabled/ssh_*, so a secondary org's push would change
            // what EVERY org on this host can reach.
            if !ctx.is_primary {
                warn!(
                    org = %ctx.label,
                    revision,
                    "rc:agent.config ignored — only the primary enrollment may \
                     change machine-wide config"
                );
                report_config_status(outbound_tx, revision, ConfigOutcome::NotPrimary, None);
                return Ok(());
            }
            // Gate 4, and the reason this feature does not erode it: the
            // device decides whether it accepts pushed config at all, and the
            // server can never set this key.
            //
            // Read LIVE, not from the startup snapshot: this is how the person
            // holding the machine REVOKES the delegation, and a revocation
            // that waited for a service restart — while the control plane's
            // assertions took effect immediately — would be the slower half of
            // a rule that exists to be the last word.
            if !remote_cfg.remote_config_enabled() {
                info!(
                    revision,
                    "rc:agent.config ignored — this device has not opted in \
                     (set remote_config_enabled=true locally to accept pushed config)"
                );
                // Reporting a refusal is NOT a leak of gate 4's protection:
                // the server already knows it pushed and got nothing. What it
                // does not know is WHY, and that difference is the whole gap
                // between "update this device" and "go set one key on it".
                report_config_status(outbound_tx, revision, ConfigOutcome::NotOptedIn, None);
                return Ok(());
            }
            // Opted in and primary: reconcile against the file on DISK.
            answer_config_push(remote_cfg, revision, &desired, outbound_tx).await;
        }

        // Fleet RPC — run one bounded command and answer with rc:rpc.result.
        //
        // The server has already cleared gates 1–3 (org kill-switch, caller
        // permission, the device's ExecPolicy). Gate 4 is ours: `exec_enabled`
        // belongs to whoever holds this box and is the only refusal that
        // survives a compromised control plane.
        //
        // Everything after the gate runs on a SPAWNED task: a command may take
        // up to 300 s and this handler is on the WS receive path — blocking
        // here would stall every other message on this org's socket, including
        // the heartbeat that keeps the device marked online.
        ServerMsg::RpcExec {
            request_id,
            shell,
            command,
            timeout_ms,
            max_output_bytes,
            cwd,
            caller,
            consent_mode,
            via_service,
            run_as,
            tenant_name,
        } => {
            // FR-94 — a command meant for the SYSTEM service. Only a Windows
            // build advertises `exec-system`, so a server should never send
            // this anywhere else; if one does, refuse it here, before anyone
            // is asked to approve it. It never runs in THIS process: that
            // would be an identity nobody asked for (see `exec::RunAs`).
            if via_service && !cfg!(windows) {
                warn!(
                    %request_id, ?caller,
                    "rc:rpc.exec via the SYSTEM service refused — not a Windows device"
                );
                let _ = outbound_tx
                    .send(ClientMsg::RpcResult {
                        request_id,
                        exit_code: None,
                        stdout: String::new(),
                        stderr: String::new(),
                        truncated: false,
                        duration_ms: 0,
                        error: Some(
                            "this device cannot run commands through its SYSTEM service \
                             (update roomlerd)"
                                .to_string(),
                        ),
                    })
                    .await;
                return Ok(());
            }
            // FR-97 P5a — who runs it: the daemon, as Fleet RPC always has,
            // unless the device's policy names the person at the screen,
            // which the server sends only to a build advertising
            // `console-user`. A word this build does not know is refused,
            // before anyone is asked to approve it, never run as the daemon.
            let run_as = match run_as.as_deref().map(crate::exec_service::run_as_of) {
                None => crate::exec::RunAs::Daemon,
                Some(Ok((who, _))) => who,
                Some(Err(why)) => {
                    warn!(%request_id, ?caller, %why, "rc:rpc.exec refused — unknown run_as");
                    let _ = outbound_tx
                        .send(ClientMsg::RpcResult {
                            request_id,
                            exit_code: None,
                            stdout: String::new(),
                            stderr: String::new(),
                            truncated: false,
                            duration_ms: 0,
                            error: Some(why),
                        })
                        .await;
                    return Ok(());
                }
            };
            // Gate 4, read LIVE (docs/remote-config.md): a pushed change takes
            // effect on the next command, with no restart — which is why
            // this is the atomic and not the startup snapshot.
            if !remote_cfg.exec_enabled() {
                warn!(
                    %request_id, ?caller,
                    "rc:rpc.exec refused — exec_enabled is off on this device"
                );
                // Always answer. A caller is blocked on this; silence would
                // read as a hang rather than a refusal.
                let _ = outbound_tx
                    .send(ClientMsg::RpcResult {
                        request_id,
                        exit_code: None,
                        stdout: String::new(),
                        stderr: String::new(),
                        truncated: false,
                        duration_ms: 0,
                        error: Some(
                            "remote execution is disabled on this device \
                             (`roomler config set exec_enabled true` to allow it)"
                                .to_string(),
                        ),
                    })
                    .await;
                return Ok(());
            }

            // Absent directive ⇒ prompt. Fail-safe for a gate that grants root.
            let auto = matches!(
                consent_mode,
                Some(roomler_ai_remote_control::models::ConsentMode::Auto)
            );
            let directive = if auto {
                crate::consent::Mode::AutoGrant
            } else {
                crate::consent::Mode::Prompt {
                    timeout: crate::consent::DEFAULT_PROMPT_TIMEOUT,
                }
            };
            // FR-27 — same floor as the RC path: a device that set
            // `auto_grant_session = false` is not overridden into auto-granting
            // a command that runs as SYSTEM/root.
            let consent_mode = crate::consent::strictest_of(
                Some(directive),
                consent_broker.mode(),
                crate::consent::DEFAULT_PROMPT_TIMEOUT,
            );
            // ⚠️ Armed here on the loop, before anything shows the question
            // (#3442). It used to be armed inside the task below, so the panel
            // and the marker were up before it was: a click on the native
            // panel, which this same loop reads, could come before the task's
            // first poll, and it was refused and took the panel down with it.
            // An answer through the companion or the CLI in that gap was
            // refused too. The window still runs from the show: the prompt
            // starts its clock at its first look, in the task. Auto-grant arms
            // nothing: its answer is ready at once.
            //
            // FR-163 P2 — and the request is withdrawable from here until it
            // is answered: a `rc:rpc.cancel` for it ends it at whatever point
            // it has reached (the arm below).
            let withdrawal = crate::exec::shared().withdrawable(&request_id);
            let asking = consent_broker.request_with_mode(&request_id, consent_mode);

            // FR-27 — exec has ALWAYS prompted through this broker and NEVER
            // written a marker, so its prompt reached no UI: the only way to
            // answer one was to find the request id in the daemon log and run
            // the CLI inside 30 s. In practice that made a non-`auto`
            // `exec_policy` unusable rather than strict.
            //
            // ⚠️ The command is redacted BEFORE it goes anywhere near a marker
            // file that a GUI will render — same redactor that scrubs exec
            // output leaving the host, for the same reason.
            //
            // #3982 — whether a surface showed the question: sent by what puts
            // it up, and read by its answer at the window's end
            // ([`shown_by_now`]). An auto-granted command asks nobody.
            let (surface_tx, surface) = tokio::sync::oneshot::channel();
            if matches!(consent_mode, crate::consent::Mode::Prompt { .. }) {
                let shown = crate::exec::redactor().apply(&command);
                let detail: String = shown.chars().take(512).collect();
                // The RC prompt's org rule (#2815): the server's name for the
                // asking org, never the primary enrollment's label.
                let org = prompt_org(
                    !ctx.is_primary || !agent_cfg.orgs.is_empty(),
                    tenant_name.as_deref(),
                    ctx.is_primary,
                    &ctx.label,
                )
                .unwrap_or_default();
                // Native panel first, exactly as for a screen-control request
                // — and with the command in front of whoever is deciding,
                // because "approve SSH-ish access" and "approve `rm -rf`
                // running as SYSTEM" are not the same question.
                let view = crate::indicator::PromptView {
                    session_hex: request_id.clone(),
                    title: "Command execution request".into(),
                    lead: format!("{caller} wants to run a command on this device."),
                    detail: detail.clone(),
                    permissions: String::new(),
                    org: org.clone(),
                    expires_at: std::time::Instant::now() + crate::consent::DEFAULT_PROMPT_TIMEOUT,
                };
                // FR-149 P1 — the screen worker's panel first on a one-row
                // Mac's root daemon, as for a screen-control request.
                let on_screen = indicator.show_prompt(view.clone()).await;
                let native = on_screen.native;
                let prompt = crate::consent::PendingPrompt {
                    kind: crate::consent::PromptKind::Exec,
                    asked_by: &caller,
                    permissions: String::new(),
                    detail,
                    org,
                    timeout: crate::consent::DEFAULT_PROMPT_TIMEOUT,
                    surface: if native {
                        crate::consent::PromptSurface::Native
                    } else {
                        crate::consent::PromptSurface::Companion
                    },
                };
                let marker = match crate::indicator::session_panel::write_marker(
                    consent_broker,
                    &request_id,
                    &prompt,
                    &on_screen,
                ) {
                    Ok(_) => true,
                    Err(e) => {
                        tracing::warn!(%request_id, %e, native, "could not write the .pending consent marker for this command");
                        false
                    }
                };
                if native {
                    info!(%request_id, native, panel = on_screen.panel(), "consent prompt surface (exec)");
                    let _ = surface_tx.send(Shown::Yes);
                } else {
                    // FR-93 P6f — and where the companion cannot show it, a
                    // desktop notification. In the background, as the
                    // companion's start always was here: the command waits on
                    // the broker below, not on its surfaces, and its answer
                    // reads what they came to (#3982). The marker is not
                    // rewritten for the notification, because by the time it
                    // is up the question may be over, and a marker written
                    // then would outlive it.
                    let ind = indicator.clone();
                    tokio::spawn(async move {
                        let _ =
                            surface_tx.send(exec_surfaces_up(marker, &ind, view, on_screen).await);
                    });
                }
            }

            let outbound = outbound_tx.clone();
            let req = crate::exec::ExecRequest {
                request_id: request_id.clone(),
                shell,
                command,
                timeout_ms,
                max_output_bytes,
                cwd,
                caller: caller.clone(),
                // Fleet RPC is privileged diagnostics by design — the whole
                // point is `netsh`, route tables and service state. It runs
                // as the daemon unless the policy named the person at the
                // screen (FR-97 P5a, above).
                run_as,
                // Where it always started, or its `cwd` (FR-97 P5b is SSH's).
                start_in_home: false,
                // A command here may stop this daemon, and must outlive it
                // (`roomler exec … self-update`, #2718).
                session_owned: false,
            };
            let ind = indicator.clone();
            tokio::spawn(async move {
                // #2416 — as on the RC path: a question whose control socket
                // closed is withdrawn. Here it matters more, since an Approve
                // given to a stale panel would run the command for a caller
                // no longer waiting for it, and twice if that caller retried.
                let decision = await_prompt_or_socket_end(asking, &outbound, &request_id).await;
                // FR-27 — same convergence point as the RC path: take the
                // native panel down however the question was answered.
                ind.hide_prompt(&request_id);
                let outcome = if !decision.granted() {
                    // #3982 — what the surfaces came to, never waited for.
                    let shown = shown_by_now(surface);
                    let have_surface = shown == Shown::Yes;
                    warn!(%request_id, ?caller, ?decision, have_surface, "rc:rpc.exec denied at the device");
                    crate::exec::ExecOutcome {
                        error: Some(exec_refusal(decision, shown)),
                        ..Default::default()
                    }
                } else if withdrawal.is_withdrawn() {
                    // FR-163 P2 — cancelled after the approval and before the
                    // command started: it does not start.
                    info!(%request_id, ?caller, "rc:rpc.exec cancelled before it started");
                    crate::exec::ExecOutcome {
                        error: Some("cancelled by the caller".to_string()),
                        ..Default::default()
                    }
                } else if via_service {
                    // FR-94 — approved: ring the SYSTEM service with the
                    // request id alone. It claims the command from the server
                    // and posts the result there itself, so once it has taken
                    // it nothing more is said from here. If it has not, the
                    // reason is this command's answer, and the server
                    // withdraws the command so a late claim cannot run it.
                    match crate::exec_service::ring(&request_id).await {
                        Ok(()) => {
                            info!(%request_id, ?caller, "rc:rpc.exec handed to the SYSTEM service");
                            return;
                        }
                        Err(e) => {
                            warn!(%request_id, ?caller, %e, "rc:rpc.exec: the SYSTEM service did not take it");
                            crate::exec::ExecOutcome {
                                error: Some(e),
                                ..Default::default()
                            }
                        }
                    }
                } else {
                    crate::exec::shared()
                        .run(req, &crate::exec::redactor())
                        .await
                };
                if let Err(e) = outbound
                    .send(ClientMsg::RpcResult {
                        request_id: request_id.clone(),
                        exit_code: outcome.exit_code,
                        stdout: outcome.stdout,
                        stderr: outcome.stderr,
                        truncated: outcome.truncated,
                        duration_ms: outcome.duration_ms,
                        error: outcome.error,
                    })
                    .await
                {
                    warn!(%request_id, %e, "rc:rpc.result send failed (channel closed)");
                }
            });
        }

        // Fleet RPC — kill an in-flight command. The run itself still answers
        // with an rc:rpc.result carrying `error`, so the caller isn't left
        // waiting on a request nobody will finish.
        //
        // FR-163 P2 — a command that has not started is withdrawn first, here
        // on the loop, before anything below is spawned, so it never starts
        // (`exec::ExecEngine::withdraw`); and a question it still waits on
        // the device's person for is withdrawn, which answers it `Cancelled`
        // and takes its panel down. Only a Fleet RPC request's own question:
        // the broker names a remote-control session's question the same way.
        ServerMsg::RpcCancel { request_id } => {
            let (withdrawn, asked) =
                withdraw_exec(crate::exec::shared(), consent_broker, &request_id);
            if asked {
                indicator.hide_prompt(&request_id);
            }
            tokio::spawn(async move {
                let found = crate::exec::shared().cancel(&request_id).await;
                // FR-94 — a command the SYSTEM service runs is killed there.
                let in_service = !found && crate::exec_service::cancel(&request_id).await;
                info!(%request_id, withdrawn, asked, found, in_service, "rc:rpc.cancel");
            });
        }

        // Roomler SSH — the server authorized ONE inbound session against this
        // device. Recording it is all that happens here; the grant is redeemed
        // (and consumed) when a connection authenticates with the named key.
        //
        // Gate 4 is re-checked locally: a device with `ssh_enabled` off must
        // not accumulate grants it would never honour, and refusing loudly
        // beats a caller timing out against a port that answers nothing.
        //
        // FR-83 — and every outcome is ANSWERED (`rc:ssh.grant_ack`). The
        // server holds the caller until it arrives, so the refusals above now
        // reach the person who asked instead of only this log.
        ServerMsg::SshGrant {
            grant_id,
            public_key,
            caller,
            account_mode,
            account,
            expires_at_ms,
            session_secs,
            consent_mode,
            via_service,
        } => {
            #[cfg(feature = "ssh-server")]
            if via_service && !crate::ssh::first_sight_via_service(&grant_id) {
                // #3558 — a copy of a grant this worker already handed on, or
                // refused, answers nothing: a refusal could reach a wait the
                // first copy's claim left open on another server instance
                // (`first_sight_via_service`).
                warn!(
                    %grant_id, ?caller,
                    "rc:ssh.grant already handed to the SYSTEM service (or refused); \
                     this copy is dropped, no ack"
                );
            } else if via_service {
                // FR-105 — a grant for this device's SYSTEM service never
                // lands in the worker's table, where the worker's own server
                // would honour it as the signed-in user. The service claims
                // it with its own credential, and that claim is the server's
                // acknowledgement; the worker only rings, and can refuse.
                use roomler_ai_remote_control::models::SshGrantRefusal;
                let refusal = if !agent_cfg.ssh_on_this_run() {
                    // The person's half: their worker carries the port.
                    Some((SshGrantRefusal::SshDisabled, ssh_off_why(agent_cfg)))
                } else if crate::ssh_service::disabled() {
                    Some((
                        SshGrantRefusal::Other,
                        "SSH through the SYSTEM service is switched off on this device",
                    ))
                } else if account_mode == "daemon"
                    && agent_cfg.ssh_max_privilege.as_deref() == Some("console_user")
                {
                    // The person's own ceiling (M5), honoured as a refusal on
                    // this path too.
                    Some((
                        SshGrantRefusal::Other,
                        "ssh_max_privilege refuses sessions as SYSTEM on this device",
                    ))
                } else {
                    None
                };
                if let Some((refused, why)) = refusal {
                    warn!(%grant_id, ?caller, why, "rc:ssh.grant for the SYSTEM service refused");
                    let _ = outbound_tx
                        .send(ClientMsg::SshGrantAck {
                            grant_id,
                            refused: Some(refused),
                        })
                        .await;
                } else {
                    // Off this loop: the service's claim is an HTTPS round trip.
                    let tx = outbound_tx.clone();
                    tokio::spawn(async move {
                        match crate::exec_service::ring_ssh(&grant_id).await {
                            Ok(()) => info!(
                                %grant_id, ?caller,
                                "rc:ssh.grant handed to the SYSTEM service"
                            ),
                            Err(e) => {
                                warn!(
                                    %grant_id, ?caller, %e,
                                    "rc:ssh.grant refused — the SYSTEM service did not take it"
                                );
                                let _ = tx
                                    .send(ClientMsg::SshGrantAck {
                                        grant_id,
                                        refused: Some(SshGrantRefusal::Other),
                                    })
                                    .await;
                            }
                        }
                    });
                }
                // The service pulled what it needs from the server; nothing
                // here is the worker's to hold.
                let _ = (
                    public_key,
                    account,
                    consent_mode,
                    expires_at_ms,
                    session_secs,
                );
            } else {
                use roomler_ai_remote_control::models::SshGrantRefusal;
                let refused = if !agent_cfg.ssh_on_this_run() {
                    warn!(
                        %grant_id, ?caller,
                        "rc:ssh.grant refused — {}",
                        ssh_off_why(agent_cfg)
                    );
                    Some(SshGrantRefusal::SshDisabled)
                } else {
                    match crate::ssh::record_grant(
                        grant_id.clone(),
                        public_key,
                        caller.clone(),
                        account_mode,
                        account,
                        consent_mode,
                        expires_at_ms,
                        session_secs,
                    ) {
                        Ok(()) => None,
                        Err(e) => {
                            warn!(%grant_id, ?caller, %e, "rc:ssh.grant rejected");
                            Some(e.refusal())
                        }
                    }
                };
                // Only NOW: on `None` the grant is already in the table the
                // auth path reads, so "acknowledged" means "redeemable". Sent
                // unconditionally — an older server cannot parse the frame and
                // drops it at `debug!`, which costs one small frame per grant.
                let _ = outbound_tx
                    .send(ClientMsg::SshGrantAck { grant_id, refused })
                    .await;
            }
            // No ack from this build: it advertises neither `ssh` nor
            // `ssh-grant-ack`, so no server pushes it a grant or waits on one.
            #[cfg(not(feature = "ssh-server"))]
            {
                let _ = (
                    &public_key,
                    &account_mode,
                    &account,
                    consent_mode,
                    expires_at_ms,
                    session_secs,
                    via_service,
                );
                warn!(
                    %grant_id, ?caller,
                    "rc:ssh.grant ignored — this build lacks the `ssh-server` feature"
                );
            }
        }

        // FR-163 P2 — the server ended these grants' access to this device:
        // the sessions they admitted end, and a grant no session redeemed yet
        // is dropped, its copies refused (`ssh::revoke_grants`). What this
        // process holds nothing of is handed to the device's SYSTEM service,
        // which may hold it (FR-105). While the device's switch is off
        // (`ROOMLERD_ACCESS_ENDS=0`) this build does not say `ssh-revoke`, and
        // a frame that still arrives ends nothing.
        ServerMsg::SshRevoke { grant_ids } => {
            #[cfg(feature = "ssh-server")]
            if !access_ends() {
                warn!(
                    grants = grant_ids.len(),
                    "rc:ssh.revoke ignored — ROOMLERD_ACCESS_ENDS is off on this device"
                );
            } else {
                let revoked = crate::ssh::revoke_grants(&grant_ids);
                // A grant the SYSTEM service holds is named again at every
                // pass that refuses it, so a frame that ends nothing here, and
                // a ring that ends nothing there, log at debug.
                if revoked.dropped + revoked.ended > 0 {
                    info!(
                        grants = grant_ids.len(),
                        dropped = revoked.dropped,
                        ended = revoked.ended,
                        "rc:ssh.revoke"
                    );
                } else {
                    debug!(
                        grants = grant_ids.len(),
                        "rc:ssh.revoke: nothing this process holds ended"
                    );
                }
                // Only Windows runs a SYSTEM service; one that serves SSH for
                // this device is told at warn level when it cannot be.
                if cfg!(windows) && !revoked.unknown.is_empty() {
                    let served = crate::exec_service::ssh_served_for(&agent_cfg.agent_id);
                    let ids = revoked.unknown;
                    tokio::spawn(async move {
                        match crate::exec_service::ring_ssh_revoke(&ids).await {
                            Ok(true) => info!(
                                grants = ids.len(),
                                "rc:ssh.revoke handed to the SYSTEM service, which ended access"
                            ),
                            Ok(false) => debug!(
                                grants = ids.len(),
                                "rc:ssh.revoke handed to the SYSTEM service, which ended nothing"
                            ),
                            Err(e) if served => warn!(
                                grants = ids.len(), %e,
                                "rc:ssh.revoke: the SYSTEM service did not take it"
                            ),
                            Err(e) => debug!(
                                grants = ids.len(), %e,
                                "rc:ssh.revoke: no SYSTEM service took it"
                            ),
                        }
                    });
                }
            }
            #[cfg(not(feature = "ssh-server"))]
            warn!(
                grants = grant_ids.len(),
                "rc:ssh.revoke ignored — this build lacks the `ssh-server` feature"
            );
        }

        // Roomler SSH — the answer to a session THIS device asked for
        // (`roomler ssh`). Handed to whichever LocalAPI call is parked on it;
        // an unknown id means that caller already gave up.
        ServerMsg::SshResponse {
            request_id,
            address,
            port,
            grant_id,
            host_pubkey,
            expires_at_ms,
            error,
        } => {
            // The key itself is never logged — only whether one arrived. It is
            // public, but a log line is the wrong place to start treating key
            // material as printable, and "did the server have one for this
            // device" is the whole diagnostic value anyway.
            info!(
                %request_id,
                address = ?address, port = ?port, grant_id = ?grant_id,
                verifiable = host_pubkey.is_some(), error = ?error,
                "rc:ssh.response"
            );
            crate::ssh_origin::deliver(
                &request_id,
                crate::ssh_origin::SshGrantAnswer {
                    address,
                    port,
                    host_pubkey,
                    grant_id,
                    expires_at_ms,
                    error,
                },
            );
        }

        // Fleet RPC — the answer to a command THIS device asked another device
        // to run (`roomler exec`). Handed to whichever LocalAPI call is parked
        // on it; an unknown id means that caller already gave up.
        ServerMsg::RpcExecResponse {
            request_id,
            exit_code,
            stdout,
            stderr,
            truncated,
            duration_ms,
            error,
        } => {
            let delivered = crate::exec::deliver_response(
                &request_id,
                crate::exec::ExecOutcome {
                    exit_code,
                    // The wire carried text; the byte views are that text.
                    stdout_bytes: stdout.as_bytes().to_vec(),
                    stderr_bytes: stderr.as_bytes().to_vec(),
                    stdout,
                    stderr,
                    truncated,
                    duration_ms,
                    error,
                },
            );
            if !delivered {
                debug!(%request_id, "rc:rpc.response for an unknown request — caller gave up");
            }
        }

        // FR-40 — retire THIS org's overlay key: mint → persist → report →
        // reconnect under the new identity
        // (`docs/fr/FR-40-overlay-key-rotation.md`).
        //
        // Deliberately NOT primary-only: the key is per enrollment
        // (`AgentConfig::for_org` scopes it), so org B's admin rotating org B's
        // key on a shared host touches nothing of org A's — the opposite of
        // `rc:agent.update` / `rc:agent.config`, which drive machine-wide
        // state. Every branch reports, refusals included: the operator is
        // looking at a security action "in flight" and each refusal has a
        // different fix. Two branches send no report. FR-155 P3-3's wait
        // ([`key_order`]), where an `[[orgs]]` loop of root's daemon on a Mac
        // keeps the order while the entry's overlay is off and the host holds
        // live work: the order stays on the server's row, delivered and
        // unanswered, and the connection's look carries it out when that work
        // ends. And FR-155 P3b's, where another run holds the one-row lock:
        // the order is kept the same way, and the connection's retry carries
        // it out once the lock is free.
        ServerMsg::KeyRotate { request_id } => {
            let step = key_order(
                ctx,
                tenant_id,
                &request_id,
                agent_cfg,
                remote_cfg,
                outbound_tx,
                peers.len(),
                || ctx.key_orders.live_work(),
                crate::key_rotation::mint_wg_identity,
            )
            .await;
            let KeyOrderStep::Rotated {
                secret_base64,
                key_epoch,
            } = step
            else {
                return Ok(());
            };
            // Let the report leave on this session before it ends — the
            // pump drains the outbound queue concurrently. Even if it is
            // lost, the join under the new key is what the server verifies.
            tokio::time::sleep(Duration::from_millis(300)).await;
            // Same teardown as `Goodbye`: the `?`-propagated Err below
            // would otherwise skip it and leave peers to a 10–30 s
            // silence-detect instead of a clean close.
            peers.end_connection(ConnExit::KeyRotated).await;
            close_all_tunnel_peers(tunnel_peers, ConnExit::KeyRotated).await;
            // FR-158 P3a — nor does a key rotation.
            kept_quic_peers.end_all(tunnel_quic_peers, ConnExit::KeyRotated);
            close_all_tunnel_quic_peers(tunnel_quic_peers).await;
            // #4690 — the setups are left to the sweep after this
            // connection (`run`). This teardown closes every remote-control
            // peer, kept ones included, so those sessions' setups go there; a
            // session still waiting for its offer keeps its own, for its
            // offer under the new key, since the device's standing goes on.
            // A GUI worker's delegated sessions keep theirs while its side
            // holds their peers.
            // #4780 — then the socket ends with a close frame, read to the
            // server's answer, as at every end the daemon chooses, and the
            // loop joins under the new key.
            return Err(end_on_key_rotation(ws, secret_base64, key_epoch).await);
        }

        // Multi-org — "Add to another organization" from the admin UI: enroll
        // this machine into a SECOND org on the same server, from a pushed
        // single-use token, and bring that org's loop up without a restart.
        ServerMsg::JoinOrg {
            enrollment_token,
            label,
            overlay_mode,
        } => {
            // Same escalation guard as `rc:agent.update`: only the PRIMARY
            // enrollment may add orgs. A secondary org's admin borrows this
            // device — it must not be able to hand it to further orgs.
            if !ctx.is_primary {
                warn!(
                    org = %ctx.label,
                    "rc:agent.join_org ignored — only the primary enrollment may \
                     add organizations"
                );
                return Ok(());
            }
            // Off-loop: the join makes an HTTP round-trip and takes the
            // config write lock. The message loop must keep pumping (a
            // blocked loop trips the watchdog + the receive-liveness
            // deadline).
            let cfg = agent_cfg.clone();
            tokio::spawn(async move {
                match crate::org_join::join_from_push(
                    &cfg,
                    &enrollment_token,
                    label.as_deref(),
                    overlay_mode.as_deref(),
                )
                .await
                {
                    Ok(outcome) => info!(?outcome, "rc:agent.join_org applied"),
                    Err(e) => {
                        warn!(error = %format!("{e:#}"), "rc:agent.join_org failed")
                    }
                }
            });
        }

        // FR-52 P3c — an outsider's login, relayed by the server. Answered in
        // a task, not inline: the live config read waits on the config lock,
        // which `rc password set` holds across an Argon2 derivation, and the
        // control loop must not stall behind it. Answered in EVERY build —
        // this one included when it has no credential stack — because every
        // build advertises `external-access` and a silent device would make
        // the server wait out its bound.
        ServerMsg::ExtauthKe1 {
            attempt_id,
            principal,
            ke1,
        } => {
            let (is_primary, remote_cfg, tx) =
                (ctx.is_primary, remote_cfg.clone(), outbound_tx.clone());
            tokio::spawn(async move {
                let reply =
                    crate::extauth::on_ke1(is_primary, &remote_cfg, attempt_id, principal, &ke1)
                        .await;
                let _ = tx.send(reply).await;
            });
        }
        ServerMsg::ExtauthKe3 {
            attempt_id,
            principal,
            ke3,
        } => {
            let (is_primary, remote_cfg, tx) =
                (ctx.is_primary, remote_cfg.clone(), outbound_tx.clone());
            tokio::spawn(async move {
                let reply =
                    crate::extauth::on_ke3(is_primary, &remote_cfg, attempt_id, principal, &ke3)
                        .await;
                let _ = tx.send(reply).await;
            });
        }

        // FR-163 P2 — the forward gate, deciding a flow of a tunnel session
        // again, does not admit it: the flow ends at every end this device is
        // of it, with `server_terminated`, and the session goes on
        // ([`end_tunnel_flow`]). The server sends these only to a device that
        // says `tunnel-flow-end`; the agent origin's flows are the tunnel
        // driver's, which `client_mgr` passes this frame by.
        ServerMsg::TcpFlowEnd {
            session_id,
            flow_id,
        } => {
            end_tunnel_flow(session_id, flow_id, ProtocolKind::Tcp, access_ends());
        }
        ServerMsg::UdpFlowEnd {
            session_id,
            flow_id,
        } => {
            end_tunnel_flow(session_id, flow_id, ProtocolKind::Udp, access_ends());
        }

        // Remaining tunnel-flow `ServerMsg` variants
        // (TunnelOpened / TcpForwardAccept / TcpForwardReject /
        // TcpHalfClose / TcpClosed / TunnelRevoked) target the
        // browser-side tunnel-client, not the agent. Catch-all +
        // debug log so a misrouted message is visible but doesn't
        // trip a "non-exhaustive match" build error if the variants
        // change shape later.
        //
        // `#[allow(unreachable_patterns)]` because in a checkout where
        // the tunnel `ServerMsg` variants haven't landed yet (e.g.
        // master before the T2 wire types merge), the explicit arms
        // above already cover every variant and clippy flags this
        // arm as dead. The allow makes the same source compile both
        // before and after the variants land. See CLAUDE.md
        // "Defensive enum catch-alls" rule.
        #[allow(unreachable_patterns)]
        other => {
            debug!(
                ?other,
                "tunnel-side ServerMsg routed to agent signaling — ignoring"
            );
        }
    }
    Ok(())
}

/// #2551 — the `t` tag of a server message, read from its raw JSON without
/// building the message a second time: the stage a `ws.text` arm is refined
/// to, so a stall in the dispatch names the message it was handling.
fn server_msg_tag(text: &str) -> Option<&str> {
    #[derive(serde::Deserialize)]
    struct Tag<'a> {
        #[serde(borrow)]
        t: &'a str,
    }
    serde_json::from_str::<Tag<'_>>(text).ok().map(|tag| tag.t)
}

/// The `t` of a text frame that did not decode as a [`ServerMsg`]: the
/// decode-failure arm WARNs for an `rc:` tag (a frame of ours this build
/// cannot read) and logs anything else at debug. Owned, unlike
/// [`server_msg_tag`], so an escaped tag still reads.
fn undecodable_frame_tag(text: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| v.get("t")?.as_str().map(str::to_string))
}

/// What a control connection's end needs of a tunnel peer: its close.
/// [`crate::tunnel::peer::AgentTunnelPeer`] in the daemon, a counting
/// stand-in in the tests.
pub(crate) trait TunnelPeerClose: Send + Sync + 'static {
    /// Close the peer, and every socket its ICE agent owns with it.
    fn close(&self) -> impl std::future::Future<Output = ()> + Send + '_;
}

impl TunnelPeerClose for crate::tunnel::peer::AgentTunnelPeer {
    fn close(&self) -> impl std::future::Future<Output = ()> + Send + '_ {
        crate::tunnel::peer::AgentTunnelPeer::close(self)
    }
}

/// FR-22 P5-0 — how a control connection's end runs its tunnel peers' closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TunnelSweep {
    /// Every close at once, and the loop waits for them all.
    Waited,
    /// One close at a time, on a task the loop does not wait for.
    InTurn,
    /// Every close at once, on tasks the loop does not wait for.
    Together,
}

/// FR-22 P5-0 — the sweep each exit gets. No wildcard arm: an exit added later
/// does not compile until it is placed here.
///
/// **The process may end next** (a shutdown, and a goodbye that removes the
/// primary org's install: `FatalGoodbye`, exit 7): the loop waits. A close
/// left to a task of its own there would be cut with the runtime, and the
/// tunnel's client would learn of the end by silence. The wait holds where the
/// stop waits for this loop: the primary org's, on a stop the daemon decided
/// itself (an update, a rollback, a requested restart) and before exit 7. A
/// stop from the operating system (a signal, a service stop) waits 200 ms for
/// the loops and goes on to end the runtime whatever a loop is still doing
/// (`app.rs`, the signal arms of the daemon's wait for a stop), and no wait
/// here extends that. There, every close having started at once is what gets
/// each the most of that time.
///
/// **The computer may suspend next** (the goodbye before a sleep): one close
/// at a time, as before P5-0, on a task the loop does not wait for. A close
/// the suspend lands in goes on at the wake: the sleep costs its ceiling one
/// step ([`crate::peer_close`], #4593). Before #4593 it was cut there where
/// the clock counts the sleep (Windows, #3530), and in turn kept that to one
/// peer: the order stays. `run` holds the next dial until the wake either way.
///
/// **Every other exit**: the daemon lives on and the next connection follows,
/// by a dial or on the socket a hand-over opened. Neither waits for a close.
fn tunnel_sweep_at(exit: ConnExit) -> TunnelSweep {
    match exit {
        ConnExit::Shutdown | ConnExit::Goodbye => TunnelSweep::Waited,
        ConnExit::Sleep => TunnelSweep::InTurn,
        ConnExit::ResumeFromSuspend
        | ConnExit::RxDeadline
        | ConnExit::NetChangeProbe
        | ConnExit::NetChangeReprobe
        | ConnExit::KeepaliveUnanswered
        | ConnExit::KeepaliveSendFailed
        | ConnExit::NetChangePingFailed
        | ConnExit::HeartbeatSendFailed
        | ConnExit::OutboundFlushFailed
        | ConnExit::PongReplyFailed
        | ConnExit::ServerClosed
        | ConnExit::ReadError
        | ConnExit::PongRttDegraded
        | ConnExit::KeyRotated
        | ConnExit::Handover
        | ConnExit::Rekey => TunnelSweep::Together,
    }
}

/// T2.10d: tear down every tunnel peer when the control connection ends by
/// `exit`. Cheap no-op when the map is empty (normal for agents that never
/// serve a tunnel).
///
/// FR-22 P5-0 — the closes run off the loop, on tasks of their own, each
/// through [`close_within_budget`] so that an overrun still says so.
/// [`tunnel_sweep_at`] says how at each exit: all at once or, before a sleep,
/// in turn, and whether the loop waits for them. Before, the closes ran one
/// after the other and every exit waited for each, so the dial after a
/// network change could start N budgets late, with the device unreachable
/// meanwhile.
///
/// ⚠️ A task is what starts a close. `AgentTunnelPeer::close` does nothing
/// until it is polled, so "not waiting" must never become "dropping the
/// future". An idle flow ends only when `close` cancels it (#2129): a peer
/// whose close never started keeps its flows and their sockets, and the `Drop`
/// net under it is the best case.
///
/// The tasks carry the caller's span. On a daemon with several orgs an overrun
/// and the count name their org, as the loop's own lines do.
async fn close_all_tunnel_peers<P: TunnelPeerClose>(
    tunnel_peers: &mut HashMap<bson::oid::ObjectId, Arc<P>>,
    exit: ConnExit,
) {
    sweep_tunnel_peers(tunnel_peers, tunnel_sweep_at(exit), exit.label()).await;
}

/// The label of a sweep no exit arm asked for (see
/// [`close_stranded_tunnel_peers`]). The session table's own net says the same
/// word for the sessions such a connection left.
const STRANDED_SWEEP: &str = "connection_ended";

/// #4592 — a connection ended without its exit arm (a `?`, such as a failed
/// send of an answer): the tunnel peers it left in `run`'s maps close here.
/// After an arm ran, both maps are empty and this does nothing.
///
/// Such a way out is a path that ended, and a dial follows it: the WebRTC
/// peers close together and off the loop, and the QUIC peers are parked or
/// ended as a transient exit does. Before, both maps were locals of
/// `connect_once`, so a `?` dropped them, and dropping a WebRTC tunnel peer
/// closes nothing (see [`close_all_tunnel_peers`]).
async fn close_stranded_tunnel_peers<P: TunnelPeerClose>(
    tunnel_peers: &mut HashMap<bson::oid::ObjectId, Arc<P>>,
    tunnel_quic_peers: &mut TunnelQuicPeers,
    tenant: &str,
) {
    if tunnel_peers.is_empty() && tunnel_quic_peers.is_empty() {
        return;
    }
    warn!(
        webrtc = tunnel_peers.len(),
        quic = tunnel_quic_peers.len(),
        "a connection ended without its exit arm; closing the tunnel peers it left"
    );
    sweep_tunnel_peers(tunnel_peers, TunnelSweep::Together, STRANDED_SWEEP).await;
    park_quic_peers(tunnel_quic_peers, tenant, tunnel_peers_survive_enabled()).await;
}

/// [`close_all_tunnel_peers`], with the sweep and the word its line says read
/// by the caller.
async fn sweep_tunnel_peers<P: TunnelPeerClose>(
    tunnel_peers: &mut HashMap<bson::oid::ObjectId, Arc<P>>,
    sweep: TunnelSweep,
    exit: &'static str,
) {
    if tunnel_peers.is_empty() {
        return;
    }
    let count = tunnel_peers.len();
    let started = tokio::time::Instant::now();
    let span = tracing::Span::current();
    let closes: Vec<tokio::task::JoinHandle<()>> = match sweep {
        TunnelSweep::InTurn => {
            let peers: Vec<(bson::oid::ObjectId, Arc<P>)> = tunnel_peers.drain().collect();
            let in_turn = async move {
                for (session_id, peer) in peers {
                    close_tunnel_peer(session_id, peer).await;
                }
            };
            vec![tokio::spawn(tracing::Instrument::instrument(
                in_turn,
                span.clone(),
            ))]
        }
        TunnelSweep::Waited | TunnelSweep::Together => tunnel_peers
            .drain()
            .map(|(session_id, peer)| {
                tokio::spawn(tracing::Instrument::instrument(
                    close_tunnel_peer(session_id, peer),
                    span.clone(),
                ))
            })
            .collect(),
    };
    let all_closed = async move {
        for close in closes {
            // The peer's own close catches its panics (`peer_close`), so this
            // is the rest of it: a flow's cancel, or the runtime going away.
            if let Err(e) = close.await {
                warn!(%e, "a tunnel peer's close did not run to its end");
            }
        }
        info!(
            count,
            exit,
            took_ms = started.elapsed().as_millis() as u64,
            "torn down agent tunnel peers on ws disconnect"
        );
    };
    if sweep == TunnelSweep::Waited {
        all_closed.await;
    } else {
        tokio::spawn(tracing::Instrument::instrument(all_closed, span));
    }
}

/// One tunnel peer's close, within the same bound as the session table's.
async fn close_tunnel_peer<P: TunnelPeerClose>(session_id: bson::oid::ObjectId, peer: Arc<P>) {
    close_within_budget(peer.close(), session_id, "tunnel_ws_disconnect").await;
}

/// #1754 — what the reap arm took out of the session maps for a session
/// whose client is gone.
enum ReapedTunnelPeer {
    WebRtc(Arc<crate::tunnel::peer::AgentTunnelPeer>),
    Quic(Arc<crate::tunnel::quic_peer::AgentQuicPeer>),
}

impl ReapedTunnelPeer {
    fn transport(&self) -> &'static str {
        match self {
            ReapedTunnelPeer::WebRtc(_) => "webrtc-dc",
            ReapedTunnelPeer::Quic(_) => "quic",
        }
    }
}

/// #1754 — the reap arm's decision, kept apart from the arm so it can be
/// locked by a test: remove `session_id` from BOTH maps and hand back what was
/// held, or `None` when neither held it — in which case the arm does nothing
/// at all, and in particular sends no `rc:tunnel.terminate`. A session lives
/// on one data plane, but both maps are cleared regardless so a stale entry
/// can never survive its twin. When both held it, the WebRTC peer is handed
/// back and the QUIC one is ended here
/// ([`crate::tunnel::quic_peer::AgentQuicPeer::end`], #4721). Removing (not
/// reading) is what makes a second report for the same session — a peer's
/// own close fires the same handlers — a no-op rather than a second close and
/// a second terminate.
fn take_reaped_tunnel_peer(
    session_id: bson::oid::ObjectId,
    tunnel_peers: &mut HashMap<bson::oid::ObjectId, Arc<crate::tunnel::peer::AgentTunnelPeer>>,
    tunnel_quic_peers: &mut TunnelQuicPeers,
) -> Option<ReapedTunnelPeer> {
    let webrtc = tunnel_peers.remove(&session_id);
    let quic = tunnel_quic_peers.remove(&session_id);
    match (webrtc, quic) {
        (Some(peer), twin) => {
            if let Some(twin) = twin {
                twin.end();
            }
            Some(ReapedTunnelPeer::WebRtc(peer))
        }
        (None, Some(peer)) => Some(ReapedTunnelPeer::Quic(peer)),
        (None, None) => None,
    }
}

/// #4721 — put `peer` in the org loop's map for `session_id`, as each
/// flavour's ready does (relay, direct, quic-derp-v1) and the R3 reclaim,
/// FR-158's claim with it.
/// The map holds one peer a session, and the same peer held again stays. A
/// peer that a new one displaces leaves the map ended
/// ([`crate::tunnel::quic_peer::AgentQuicPeer::end`]), its accept loop
/// stopped before the end closes anything: that loop reports its end by
/// session alone, and the session is the new peer's now, so its report
/// would reap the new peer.
fn hold_tunnel_quic_peer(
    map: &mut TunnelQuicPeers,
    session_id: bson::oid::ObjectId,
    peer: Arc<crate::tunnel::quic_peer::AgentQuicPeer>,
) {
    if let Some(displaced) = map.insert(session_id, Arc::clone(&peer))
        && !Arc::ptr_eq(&displaced, &peer)
    {
        warn!(%session_id, "tunnel quic: a peer already held this session — ending the displaced one");
        displaced.close();
        displaced.end();
    }
}

/// Phase 1d (quic-v1): at a control connection's end, take every QUIC
/// tunnel peer out of the map, then end each
/// ([`crate::tunnel::quic_peer::AgentQuicPeer::end`], #4721). `end` is
/// synchronous, so unlike [`close_all_tunnel_peers`] there's no per-peer
/// `.await`. Cheap no-op when the map is empty (normal for non-QUIC agents).
async fn close_all_tunnel_quic_peers(tunnel_quic_peers: &mut TunnelQuicPeers) {
    if tunnel_quic_peers.is_empty() {
        return;
    }
    let peers: Vec<_> = tunnel_quic_peers.drain().map(|(_, peer)| peer).collect();
    for peer in &peers {
        peer.end();
    }
    info!(
        count = peers.len(),
        "torn down agent QUIC tunnel peers on ws disconnect"
    );
}

/// Per tenant, the QUIC sessions a terminate or a reap took out of the map
/// without closing their connection, each by its link for
/// [`crate::tunnel::quic_peer::ENDED_SESSION_TTL`]: a terminate that asks to
/// close the connection reaches the session whichever order the frames
/// arrive in. Process-wide, like [`TUNNEL_QUIC_SURVIVAL`], so a control-WS
/// reconnect between the two frames keeps it. A kept link holds no
/// socket.
static ENDED_QUIC_SESSIONS: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::BTreeMap<String, crate::tunnel::quic_peer::EndedQuicSessions>,
    >,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));

/// Keep `link` for `session_id` in [`ENDED_QUIC_SESSIONS`].
fn keep_ended_quic_session(
    tenant: &str,
    session_id: bson::oid::ObjectId,
    link: crate::tunnel::quic_peer::SessionLink,
) {
    ENDED_QUIC_SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(tenant.to_string())
        .or_default()
        .record(session_id, link);
}

/// `rc:tunnel.terminate` on the QUIC data plane. One that asks to close the
/// connection ends the session ([`crate::tunnel::quic_peer::AgentQuicPeer::end`]):
/// the peer in the map, or else the one an earlier terminate or reap took
/// out of it ([`ENDED_QUIC_SESSIONS`]). Any other closes the peer, which
/// stops its accept loop (the endpoint drops with the last `Arc`), and keeps
/// its link. Returns whether a session was ended.
fn terminate_quic_session(
    tunnel_quic_peers: &mut TunnelQuicPeers,
    tenant: &str,
    session_id: bson::oid::ObjectId,
    close_connection: bool,
) -> bool {
    let peer = tunnel_quic_peers.remove(&session_id);
    if close_connection {
        if let Some(peer) = peer {
            peer.end();
            return true;
        }
        let ended = ENDED_QUIC_SESSIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(tenant)
            .is_some_and(|sessions| sessions.end(session_id));
        if ended {
            info!(%session_id, "tunnel quic: session ended after an earlier terminate");
        }
        return ended;
    }
    if let Some(peer) = peer {
        peer.close();
        keep_ended_quic_session(tenant, session_id, peer.link());
    }
    false
}

/// #1754 — the reap arm's QUIC half: [`crate::tunnel::quic_peer::AgentQuicPeer::reap`].
/// A connection still up keeps its link, as after a terminate that does not
/// ask to close it.
fn reap_quic_peer(
    tenant: &str,
    session_id: bson::oid::ObjectId,
    peer: &crate::tunnel::quic_peer::AgentQuicPeer,
) {
    if !peer.reap() {
        keep_ended_quic_session(tenant, session_id, peer.link());
    }
}

/// FR-158 P3a — the exit's kept table for this org loop's QUIC tunnel peers
/// ([`crate::tunnel::kept`]).
type KeptQuicPeers = crate::tunnel::kept::KeptTunnels<crate::tunnel::quic_peer::AgentQuicPeer>;

/// FR-158 P3a — `rc:tunnel.terminate` on the QUIC data plane, the kept table
/// first: a terminate for a session whose claim the table holds, a refused
/// claim among them, ends the session with its deadline. Then
/// [`terminate_quic_session`], as before.
fn terminate_tunnel_quic_session(
    tunnel_quic_peers: &mut TunnelQuicPeers,
    kept_quic_peers: &mut KeptQuicPeers,
    tenant: &str,
    session_id: bson::oid::ObjectId,
    close_connection: bool,
) -> bool {
    // The claim leaves the table whatever the terminate asks.
    let claimed = kept_quic_peers.settle(session_id, tunnel_quic_peers);
    terminate_quic_session(
        tunnel_quic_peers,
        tenant,
        session_id,
        close_connection || claimed,
    )
}

/// FR-158 P3a — what the exit answers to `rc:tunnel.resumed`:
/// `rc:tunnel.terminate` for a session it does not hold. With the switch off
/// the frame is not this connection's, and it answers nothing.
///
/// FR-163 P2 — for a claim it settles, or a repeated answer, the session goes
/// on, and the pod that answered may hold no record of its flows: while
/// `flow_end` (the device's [`access_ends`]) is on, the answer is the flows of
/// the session this device carries as its exit ([`report_tunnel_flows`]).
fn answer_tunnel_resumed(
    kept_quic_peers: &mut KeptQuicPeers,
    tunnel_quic_peers: &mut TunnelQuicPeers,
    session_id: bson::oid::ObjectId,
    flow_end: bool,
) -> Option<ClientMsg> {
    use crate::tunnel::kept::Resumed;
    match kept_quic_peers.resumed(session_id, tunnel_quic_peers) {
        Resumed::NotHeld => Some(ClientMsg::TunnelTerminate {
            session_id,
            reason: CloseReason::IoError,
        }),
        Resumed::Settled | Resumed::Duplicate => report_tunnel_flows(session_id, flow_end),
        Resumed::Ignored => None,
    }
}

/// FR-163 P2 — `rc:tunnel.flows`: the flows of `session_id` this device
/// carries as its exit and that are not ended, with what each dialed, at most
/// `tunnel_core::live_flows::MAX_FLOWS_PER_SESSION`. `None` while `on` (the
/// device's [`access_ends`]) is off, as the device then does not say
/// `tunnel-flow-end`, and for a session it carries no flow of. The server takes
/// it as flows to decide again, never as a grant.
fn report_tunnel_flows(session_id: bson::oid::ObjectId, on: bool) -> Option<ClientMsg> {
    if !on {
        return None;
    }
    let flows = tunnel_core::live_flows::live_flows()
        .report(session_id, tunnel_core::live_flows::FlowSide::Exit);
    (!flows.is_empty()).then_some(ClientMsg::TunnelFlows { session_id, flows })
}

/// FR-163 P2 — hold the flow the server asks this exit to dial in the
/// process's live flows (`tunnel_core::live_flows`), from the arm that read the
/// request, so an `rc:tunnel.tcp.end` / `rc:tunnel.udp.end` that follows it on
/// this connection finds it. Its handler holds the guard, and the flow leaves
/// the registry when the handler returns.
fn exit_flow(
    session_id: bson::oid::ObjectId,
    flow_id: u32,
    proto: ProtocolKind,
    dst_host: &str,
    dst_port: u16,
) -> tunnel_core::live_flows::LiveFlow {
    tunnel_core::live_flows::live_flows().register(
        session_id,
        flow_id,
        tunnel_core::live_flows::FlowSide::Exit,
        proto,
        dst_host,
        dst_port,
    )
}

/// FR-163 P2 — `rc:tunnel.tcp.end` / `rc:tunnel.udp.end`: end the flow at
/// every end this process is of it, the exit's handler and an agent origin's
/// local flow alike, while the session goes on. While `on` (the device's
/// [`access_ends`]) is off, the device does not say `tunnel-flow-end` and a
/// frame that still arrives ends nothing. Returns how many ends it ended.
fn end_tunnel_flow(
    session_id: bson::oid::ObjectId,
    flow_id: u32,
    proto: ProtocolKind,
    on: bool,
) -> usize {
    if !on {
        warn!(
            %session_id, flow_id, ?proto,
            "rc:tunnel flow end ignored — ROOMLERD_ACCESS_ENDS is off on this device"
        );
        return 0;
    }
    let ended = tunnel_core::live_flows::live_flows().end(session_id, flow_id, proto);
    if ended > 0 {
        info!(%session_id, flow_id, ?proto, ended, "rc:tunnel flow ended at the server's word");
    } else {
        debug!(%session_id, flow_id, ?proto, "rc:tunnel flow end for a flow this process does not carry");
    }
    ended
}

/// R3 — per-tenant stash of QUIC tunnel peers that SURVIVE a transient
/// control-WS reattach. QUIC flows self-signal over their own streams (no
/// welded control-WS sender — see `tunnel_core::forward::run_flow_quic`), so
/// an established QUIC/derp data plane keeps flowing while the control WS
/// re-establishes; the server-side grace (`ROOMLER__RC__TUNNEL_GRACE_SECS`)
/// keeps the session from being terminated meanwhile. Gated on
/// `tunnel_peers_survive_reattach` (default off ⇒ pre-R3 byte-identical).
/// Size-capped so a long agent outage (client re-opened elsewhere ⇒ orphaned
/// peers) can't leak sockets without bound. #4719 — every way out of the
/// stash but a reclaim's re-adoption ends the peer
/// ([`crate::tunnel::quic_peer::AgentQuicPeer::end`]) once the stash's lock is
/// released: past the cap, displaced by a park for its own session, at a
/// reclaim that reads the switch off or finds its accept loop ended, and at
/// the end of its org's loop ([`EndParkedQuicPeers`]).
/// A control-WS session's live QUIC tunnel peers, keyed by tunnel session id.
type TunnelQuicPeers = HashMap<bson::oid::ObjectId, Arc<crate::tunnel::quic_peer::AgentQuicPeer>>;

static TUNNEL_QUIC_SURVIVAL: std::sync::LazyLock<
    std::sync::Mutex<std::collections::BTreeMap<String, TunnelQuicPeers>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::BTreeMap::new()));

/// Max surviving QUIC sessions stashed per tenant (orphan-leak bound).
const TUNNEL_QUIC_SURVIVAL_CAP: usize = 32;

/// The R3 agent gate (`ROOMLERD_TUNNEL_PEERS_SURVIVE_REATTACH`, default
/// off). Read per exit so a live `roomler config set` + restart flips it.
fn tunnel_peers_survive_enabled() -> bool {
    tunnel_core::env::flag("TUNNEL_PEERS_SURVIVE_REATTACH", false)
}

/// FR-158 P3a — the exit's switch (`ROOMLERD_TUNNEL_SESSIONS_SURVIVE_REATTACH`,
/// default off), read once a connection, at its hello: with it on the hello
/// says `tunnel-resume`, and a window the server announces lets the kept
/// table keep this device's live quic-v1 exit sessions.
fn tunnel_sessions_survive_enabled() -> bool {
    tunnel_core::env::flag("TUNNEL_SESSIONS_SURVIVE_REATTACH", false)
}

/// Reclaim the tenant's stashed QUIC peers at the start of a control-WS
/// session. Empty when the flag is off: what an earlier exit parked for the
/// tenant is then ended (#4719), and a device that never turns R3 on has
/// parked none.
fn reclaim_survived_quic_peers(tenant: &str) -> TunnelQuicPeers {
    reclaim_quic_peers(tenant, tunnel_peers_survive_enabled())
}

/// [`reclaim_survived_quic_peers`], with the R3 gate read by the caller.
fn reclaim_quic_peers(tenant: &str, survive: bool) -> TunnelQuicPeers {
    let mut map = take_parked_quic_peers(tenant);
    if !survive {
        end_quic_peers_out_of_stash(map.into_values(), "r3_off");
        return HashMap::new();
    }
    end_parked_quic_corpses(&mut map);
    if !map.is_empty() {
        info!(
            count = map.len(),
            "R3: reclaimed surviving QUIC tunnel peers across control-WS reattach"
        );
    }
    map
}

/// #1754 — take out of a reclaimed R3 stash every peer whose one connection
/// already ended while it was parked (the client gave up during the
/// outage). Such a peer is a corpse: re-adopted into the new session's map,
/// its endpoint socket and, on the relayed flavours, its TURN allocation
/// would live until a terminate that a client already gone never sends.
/// Its own report on the reap channel is answered by an empty map. #4719 —
/// each is ended ([`crate::tunnel::quic_peer::AgentQuicPeer::end`]). Returns
/// how many were ended.
fn end_parked_quic_corpses(map: &mut TunnelQuicPeers) -> usize {
    let mut corpses = Vec::new();
    map.retain(|sid, peer| {
        if !peer.accept_ended() {
            return true;
        }
        info!(session_id = %sid, "R3: ending a parked QUIC tunnel peer whose client left during the reattach (#1754)");
        corpses.push(Arc::clone(peer));
        false
    });
    let ended = corpses.len();
    end_quic_peers_out_of_stash(corpses, "accept_ended");
    ended
}

/// On a TRANSIENT control-WS exit (RX deadline, resume-skew, netstate probe,
/// pong-RTT, read/write/pong error): STASH the QUIC peers so they survive to
/// the next session (flag on), or end them (flag off, #4721). TERMINAL
/// exits — shutdown, `Goodbye` and a key rotation — call
/// [`close_all_tunnel_quic_peers`] directly instead (a re-registration or a
/// delete must not keep peers).
///
/// FR-158 P3a — the kept table looks first, at `exit`: while the connection
/// keeps (its switch on and a window), it takes the map and R3 parks
/// nothing; otherwise R3's park runs exactly as before.
async fn park_survived_quic_peers(
    tunnel_quic_peers: &mut TunnelQuicPeers,
    kept_quic_peers: &mut KeptQuicPeers,
    tenant: &str,
    exit: ConnExit,
) {
    if kept_quic_peers.detach(tunnel_quic_peers, Some(exit)) {
        return;
    }
    park_quic_peers(tunnel_quic_peers, tenant, tunnel_peers_survive_enabled()).await;
}

/// [`park_survived_quic_peers`], with the R3 gate read by the caller. The
/// stash holds one peer a session and [`TUNNEL_QUIC_SURVIVAL_CAP`] a tenant:
/// a peer that a park displaces for its own session, and each one past the
/// cap, leaves it ended (#4719).
async fn park_quic_peers(tunnel_quic_peers: &mut TunnelQuicPeers, tenant: &str, survive: bool) {
    if !survive {
        close_all_tunnel_quic_peers(tunnel_quic_peers).await;
        return;
    }
    if tunnel_quic_peers.is_empty() {
        return;
    }
    let count = tunnel_quic_peers.len();
    let mut out = Vec::new();
    let stashed = {
        let mut stash = TUNNEL_QUIC_SURVIVAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let slot = stash.entry(tenant.to_string()).or_default();
        for (sid, peer) in tunnel_quic_peers.drain() {
            // The same peer parked again stays; another one leaves.
            if let Some(held) = slot.insert(sid, Arc::clone(&peer))
                && !Arc::ptr_eq(&held, &peer)
            {
                out.push(held);
            }
        }
        while slot.len() > TUNNEL_QUIC_SURVIVAL_CAP {
            let Some(k) = slot.keys().next().cloned() else {
                break;
            };
            out.extend(slot.remove(&k));
        }
        slot.len()
    };
    // The stash's lock is released here.
    end_quic_peers_out_of_stash(out, "park");
    info!(
        count,
        stashed, "R3: parked QUIC tunnel peers to survive the control-WS reattach"
    );
}

/// #4719 — `tenant`'s slot taken out of R3's stash
/// ([`TUNNEL_QUIC_SURVIVAL`]), under its lock and for no longer.
fn take_parked_quic_peers(tenant: &str) -> TunnelQuicPeers {
    TUNNEL_QUIC_SURVIVAL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(tenant)
        .unwrap_or_default()
}

/// #4719 — end each peer that leaves R3's stash and is not re-adopted
/// ([`crate::tunnel::quic_peer::AgentQuicPeer::end`]), with one line that says
/// how many and which way out. The caller took them out under the stash's
/// lock and calls this once it is released.
fn end_quic_peers_out_of_stash(
    peers: impl IntoIterator<Item = Arc<crate::tunnel::quic_peer::AgentQuicPeer>>,
    way: &'static str,
) {
    let peers: Vec<_> = peers.into_iter().collect();
    if peers.is_empty() {
        return;
    }
    for peer in &peers {
        peer.end();
    }
    info!(
        count = peers.len(),
        way, "R3: ended QUIC tunnel peers that left the stash"
    );
}

/// #4719 — what an org's loop (`run`) parked in R3's stash ends with the
/// loop, however the loop ends: a return, a `?`, or its task dropped. No
/// connection of it comes back to reclaim it.
struct EndParkedQuicPeers(String);

impl Drop for EndParkedQuicPeers {
    fn drop(&mut self) {
        end_quic_peers_out_of_stash(
            take_parked_quic_peers(&self.0).into_values(),
            "org_loop_ended",
        );
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// What the control socket yields: a frame, its error, or its end.
type Inbound = Option<Result<Message, tokio_tungstenite::tungstenite::Error>>;

/// FR-22 P5b — what the socket has to read right now, without waiting for
/// it: one poll. `None` is a socket with nothing ready. What it did read is
/// the loop's to handle, through [`next_inbound`].
///
/// ⚠️ The poll runs outside the task's cooperative budget. A task that has
/// spent its budget is told "not ready" by every socket, so a frame that is
/// there would read as silence, and a working socket would be handed over.
fn last_look(ws: &mut Ws) -> Option<Inbound> {
    futures::FutureExt::now_or_never(tokio::task::unconstrained(ws.next()))
}

/// Whether what a last look read is the socket's answer: a frame, and not the
/// one that says the socket is closing. A socket that has ended, failed or is
/// closing is no answer.
fn answers(ready: &Option<Inbound>) -> bool {
    matches!(ready, Some(Some(Ok(frame))) if !frame.is_close())
}

/// The loop's next inbound: what a last look already read off the socket,
/// else the socket's next. A wait dropped here loses nothing: the stash is
/// handed over only by a poll that completes.
async fn next_inbound(ws: &mut Ws, looked: &mut Option<Inbound>) -> Inbound {
    match looked.take() {
        Some(inbound) => inbound,
        None => ws.next().await,
    }
}

/// Whether the socket has shown life since the net-change probe at `probed`:
/// no ping of ours is waiting for its pong, or a frame arrived since. The
/// verdict at the keepalive ticks, and the hand-over's last look, read it.
fn probe_answered(
    outstanding_ping: Option<std::time::Instant>,
    last_rx: std::time::Instant,
    probed: std::time::Instant,
) -> bool {
    outstanding_ping.is_none() || last_rx.elapsed() < probed.elapsed()
}

/// Single choke point for every frame written to the control WS, bounded
/// by `WS_SEND_TIMEOUT` (see its doc for the field failure this exists
/// for). A timeout is reported as an ordinary send error so every caller
/// takes its existing failed-send path — which for all of them means
/// cycling the connection. Cancelling a tungstenite send mid-flush is
/// safe here because no caller reuses the stream after an error.
async fn send_frame(ws: &mut Ws, frame: Message) -> Result<()> {
    match tokio::time::timeout(WS_SEND_TIMEOUT, ws.send(frame)).await {
        Ok(res) => res.context("ws send"),
        Err(_elapsed) => Err(anyhow::anyhow!(
            "ws send wedged for {} s (route captured mid-flight?) — cycling the connection",
            WS_SEND_TIMEOUT.as_secs()
        )),
    }
}

/// The next rc message the daemon delegated to us, or never if this process is
/// not a supervised worker.
///
/// `pending()` rather than an `Option` arm with a guard: a `select!` branch
/// that is simply never ready is the honest encoding of "this process is not a
/// worker", and it keeps the arm's body identical in both cases.
async fn next_delegated(
    rx: &mut Option<&mut mpsc::Receiver<crate::delegate::WorkerInbound>>,
) -> Option<crate::delegate::WorkerInbound> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// #3992 — the next word the attached worker says after the hello
/// ([`crate::delegate::DelegateHost::news`]), or never on a loop that does not
/// hold the host. Cancel-safe, as `changed` is.
async fn next_worker_news(
    news: &mut Option<tokio::sync::watch::Receiver<u64>>,
) -> Result<(), tokio::sync::watch::error::RecvError> {
    match news {
        Some(news) => news.changed().await,
        None => std::future::pending().await,
    }
}

/// Send one reply for a session, to wherever that session's replies go.
///
/// The WS path keeps its DIRECT write. That is not incidental: the outbound
/// queue is drained by an arm of the same `select!` that calls
/// `handle_server_msg`, so while that function runs — holding `&mut ws` — no
/// queued message can be written, and the SDP answer has therefore always
/// preceded the peer's first ICE candidate. A queued answer would lose that.
///
/// A DELEGATED session has one ordered queue for everything, so the answer may
/// follow the first candidates. Safe, and verified rather than assumed: the
/// controller buffers early ICE in `pendingRemoteIce` (`useRemoteControl.ts`)
/// exactly because `addIceCandidate` throws before `setRemoteDescription`, and
/// flushes it when the answer lands.
/// One `rc:session.stats` for `session_id`.
fn session_stats_msg(
    session_id: bson::oid::ObjectId,
    t: &crate::peer::SessionTelemetry,
    transfers: roomler_ai_remote_control::signaling::Transfers,
) -> ClientMsg {
    ClientMsg::SessionStats {
        session_id: session_id.to_hex(),
        bytes_sent: t.bytes_sent,
        bytes_recv: t.bytes_recv,
        fps: t.fps,
        rtt_ms: t.rtt_ms,
        keyframe_requests: t.keyframe_requests,
        input_events: t.input_events,
        shared_seconds: t.shared_seconds,
        mixed_dial_seconds: t.mixed_dial_seconds,
        transfers,
        // FR-102 P9c — absent until the carrier was observed, so an older
        // server never sees the key and a sample before `Connected` carries
        // nothing to misread.
        carrier: t.carrier.map(|c| c.as_str().to_string()),
        // FR-132 P1 — absent until the viewer said it counts decode errors,
        // so a zero on the wire is always a measured one.
        decode_errors: t.decode_errors,
        // FR-132 P1d — absent until the pump's first heartbeat, and from a
        // pump with no input form to name.
        video: t.video.clone(),
    }
}

/// Queue ONE `rc:session.stats` for a live session on THE PEER'S OWN SENDER —
/// the FR-43 P2b-2 seam every message about a session leaves through — with
/// the sample Wave 2 built inline. Shared by the 30 s heartbeat tick and the
/// FR-102 P9d carrier-ready trigger so the two cannot drift.
///
/// Why the peer's sender and not this connection's WS: on a supervised Mac
/// (FR-43) the GUI worker that holds a delegated session's peer is its OWN
/// enrollment with its own WS, while the session row carries the DAEMON's
/// `agent_id`. A sample written up the worker's WS matches nothing in
/// `merge_live_stats` (`{_id, agent_id: <the socket's>, ended_at: null}`) and
/// is dropped without a word — with the file notes it carried. The peer's
/// sender is the loop's `outbound_tx` for an own session (the `outbound_rx`
/// arm writes it to the WS one hop later) and the delegation channel for a
/// delegated one (`delegable_outbound` passes `SessionStats`; the daemon
/// relays it under its own identity). The worker also serves its OWN sessions
/// under its own row, which is why this is decided per peer, never
/// connection-wide.
///
/// - Real telemetry within [`SESSION_STATS_BUDGET`]. ⚠️ Never a zeros sample:
///   `merge_live_stats` `$set`s every counter, so a sample of zeros would
///   overwrite the server's live totals (the hazard [`final_session_stats`]'s
///   doc spells out). A telemetry timeout therefore SKIPS this peer — it takes
///   nothing and sends nothing.
/// - FR-101 P3 — the session's clipboard and file traffic ride along; the file
///   notes are TAKEN, so a sample that could not be queued hands them back
///   with [`crate::session_telemetry::SessionCounters::restore_file_notes`].
/// - FR-102 P9c — the recorded carrier rides it, once observed.
///
/// ⚠️ `try_send`, never `.send().await`: the loop that calls this is the loop
/// that drains `outbound_rx`, so awaiting a full queue would wait on itself. A
/// `Full` or `Closed` queue sends nothing this round — logged, the notes
/// restored, and the next tick retries. Best-effort either way: telemetry must
/// never tear down a working session, and the heartbeat frame is what proves
/// liveness. Returns whether a sample was queued.
async fn send_one_session_stats(
    session_id: bson::oid::ObjectId,
    peer: &AgentPeer,
    pump: &'static str,
) -> bool {
    let t = match tokio::time::timeout(SESSION_STATS_BUDGET, peer.telemetry()).await {
        Ok(t) => t,
        Err(_elapsed) => {
            warn!(
                %session_id,
                "session telemetry timed out — skipping its stats this round \
                 (wedged ICE after a network transition?)"
            );
            watchdog::tick(pump);
            return false;
        }
    };
    let transfers = crate::session_telemetry::counters(session_id).take_transfers();
    let msg = session_stats_msg(session_id, &t, transfers);
    match peer.outbound().try_send(msg) {
        Ok(()) => true,
        Err(e) => {
            let why = match &e {
                mpsc::error::TrySendError::Full(_) => "queue full",
                mpsc::error::TrySendError::Closed(_) => "queue closed",
            };
            debug!(%session_id, why, "session stats not queued this round — the next tick retries");
            if let ClientMsg::SessionStats { transfers, .. } = e.into_inner() {
                crate::session_telemetry::counters(session_id).restore_file_notes(transfers.files);
            }
            false
        }
    }
}

/// FR-101 P3 — the last `rc:session.stats` of a session that is ending, so
/// the clipboard and file traffic since the previous 30 s sample still
/// reaches the audit. A session shorter than one sample would otherwise
/// report nothing at all.
///
/// Taken before the peer closes: its telemetry needs the live connection,
/// and its counters are forgotten when it drops. `None` when the session
/// moved nothing worth auditing, or when its telemetry did not answer within
/// [`SESSION_STATS_BUDGET`]: a sample of zeros could overwrite the live
/// totals of a session the server has not ended yet.
pub(crate) async fn final_session_stats(
    session_id: bson::oid::ObjectId,
    peer: &AgentPeer,
) -> Option<ClientMsg> {
    let transfers = crate::session_telemetry::counters(session_id).take_transfers();
    if transfers.is_empty() {
        return None;
    }
    match tokio::time::timeout(SESSION_STATS_BUDGET, peer.telemetry()).await {
        Ok(t) => Some(session_stats_msg(session_id, &t, transfers)),
        Err(_elapsed) => {
            warn!(
                %session_id,
                files = transfers.files.len(),
                "final session stats: telemetry timed out — this session's last transfers go unreported"
            );
            None
        }
    }
}

async fn reply_for_session(
    ws: &mut Ws,
    delegated: Option<&mpsc::Sender<ClientMsg>>,
    msg: &ClientMsg,
) -> Result<()> {
    match delegated {
        Some(tx) => tx
            .send(msg.clone())
            .await
            .map_err(|_| anyhow::anyhow!("delegation queue closed")),
        None => send_msg(ws, msg).await,
    }
}

async fn send_msg(ws: &mut Ws, msg: &ClientMsg) -> Result<()> {
    let json = serde_json::to_string(msg).context("serialising ClientMsg")?;
    send_frame(ws, Message::text(json)).await
}

/// A ping's stamp: its `ws_epoch`-relative send time in millis.
fn ping_stamp(epoch: std::time::Instant) -> u64 {
    epoch.elapsed().as_millis() as u64
}

/// A ping's payload for a stamp: 8 bytes BE.
fn stamped_ping(stamp: u64) -> Vec<u8> {
    stamp.to_be_bytes().to_vec()
}

/// Keepalive ping payload: `ws_epoch`-relative send time in millis, 8 bytes
/// BE. RFC 6455 §5.5.3 makes the peer echo it verbatim in the pong, turning
/// every keepalive into an application-level RTT probe for free.
fn ping_payload(epoch: std::time::Instant) -> Vec<u8> {
    stamped_ping(ping_stamp(epoch))
}

/// The stamp a pong echoes. `None` for foreign shapes (an unsolicited server
/// pong, or a pre-upgrade peer that strips payloads).
pub(crate) fn pong_stamp(payload: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(payload.try_into().ok()?))
}

/// Decode a pong payload stamped by [`ping_payload`] into the measured
/// round trip. `None` for foreign shapes — those simply don't vote.
fn pong_rtt(payload: &[u8], epoch: std::time::Instant) -> Option<Duration> {
    let ms = pong_stamp(payload)?;
    let now = epoch.elapsed().as_millis() as u64;
    Some(Duration::from_millis(now.saturating_sub(ms)))
}

/// The device's SSH host public key for the hello, or empty.
///
/// Two cfg'd items rather than one function with an inner `#[cfg]` expression:
/// the `ssh` module is gated on the OVERLAY features (no overlay ⇒ no address
/// to serve SSH on ⇒ the module does not exist), so the call itself has to
/// disappear, not just its result. `ssh.rs` then applies the SECOND gate —
/// `ssh-server` — on top.
#[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
fn ssh_host_pubkey_for(cfg: &crate::config::AgentConfig) -> String {
    crate::ssh::host_public_key(cfg)
}

#[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
fn ssh_host_pubkey_for(_cfg: &crate::config::AgentConfig) -> String {
    String::new()
}

/// #3353 — why this run refuses an SSH grant as `SshDisabled`: the person's
/// `ssh_enabled` is off, or this run's start could not make or save the host
/// key. The wire says the same either way, as it did before; the log says
/// which, since only the second heals at the next start.
#[cfg(feature = "ssh-server")]
fn ssh_off_why(cfg: &crate::config::AgentConfig) -> &'static str {
    if cfg.ssh_enabled {
        "SSH is off for this run: its start could not make or save the host key"
    } else {
        "ssh_enabled is off on this device"
    }
}

fn detect_os() -> OsKind {
    match std::env::consts::OS {
        "linux" => OsKind::Linux,
        "macos" => OsKind::Macos,
        "windows" => OsKind::Windows,
        _ => OsKind::Linux,
    }
}

fn stub_displays() -> Vec<DisplayInfo> {
    // Real enumeration via `crate::displays::enumerate` (scrap-backed on
    // Windows / Linux / macOS). Falls back to a single 1920×1080 entry
    // on builds without `scrap-capture` or hosts where enumeration
    // fails. Kept named `stub_displays` for continuity with the
    // pre-0.1.31 call site; can be renamed once the rest of the
    // hello-preamble stubs are audited.
    crate::displays::enumerate()
}

/// What [`access_ends`] reads, after one of `tunnel_core::env::PREFIXES`.
const ACCESS_ENDS_SWITCH: &str = "ACCESS_ENDS";

/// FR-163 P2 — the device's switch for ending a granted session, or a tunnel
/// flow, at the server's word (`ROOMLERD_ACCESS_ENDS`, default on). Read at
/// each announcement ([`Announcer::now`]): off withdraws `ssh-revoke`
/// ([`apply_revoke_word`]) and `tunnel-flow-end` ([`apply_flow_end_word`]), so
/// the server sends this device no `rc:ssh.revoke` and no flow end, and a
/// frame that still arrives ends nothing. Every build reads it; only a build
/// with the `ssh-server` feature says `ssh-revoke`, and every build says
/// `tunnel-flow-end`. It changes only with the daemon's environment or config,
/// so at a restart.
///
/// A process reads it from its own environment, and a worker the Windows
/// service host started as the person also from the service's `Environment`
/// value ([`service_allows_access_ends`]): off in either is off.
pub(crate) fn access_ends() -> bool {
    tunnel_core::env::flag(ACCESS_ENDS_SWITCH, true) && service_allows_access_ends()
}

/// FR-163 P2 — a worker the service host started as the person runs from the
/// person's own environment block, which leaves the service's `Environment`
/// value out (`win_service::supervisor::spawn_in_session`), so it reads the
/// switch there as well (`service_access_ends`), as #3814 reads the
/// companion's. The SystemContext worker runs from the host's own block, and
/// reads its own environment alone.
#[cfg(target_os = "windows")]
fn service_allows_access_ends() -> bool {
    let as_the_person = crate::supervision::current()
        == Some(crate::supervision::Supervision::WindowsScm)
        && crate::win_identity::own_token_is_local_system() != Some(true);
    !as_the_person || service_access_ends()
}

/// Every other process reads its own environment alone.
#[cfg(not(target_os = "windows"))]
fn service_allows_access_ends() -> bool {
    true
}

/// FR-163 P2 — [`access_ends`] in this install's service `Environment` value
/// ([`crate::companion::switch_on_in`]), as the service host was given it.
/// The host's environment is fixed from its start, and a stop of the service
/// ends its worker, so the first read that succeeds stands for this process's
/// life. A read that fails leaves the switch on, and the next announcement
/// reads again.
#[cfg(target_os = "windows")]
fn service_access_ends() -> bool {
    static READ: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if let Some(on) = READ.get() {
        return *on;
    }
    match crate::win_service::environment::read_service_env() {
        Ok(env) => {
            *READ.get_or_init(|| crate::companion::switch_on_in(Some(&env), ACCESS_ENDS_SWITCH))
        }
        Err(_) => crate::companion::switch_on_in(None, ACCESS_ENDS_SWITCH),
    }
}

/// FR-163 P2 — take `ssh-revoke` out of `rpc` while [`access_ends`] is off,
/// by equality: `ssh` is its prefix and stays. Never adds it: a build says it
/// only with the `ssh-server` feature (`encode::caps`).
pub(crate) fn apply_revoke_word(rpc: &mut Vec<String>, on: bool) {
    if !on {
        let word = roomler_ai_remote_control::models::RpcCap::SshRevoke.wire();
        rpc.retain(|w| w != word);
    }
}

/// FR-163 P2 — take `tunnel-flow-end` out of `rpc` while [`access_ends`] is
/// off, by equality, so the server sends this device no `rc:tunnel.tcp.end` /
/// `rc:tunnel.udp.end` and expects no `rc:tunnel.flows`. Never adds it: every
/// build says it (`encode::caps`).
pub(crate) fn apply_flow_end_word(rpc: &mut Vec<String>, on: bool) {
    if !on {
        let word = RpcCap::TunnelFlowEnd.wire();
        rpc.retain(|w| w != word);
    }
}

/// #3992 — every word a connection announces that can change while it is up,
/// read in one place ([`Announcer::now`]). The hello carries the first read,
/// and that is what the connection has announced until a beat reads one that
/// differs and carries it. [`Announcer::caps`] builds the caps of both from it,
/// so a word cannot be right in the hello and wrong on the heartbeat: record,
/// apps and audio were each fixed in the hello alone, one at a time, and a
/// one-row Mac's hello still said the root daemon's `no-gui-session` until its
/// first beat.
///
/// The caps carry these values, never a second read of the same word, so what
/// a connection records as announced is what it sent: a switch flipped after
/// the read is news on the next beat.
#[derive(Debug, Clone, PartialEq)]
struct Announced {
    /// #3280 — the answer's generation, read before anything else: an answer
    /// adopted after this read is news on the next beat.
    caps_generation: u64,
    /// FR-43 P2c — the attached worker's permission pair
    /// ([`DelegateHost::effective_permissions`](crate::delegate::DelegateHost::effective_permissions)).
    /// `None` keeps our own: no worker, or one that has not sent its caps.
    /// `Some([])` says the worker holds neither permission, and the row must
    /// read `[]`, never our `no-gui-session`.
    permissions: Option<(Vec<String>, bool)>,
    /// FR-85 P3b — what this device can record, live: the owner's gate, so an
    /// OFF stops the hub granting RECORD within a beat. FR-85 P1e-mac — on a
    /// supervised Mac, the worker's: a delegated session records there, with
    /// the person's recorder and gates, while the root daemon can record
    /// nothing.
    record: Vec<String>,
    /// FR-97 P2c — the worker's Remote Apps words: a delegated session's
    /// control channel ends on its peer, which serves `rc:apps.*` in the
    /// person's window-server session, while the root daemon is in none and
    /// says `status` alone. `None` keeps our own.
    apps: Option<Vec<String>>,
    /// FR-97 P2a — the worker's audio offer: it captures a delegated session's
    /// sound in the person's session, while the root daemon says `no-session`.
    /// `None` keeps our own.
    audio: Option<crate::encode::caps::AudioWords>,
    /// FR-92 — `keep-busy`: a flipped `keep_busy_enabled` reaches the server
    /// within a beat.
    keep_busy: bool,
    /// FR-97 P4a — `sas`, the real Ctrl+Alt+Del ([`sas_advertised`]): a policy
    /// a GPO refresh changes reaches the server within a beat, instead of a
    /// viewer sending a sequence the host may no longer send.
    sas: bool,
    /// FR-93 P2b — the desktop a controller would see now: a login, a logout or
    /// the greeter reaches the server within a beat.
    desktop: Option<roomler_ai_remote_control::models::DesktopBrief>,
    /// FR-94 — `exec-system`, on exactly the connection of the device this
    /// machine's SYSTEM service is anchored for: an anchor written or removed
    /// while connected is news.
    exec_system: bool,
    /// FR-105 — `ssh-system`, the same way: the service serves SSH for exactly
    /// this device, and the person's `ssh_enabled` has this worker carry its
    /// port.
    ssh_system: bool,
    /// FR-163 P2 — the device's switch for `ssh-revoke`
    /// (`ROOMLERD_ACCESS_ENDS`, [`access_ends`]): off withdraws the word at
    /// the next announcement.
    access_ends: bool,
    /// FR-99 P1b — the `privacy-*` words, in order: an OFF of the owner's
    /// switch stops the hub granting PRIVACY within a beat.
    privacy: Vec<String>,
    /// FR-101 P2b — the session-policy floor: a new `off` reaches the hub's
    /// strip, and its reason, within a beat. FR-43 P3b — on a one-row Mac with
    /// the person's floor folded in, as the `Request` arm enforces it.
    session_policy: Option<roomler_ai_remote_control::models::SessionPolicy>,
    /// FR-138 — `rc-resume`: the switch as this connection read it, the same
    /// for its whole life.
    resume: bool,
    /// FR-158 P3a — `tunnel-resume`: the tunnel switch as this connection
    /// read it, the same for its whole life.
    tunnel_resume: bool,
    /// FR-22 Part 5 — `ws-handover`: the device's own key as this connection
    /// read it, the same for its whole life ([`crate::handover`]).
    handover: bool,
    /// FR-157 P1 — a Mac's screen-worker word
    /// ([`DelegateHost::gui_worker_word`](crate::delegate::DelegateHost::gui_worker_word)):
    /// the channel's attach and end, or a new decision of the supervisor,
    /// reaches the server at once. `None` in the worker and on every other
    /// platform.
    gui_worker: Option<roomler_ai_remote_control::models::GuiWorkerBrief>,
    /// FR-67 P5 — the last install's verdict, from the refresher's cache
    /// ([`crate::health_words`]), never a read of the record on this loop. On
    /// Windows the first hello after an update says `InProgress`, and the
    /// verdict landing is news on the next beat.
    last_install: Option<roomler_ai_remote_control::models::LastInstallWord>,
    /// #3332 — the crash ladder's state, from the same cache: the clean-run
    /// promotion clearing a count is news on the next beat. Host-wide, so
    /// every org's connection says the same.
    crash_health: Option<roomler_ai_remote_control::models::CrashHealth>,
    /// FR-156 P2b — the report's word for the push the updater answers
    /// ([`crate::updater::update_wait_word`]), on the primary enrollment's
    /// connection only: a secondary never acts on a push (Decision 15). A new
    /// state is news on the next beat.
    update_wait: Option<roomler_ai_remote_control::models::UpdateWaitWord>,
}

/// #3992 — what a connection's announcements are built from and that stays the
/// same while it is up.
struct Announcer<'a> {
    /// The device this connection is, for `exec-system` and `ssh-system`.
    agent_id: &'a str,
    /// The person's `ssh_enabled` as this run has it, for `ssh-system`: off
    /// when the start could not mint the host key (#3353,
    /// [`AgentConfig::ssh_on_this_run`]), since this worker then carries no port.
    ssh_enabled: bool,
    /// `overlay_multi_org`, for [`stub_caps`]' `tun`.
    multi_org_tun: bool,
    is_primary: bool,
    /// FR-138 — the switch, read once for this connection.
    survive: bool,
    /// FR-158 P3a — the tunnel switch, read once for this connection.
    tunnel_resume: bool,
    /// FR-22 Part 5 — whether this connection's hello says `ws-handover`
    /// ([`crate::handover::Handover::began`]), read once at its start.
    handover: bool,
    /// FR-157 P1 — the screen-worker word this connection says while it holds
    /// no delegate host ([`crate::macos_supervisor::word_without_host`]):
    /// `unsupervised` on a Mac's daemon, and `None` in the worker itself and
    /// on every other platform, where no connection says one (D1). A
    /// connection that holds the host says the host's word instead.
    gui_worker: Option<roomler_ai_remote_control::models::GuiWorkerBrief>,
}

impl Announcer<'_> {
    /// Every word this connection announces, as it stands now. `delegate` is
    /// the host on a loop that holds it, like delegation itself: the primary,
    /// and on a one-row Mac every org (FR-43 P3b). Any other loop passes
    /// `None` and says our own words: off one row a secondary org's session is
    /// never handed to the worker.
    fn now(&self, delegate: Option<&crate::delegate::DelegateHost>) -> Announced {
        // #3280 — before the answer [`Self::caps`] reads: one adopted in
        // between is news on the next beat.
        let caps_generation = crate::encode::caps::generation();
        // The worker's four words from ONE hold of its caps, so one
        // announcement never pairs the words of two of its frames.
        let (permissions, record, apps, audio) = match delegate.and_then(|d| d.worker_announced()) {
            Some(w) => (
                Some(w.permissions),
                Some(w.record),
                Some(w.apps),
                Some(w.audio),
            ),
            None => (None, None, None, None),
        };
        // FR-67 P5 / #3332 — the host's two health words, one hold of the
        // refresher's cache, so the pair is always one read's.
        let health = crate::health_words::current();
        Announced {
            caps_generation,
            permissions,
            record: record.unwrap_or_else(record_caps),
            apps,
            audio,
            keep_busy: crate::keep_busy::advertised(),
            sas: sas_advertised(),
            desktop: crate::desktop_brief::current(),
            exec_system: crate::exec_service::advertised_for(self.agent_id),
            ssh_system: crate::ssh_service::advertised_for(self.agent_id, self.ssh_enabled),
            access_ends: access_ends(),
            privacy: crate::privacy::current_words()
                .into_iter()
                .map(|w| w.wire().to_string())
                .collect(),
            // `person_floor` is `None` off one row, so there this is
            // `caps_policy()`.
            session_policy: crate::session_policy::caps_policy_of(
                crate::delegate::PersonFloor::session_policy(
                    delegate.and_then(|d| d.person_floor()),
                    crate::session_policy::device_policy(),
                ),
            ),
            resume: self.survive,
            tunnel_resume: self.tunnel_resume,
            handover: self.handover,
            // FR-157 P1 — the host's word on a loop that holds it; the word
            // without one on a loop that does not; none where this process
            // says none.
            gui_worker: self.gui_worker.clone().map(|without_host| {
                delegate.map_or(without_host, crate::delegate::DelegateHost::gui_worker_word)
            }),
            last_install: health.last_install,
            crash_health: health.crash_health,
            update_wait: if self.is_primary {
                crate::updater::update_wait_word()
            } else {
                None
            },
        }
    }

    /// The caps that announce `words`: our own ([`stub_caps`]) with each of
    /// them written in. The server replaces the row's stored caps with what a
    /// beat sends, so everything the hello carried (`multi_org` `tun`,
    /// `record`) is in every announcement. The worker's words replace ours
    /// where it has said them; codecs and encoders stay OURS, because we are
    /// the half that answers `rc:session.request` (the P2b-3 lesson).
    fn caps(&self, words: &Announced) -> AgentCaps {
        let mut caps = stub_caps(self.multi_org_tun, self.is_primary, words);
        crate::session_table::apply_resume_word(&mut caps.rpc, words.resume);
        crate::tunnel::kept::apply_tunnel_resume_word(&mut caps.rpc, words.tunnel_resume);
        crate::handover::apply_word(&mut caps.rpc, words.handover);
        crate::exec_service::apply_word(&mut caps.rpc, words.exec_system);
        crate::ssh_service::apply_word(&mut caps.rpc, words.ssh_system);
        apply_revoke_word(&mut caps.rpc, words.access_ends);
        apply_flow_end_word(&mut caps.rpc, words.access_ends);
        if let Some(apps) = &words.apps {
            caps.apps = apps.clone();
        }
        if let Some(audio) = &words.audio {
            audio.clone().apply(&mut caps);
        }
        if let Some((permissions, has_input)) = &words.permissions {
            caps.permissions = Some(permissions.clone());
            caps.has_input_permission = *has_input;
        }
        caps
    }
}

/// #3992 — what a connection has announced starts from its hello, and from
/// nothing else: [`LastAnnounced`]'s field is private to this module, so only
/// [`Announcer::hello`] makes one and [`Announcer::beat`] takes no other.
mod announced {
    use super::{Announced, Announcer};
    use crate::delegate::DelegateHost;
    use roomler_ai_remote_control::models::AgentCaps;

    /// The words a connection last announced: its hello's, until a beat
    /// carries newer ones.
    pub(super) struct LastAnnounced(Announced);

    impl LastAnnounced {
        #[cfg(test)]
        pub(super) fn words(&self) -> &Announced {
            &self.0
        }
    }

    /// A connection's hello.
    pub(super) struct Hello {
        /// What the hello carries.
        pub(super) caps: AgentCaps,
        /// What it announced, for the beats to compare with.
        pub(super) last: LastAnnounced,
        /// The wake for a word the worker says after the hello
        /// ([`DelegateHost::news`]): `None` on a loop that does not hold the
        /// host, which says our own words.
        pub(super) worker_news: Option<tokio::sync::watch::Receiver<u64>>,
    }

    impl Announcer<'_> {
        /// The hello: subscribed to the worker's news, then its words read, and
        /// the caps that carry them.
        pub(super) fn hello(&self, delegate: Option<&DelegateHost>) -> Hello {
            self.hello_with(delegate, || {})
        }

        /// [`Self::hello`], with `meanwhile` run after the subscription and
        /// before the read: where a word the worker says must not fall through.
        /// A test says one there.
        pub(super) fn hello_with(
            &self,
            delegate: Option<&DelegateHost>,
            meanwhile: impl FnOnce(),
        ) -> Hello {
            // Subscribed BEFORE the words are read, as `caps_news` is: a word
            // stored before this is in the read, and one stored after it wakes
            // the loop. Taken after the read, a word stored in between would
            // reach the row only at the next beat, up to 30 s on.
            let worker_news = delegate.map(DelegateHost::news);
            meanwhile();
            let words = self.now(delegate);
            let caps = self.caps(&words);
            Hello {
                caps,
                last: LastAnnounced(words),
                worker_news,
            }
        }

        /// A beat's caps: `None` while the words read now are `last`, the ones
        /// last announced, and otherwise the caps that carry the new words,
        /// which become `last`. Only a changed beat builds caps.
        pub(super) fn beat(
            &self,
            last: &mut LastAnnounced,
            delegate: Option<&DelegateHost>,
        ) -> Option<AgentCaps> {
            let now = self.now(delegate);
            if now == last.0 {
                return None;
            }
            let caps = self.caps(&now);
            last.0 = now;
            Some(caps)
        }
    }
}

/// Our own caps, with the live words of `words` written in where the probe's
/// answer has none: [`Announcer::caps`] is its one caller.
fn stub_caps(multi_org_tun: bool, is_primary: bool, words: &Announced) -> AgentCaps {
    // Real probe via encode::caps; replaces the empty-vec stub. The
    // resulting AgentCaps populates the rc:agent.hello payload, which
    // the server persists into the agents collection and surfaces in
    // the admin UI (2A.2).
    // #3439 — never `detect()` here: before the first answer it would block this
    // loop on the probe. The interim answer goes out instead, and the heartbeat
    // replaces it the moment the probe answers.
    let mut caps = crate::encode::caps::answer_now();
    // FR-67 P7 — whether this enrollment acts on a pushed `rc:agent.update`
    // (`self`), ignores it (`primary_org`, a secondary enrollment) or drops it
    // (`off`, auto-update off), so the server refuses the push, and says why,
    // rather than counting a frame the `UpdateNow` arm will not act on as an
    // update delivered. Stamped HERE, at every announcement: a heartbeat's
    // re-announce REPLACES the stored caps, so a hello-only word would be gone
    // at the first login.
    caps.update_mode = Some(crate::updater::update_mode(is_primary).to_string());
    // FR-156 P2b — `update-wait`, stamped beside `update_mode` and never in the
    // memoized probe answer: it depends on auto-update, the enrollment, the
    // switch and who installs, none of which the probe's answer knows (W16).
    crate::updater::apply_update_wait_verb(
        &mut caps.rpc,
        crate::updater::advertises_update_wait(is_primary),
    );
    // FR-67 P5 / #3332 — the last install's verdict and the crash ladder's
    // state, stamped here for the same reason: a beat's caps replace the row's,
    // so a word written only into the hello would be gone at the first beat
    // that carries caps. Both come from the refresher's cache through
    // `Announcer::now`, never from disk on this loop.
    caps.last_install = words.last_install.clone();
    caps.crash_health = words.crash_health.clone();
    // FR-156 P2b — the report's word for the operator's push (Decision 15),
    // read for the primary enrollment only (`Announcer::now`), so a beat that
    // carries caps keeps it (W17).
    caps.update_wait = words.update_wait.clone();
    // `detect()` is memoized and config-blind, so the one capability that
    // depends on the host's config gets appended here: `tun` says "this
    // daemon's TUN is already muxed — a second org can join the mesh
    // live". The flag is read from the config the PROCESS started with
    // (the reconnect loop lives inside `run`, which owns `cfg`), which is
    // precisely the honest answer: flipping `overlay_multi_org` at runtime
    // does not mux a TUN the primary loop already opened un-muxed, so the
    // server keeps being told "no" until a real daemon restart. That's
    // what lets `join-org` answer `restart_required` instead of promising
    // a mesh that would fail its bring-up (field 2026-08-07, WINHOST-A).
    if multi_org_tun {
        caps.multi_org.push("tun".into());
    }
    caps.record = words.record.clone();
    // FR-92 — `keep-busy` follows the owner's LIVE `keep_busy_enabled`, so,
    // like the record words, it is appended at every announcement and never
    // inside the memoized, config-blind `detect()`.
    if words.keep_busy {
        caps.input.push("keep-busy".into());
    }
    // FR-109 — `mouse-rel` where this build's injector carries relative
    // motion and `ROOMLERD_INPUT_MOUSE_REL` has not switched it off. A viewer
    // sends `mouse_rel` only to an agent that says so: an older one cannot
    // parse it.
    if crate::input::advertises_mouse_rel() {
        caps.input.push("mouse-rel".into());
    }
    // FR-97 P4a — the real Ctrl+Alt+Del where this process may send it: it
    // runs as SYSTEM (the SystemContext worker) and the policy lets services.
    // Live like the words above, and the heartbeat compares it
    // (`sas_advertised`), so a GPO refresh that changes the policy is news
    // within a beat. Elsewhere the button keeps typing keys, and the reason
    // says which half is missing. The word is the snapshot's; its reason, which
    // no beat compares, is read here, and a policy that let services in
    // between keeps the answer's own.
    #[cfg(target_os = "windows")]
    {
        if words.sas {
            caps.input.push("sas".into());
            caps.unavailable.remove("sas");
        } else if let Err(refusal) = crate::input::sas::availability()
            && let Some(entry) = caps.unavailable.get_mut("sas")
        {
            entry.reason = refusal.reason().into();
            // #3387 — `no-machine-enrollment` on a service that waits for
            // a machine enrollment: what a server read finds it by.
            if let Some(code) = refusal.code() {
                entry.code = code.into();
            }
        }
    }
    // FR-93 P2b — the desktop a controller would see now, read from the
    // refresher's cache (never logind on this path). Live, like the words
    // above: the heartbeat re-announces when it changes.
    caps.desktop = words.desktop.clone();
    // FR-157 P1 — a Mac's screen-worker word, live the same way. A claim, read
    // by no decision: off the wire where this process says none.
    caps.gui_worker = words.gui_worker.clone();
    // FR-99 P1b — `privacy-available` where a curtain is possible here, and
    // `privacy-mode` only while the owner allows it too. Live like the record
    // words: the owner's switch moves the second, and the overlay coming up
    // after `detect()` ran moves both. The heartbeat re-announces a change.
    caps.rpc.extend(words.privacy.iter().cloned());
    // FR-101 P2b — this build enforces the session policy (it masks every
    // grant by the org's policy and its owner's floor, and its prompt names
    // what it asks about), so the hub may keep an `ask` feature for it. And
    // the floor itself, when it restricts anything, so the hub can say why it
    // strips what this device will refuse. Live: the heartbeat re-announces it.
    caps.rpc.push(RpcCap::SessionPolicy.wire().to_string());
    caps.session_policy = words.session_policy;
    // FR-101 P4b-2 — and it keeps an idle limit (`session_idle`), so the hub
    // may tell the viewer the limit this session runs under.
    caps.rpc.push(RpcCap::IdleTimeout.wire().to_string());
    // FR-99 P3b — and it takes the device policy's lock ask into the lock at
    // a session's end, where the lock can also be lifted remotely afterwards
    // (the Windows service, the Linux root daemon; never a per-user install).
    if crate::lock_on_end::can_honour_ask() {
        caps.rpc.push(RpcCap::LockOnEnd.wire().to_string());
    }
    caps
}

/// FR-97 P4a — whether this process may send the real Ctrl+Alt+Del now, the
/// `sas` word `stub_caps` puts in the hello. The heartbeat compares it, so a
/// changed policy is news within a beat.
fn sas_advertised() -> bool {
    #[cfg(target_os = "windows")]
    {
        crate::input::sas::availability().is_ok()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// FR-85 P3b — `AgentCaps.record` as it stands NOW: the owner's live gate
/// and whether a recorder can run here. Config-dependent and live, so it is
/// filled at every announcement (the hello, a heartbeat that re-announces),
/// never inside the memoized `detect()`.
fn record_caps() -> Vec<String> {
    #[cfg(feature = "recording")]
    {
        crate::recording::remote::advertised()
    }
    #[cfg(not(feature = "recording"))]
    {
        Vec::new()
    }
}

/// The control socket's dial to `ws_url` (`wss://host/ws`) with `token`.
///
/// S6 — `tid` is the tenant-affinity key the server-front LB hashes on,
/// co-locating this agent's WS with its tenant's controllers on one pod (the
/// rc-hub is pod-local). The server validates it against the JWT's tenant
/// claim; pre-S6 servers just ignore the param. #3656 — the token is not in
/// the URL: [`crate::ws_connect::dial`] presents it in a header.
pub(crate) fn control_dial(ws_url: &str, tenant_id: &str, token: &str) -> crate::ws_connect::Dial {
    crate::ws_connect::Dial {
        url: format!("{ws_url}?role=agent&tid={}", urlencode(tenant_id)),
        credential: crate::ws_connect::Credential::token(token),
    }
}

pub(crate) fn urlencode(s: &str) -> String {
    s.replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D")
}

/// Multi-org — the org line of a consent prompt, by ONE rule for every kind
/// of request (#2815: exec had its own copy, and named the primary org
/// `primary`).
///
/// Shown only on a daemon that serves more than one enrollment: the line is
/// there to tell orgs apart, and a single-org device has nothing to tell
/// apart. Then the server's display name for the asking org when it sent
/// one. Otherwise a SECONDARY loop's own label, which at least tells
/// secondaries apart. Never the PRIMARY's label: it is literally `primary`,
/// a word nobody at the device recognises.
pub(crate) fn prompt_org(
    multi_org: bool,
    tenant_name: Option<&str>,
    is_primary: bool,
    label: &str,
) -> Option<String> {
    if !multi_org {
        return None;
    }
    match tenant_name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => Some(name.to_string()),
        None => (!is_primary).then(|| label.to_string()),
    }
}

/// FR-138 — run `fut` while serving the sessions the last connection kept:
/// their deadlines, a kept peer's own end, and an end at the device. What the
/// org loop does wherever it waits with no connection up (the dial, the
/// backoff). With nothing kept it is `fut` alone, as before.
async fn serving_kept<F: std::future::Future>(
    fut: F,
    table: &mut SessionTable,
    // FR-138 P2b (B4) — and a GUI worker's delegated side: on a two-row Mac a
    // roll drops the worker's own socket too, and the daemon's orders and the
    // deadlines are served while it redials.
    side: &mut Option<DelegatedSide>,
    kill_rx: &mut mpsc::Receiver<crate::rc_sessions::KillOrder>,
    idle_rx: &mut mpsc::Receiver<bson::oid::ObjectId>,
    indicator: &ViewerIndicator,
) -> F::Output {
    tokio::pin!(fut);
    loop {
        let kept = table.has_kept() || side_holds_any(side);
        tokio::select! {
            out = &mut fut => return out,
            event = table.next_event() => table.serve(event).await,
            event = next_side(side) => serve_side(side, event).await,
            Some((sid, end)) = device_end(kill_rx, idle_rx), if kept => {
                end_in_gap(table, side, sid, end, indicator).await;
            }
        }
    }
}

/// FR-138 P2b (B1) — a GUI worker's delegated sessions that the daemon said it
/// will claim through the loss of its control socket (`SessionParams.keepable`):
/// a second table beside the worker's own, driven by the daemon's orders
/// ([`crate::delegate::WorkerOrder`]) instead of by the worker's own
/// connection, and living across that connection's reconnects. What its
/// sessions say goes up the delegation channel. Every return of [`run`]
/// closes it.
pub(crate) struct DelegatedSide {
    table: SessionTable,
    /// `None` where no attach loop feeds the lane, or once it closed.
    orders: Option<mpsc::Receiver<crate::delegate::WorkerOrder>>,
    /// The delegation channel's sender.
    channel: mpsc::Sender<ClientMsg>,
    /// B2 — sessions whose params said `keepable`, until their offer puts them
    /// on the table or their end comes. Bounded, oldest out.
    keepable: std::collections::VecDeque<bson::oid::ObjectId>,
}

/// More than the device's capacity can ever ask for at once.
const SIDE_KEEPABLE_CAP: usize = 64;

impl DelegatedSide {
    fn new(
        table: SessionTable,
        orders: Option<mpsc::Receiver<crate::delegate::WorkerOrder>>,
        channel: mpsc::Sender<ClientMsg>,
    ) -> Self {
        Self {
            table,
            orders,
            channel,
            keepable: std::collections::VecDeque::new(),
        }
    }

    /// B2 — a session's params arrived: one the daemon will claim is noted,
    /// and its messages go to this table.
    fn note_params(&mut self, session_id: bson::oid::ObjectId, keepable: bool) {
        self.keepable.retain(|s| *s != session_id);
        if keepable {
            self.keepable.push_back(session_id);
            while self.keepable.len() > SIDE_KEEPABLE_CAP {
                self.keepable.pop_front();
            }
        }
    }

    /// B2 — whether `msg` is about a session this side serves: noted from its
    /// params, or held.
    fn serves(&self, msg: &ServerMsg) -> bool {
        crate::delegate::server_session_id(msg)
            .is_some_and(|s| self.keepable.contains(&s) || self.table.holds(&s))
    }

    /// B2 — a message about `session_id` was served here: once the table holds
    /// it, or it ended, it needs no note.
    fn served(&mut self, session_id: bson::oid::ObjectId, ended: bool) {
        if ended || self.table.holds(&session_id) {
            self.keepable.retain(|s| *s != session_id);
        }
    }

    /// One of the daemon's orders, served by the delegated table.
    async fn obey(&mut self, order: crate::delegate::WorkerOrder) {
        self.table
            .obey(order, &self.channel, host_disconnect_grace())
            .await;
    }
}

/// FR-138 P2b — what the delegated side must act on next.
enum SideEvent {
    /// An order; `None` once the lane closed.
    Order(Option<crate::delegate::WorkerOrder>),
    Table(crate::session_table::TableEvent),
}

/// FR-138 P2b (B4) — the delegated side's next order or table event. Never,
/// for every process that is not a GUI worker. Cancel-safe.
async fn next_side(side: &mut Option<DelegatedSide>) -> SideEvent {
    let Some(side) = side.as_mut() else {
        return std::future::pending().await;
    };
    let orders = side.orders.as_mut();
    tokio::select! {
        order = next_order(orders) => SideEvent::Order(order),
        event = side.table.next_event() => SideEvent::Table(event),
    }
}

async fn next_order(
    rx: Option<&mut mpsc::Receiver<crate::delegate::WorkerOrder>>,
) -> Option<crate::delegate::WorkerOrder> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// FR-138 P2b — act on what [`next_side`] returned.
async fn serve_side(side: &mut Option<DelegatedSide>, event: SideEvent) {
    let Some(s) = side.as_mut() else {
        return;
    };
    match event {
        SideEvent::Table(event) => s.table.serve(event).await,
        // A closed lane is never polled again: it would ready at once.
        SideEvent::Order(None) => s.orders = None,
        SideEvent::Order(Some(order)) => s.obey(order).await,
    }
}

/// FR-138 P2b (B4) — `fut`, while the delegated side is served: what `run`
/// does wherever it waits.
async fn serving_delegated<F: std::future::Future>(
    fut: F,
    side: &mut Option<DelegatedSide>,
) -> F::Output {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            out = &mut fut => return out,
            event = next_side(side) => serve_side(side, event).await,
        }
    }
}

/// FR-138 P2b (B8) — the delegated sessions close: an exit about the machine
/// itself (a stop, a sleep, a resume from suspend), or the loop's end. The
/// worker's own row's goodbye, key rotation or refused token are about its
/// own enrollment, and leave them to the daemon.
async fn close_side(side: &mut Option<DelegatedSide>, why: &'static str) {
    if let Some(s) = side.as_mut() {
        s.table.close_all(why).await;
    }
}

/// FR-138 P2b — the delegated side holds a session, attached or kept: an end
/// at the device is served for it while this loop has no connection.
fn side_holds_any(side: &Option<DelegatedSide>) -> bool {
    side.as_ref().is_some_and(|s| s.table.len() > 0)
}

/// #4010 — the line every end the device makes logs, once, whatever road ends
/// the session: the WS loop's device-end arm, a session of a GUI worker's
/// delegated table ([`end_delegated_by_device`]), and an end while no
/// connection is up ([`end_in_gap`]). Each logs it before it ends anything, the
/// arm's order (FR-27 P10). The person's end names what asked
/// ([`crate::rc_sessions::log_host_ended`], #4001), and the idle limit's says
/// so. A pump with no encoder logs nothing here: the lines that end it say
/// `no_video`.
fn log_device_end(session_id: bson::oid::ObjectId, end: DeviceEnd) {
    match end {
        DeviceEnd::HostDisconnect(via) => crate::rc_sessions::log_host_ended(session_id, via),
        DeviceEnd::Idle => {
            info!(session_id = %session_id, "idle limit reached — ending the session")
        }
        DeviceEnd::NoVideo => {}
    }
}

/// FR-138 P2b (B7) — the device ends a session of a GUI worker's delegated
/// table: logged ([`log_device_end`]), then ended through that table, up the
/// channel, which never waits (F3). A pump with no encoder ends it as
/// `no_video` (L10). With `last_sample` the audit's last sample goes up first,
/// as the WS loop's device-end arm sends it; [`end_in_gap`] sends none. Those
/// two roads end such a session here.
async fn end_delegated_by_device<P: TablePeer>(
    table: &mut SessionTable<P>,
    sid: bson::oid::ObjectId,
    end: DeviceEnd,
    last_sample: bool,
) {
    let end = if table.no_video(&sid) {
        DeviceEnd::NoVideo
    } else {
        end
    };
    log_device_end(sid, end);
    if last_sample
        && let Some(peer) = table.get(&sid)
        && let Some(stats) = peer.final_stats(sid).await
    {
        table.queue_end(stats);
    }
    table.end_by_device(
        sid,
        end.terminate(sid),
        end.label(),
        host_disconnect_grace(),
    );
}

/// FR-138 — the person at the device ended a session while no connection is
/// up. A kept one stops serving at once, says `rc:ended` on its control
/// channel, closes after the grace, and its `rc:terminate` waits for the next
/// connection. One the table does not hold is said on the next connection, as
/// it would have been read off this channel there. FR-138 P2b (B7) — one of a
/// GUI worker's delegated table ends through that table, up the channel.
/// #4010 — each is logged as the WS loop's arm logs it ([`log_device_end`]).
/// With no connection up the table attaches nothing, so what it holds is kept.
async fn end_in_gap<P: TablePeer>(
    table: &mut SessionTable<P>,
    side: &mut Option<DelegatedSide>,
    sid: bson::oid::ObjectId,
    end: DeviceEnd,
    indicator: &ViewerIndicator,
) {
    if let Some(s) = side.as_mut()
        && s.table.holds(&sid)
    {
        end_delegated_by_device(&mut s.table, sid, end, false).await;
        return;
    }
    // #3245 — a kept session's pump with no encoder asks through the kill
    // channel too, and its end is `no_video`, not the person's (P2a-2, L10).
    let end = if table.no_video(&sid) {
        DeviceEnd::NoVideo
    } else {
        end
    };
    // As in the WS loop's arm: an idle hand-back for a session no longer held
    // has nothing to end, and logs no end.
    if end == DeviceEnd::Idle && !table.holds(&sid) {
        debug!(session_id = %sid, "idle limit reached for a session no longer held — nothing to end");
        return;
    }
    log_device_end(sid, end);
    let kept = table.end_kept_by_device(
        sid,
        end.terminate(sid),
        end.label(),
        host_disconnect_grace(),
    );
    // An idle end is a kept session's, or nothing's: the next connection has
    // no idle limit to say.
    if kept || end == DeviceEnd::Idle {
        return;
    }
    info!(
        session_id = %sid,
        reason = end.label(),
        "device end for a session this loop does not hold; the next connection says it"
    );
    #[cfg(feature = "recording")]
    crate::recording::remote::host_ended(sid);
    table.queue_end(end.terminate(sid));
    indicator.hide_session(sid.to_hex());
}

/// #3857, #3888 — what the WS loop hands an RC prompt's consent task: what
/// shows the question, and what is still on its way. The rest goes up
/// ([`rc_surfaces_up`]) beside the prompt's window, which since #4000 does not
/// wait for it.
pub(crate) struct RcSurfaces {
    /// Whether a panel is up (`native`): the daemon's own, or, FR-149 P1, on
    /// a one-row Mac's root daemon the screen worker's, and which, or why
    /// none ([`crate::indicator::session_panel::Prompted`]).
    pub(crate) shown: crate::indicator::session_panel::Prompted,
    /// The `.pending` marker landed: the companion has a question to read.
    pub(crate) marker: bool,
    /// Where no panel is up: the companion's start, which the loop started
    /// ([`crate::companion::start_for_prompt`]), and the question, for FR-93
    /// P6f's notification where the companion cannot show it.
    pub(crate) behind: Option<(crate::companion::Starting, crate::indicator::PromptView)>,
    /// Writes the marker's `Notification` once one is up.
    pub(crate) mark_up: Option<Box<dyn FnOnce() + Send>>,
}

/// #3888 — what the loop started for an RC prompt ([`RcSurfaces`]), going
/// up: the companion's verdict, then FR-93 P6f's notification where the
/// companion cannot show the question ([`notification_for_rc`],
/// [`notification_shown`]). Whether a person can be asked: [`consent_reply`]'s
/// `have_surface`, so a start that failed or ran out of its budget is still
/// `no_prompt_surface`, never a timeout. Logs the prompt's surfaces. Since
/// #4000 it runs on a task of its own beside the prompt's window, and the
/// consent task reads its verdict when the question ends (`rc_shown_by_now`).
///
/// `still_asked` is whether the question is still on the consent broker's
/// books. A `Terminate` the loop read while the start ran withdrew it, and
/// found no notification to take down: none is started for it, nor for a
/// question whose control socket closed meanwhile (#2416), and one started as
/// it was withdrawn is taken down here. A question that ended before the
/// verdict says so in its line (#4016).
pub(crate) async fn rc_surfaces_up(
    surfaces: RcSurfaces,
    indicator: &ViewerIndicator,
    still_asked: impl Fn() -> bool,
    session_hex: &str,
    outbound: &mpsc::Sender<ClientMsg>,
) -> bool {
    let RcSurfaces {
        shown,
        marker,
        behind,
        mark_up,
    } = surfaces;
    let native = shown.native;
    let mut companion = None;
    let mut notified = false;
    if let Some((starting, view)) = behind {
        let up = starting.up().await;
        companion = Some(up);
        // FR-93 P6f — the last on-screen surface: a desktop notification with
        // Approve and Deny, where the companion cannot show the question (none
        // installed: a system daemon on Fedora, openSUSE, Arch, aarch64; or no
        // marker for it to read).
        let notifying = if still_asked() && !outbound.is_closed() {
            notification_for_rc(indicator, up, marker, view).await
        } else {
            None
        };
        if notifying.is_some() && !still_asked() {
            indicator.hide_prompt(session_hex);
        }
        notified = notification_shown(notifying, indicator, session_hex, outbound).await;
        if notified && let Some(mark_up) = mark_up {
            mark_up();
        }
    }
    // A marker the companion is up to read, or a notification that came up.
    // Without a panel, a marker that did not land leaves the companion
    // nothing to show.
    let have_surface = native || (marker && companion == Some(true)) || notified;
    // #4016 — a question that ended while its surfaces went up (answered,
    // withdrawn, out of time, or its socket closed) is said to have ended:
    // what they came to never reads as the give-up of a live question.
    // FR-149 P1 — `panel`, `session_panel` and `why` are absent off a one-row
    // Mac's root daemon, so every other line reads as before.
    let (panel, session_panel, why) = (shown.panel(), shown.session_panel(), shown.why());
    if still_asked() && !outbound.is_closed() {
        info!(
            session = %session_hex, native, panel, session_panel, why, ?companion, notified,
            have_surface,
            "consent prompt surface"
        );
    } else {
        info!(
            session = %session_hex, native, panel, session_panel, why, ?companion, notified,
            have_surface,
            "consent prompt surface, after its question had ended (#4016)"
        );
    }
    have_surface
}

/// #3857 — FR-93 P6f's notification for an RC prompt: only where the
/// companion cannot show the question (none up, or no marker for it to read),
/// in FR-27's order. STARTED, and never waited for here: its show asks logind,
/// the account database and the person's session bus, any of which can hang
/// (logind's D-Bus timeout is 25 s). #3888 — asked for by the consent task
/// once the companion's verdict is in ([`rc_surfaces_up`]), which then waits
/// for it ([`notification_shown`]); the WS loop is never held by it.
pub(crate) async fn notification_for_rc(
    indicator: &ViewerIndicator,
    companion_up: bool,
    marker: bool,
    view: crate::indicator::PromptView,
) -> Option<crate::indicator::NotificationPrompt> {
    (!(companion_up && marker)).then(|| indicator.start_notification_prompt(view))
}

/// #3857 — the consent task's wait for the notification the loop started
/// ([`notification_for_rc`]): whether it came up. When the prompt's control
/// socket closes first (the viewer gone, #2416), `false` at once, and the show
/// is taken down here (`hide_prompt`): a show still on its way starts no
/// helper, or ends the one it started, and its late verdict reaches no one. A
/// `Terminate` takes it down from the loop the same way.
pub(crate) async fn notification_shown(
    notifying: Option<crate::indicator::NotificationPrompt>,
    indicator: &ViewerIndicator,
    session_hex: &str,
    outbound: &mpsc::Sender<ClientMsg>,
) -> bool {
    let Some(notifying) = notifying else {
        return false;
    };
    tokio::select! {
        biased;
        () = outbound.closed() => {
            indicator.hide_prompt(session_hex);
            info!(
                session = %session_hex,
                "the notification prompt's control socket closed while it was being put up — taken down (#3857)"
            );
            false
        }
        shown = notifying.shown() => shown,
    }
}

/// #4000 — an RC prompt's surfaces as its consent task reads them: whether
/// one showed the question ([`rc_surfaces_up`]), or `true` where none is asked
/// (an auto-grant, whose answer is ready at once). It owns what it reads, so it
/// can run on a task of its own.
async fn rc_surfaces_verdict(
    surfaces: Option<RcSurfaces>,
    indicator: ViewerIndicator,
    broker: crate::consent::ConsentBroker,
    session_hex: String,
    outbound: mpsc::Sender<ClientMsg>,
) -> bool {
    let Some(surfaces) = surfaces else {
        return true;
    };
    rc_surfaces_up(
        surfaces,
        &indicator,
        || broker.is_asking(&session_hex),
        &session_hex,
        &outbound,
    )
    .await
}

/// An RC prompt's consent task, which the WS loop spawns: the person's
/// decision, whether a surface showed the question (`surfaces_up`,
/// [`rc_surfaces_verdict`]), and the `rc:consent` that says so.
///
/// #4000 — the prompt's window runs from the request, and the surfaces go up
/// beside it on a task of their own: the companion's start the loop started,
/// then #3857's notification where the companion cannot show the question.
/// Until #4000 this task waited for them before its first look at the prompt
/// started the window (#3888), up to 11 s on a Linux root daemon. Every
/// surface already counted down from the request (`PromptView::expires_at`,
/// the marker's `expires_at_ms`), so those seconds were shown to nobody, and
/// the verdict left after the hub's own timer (`CONSENT_VERDICT_GRACE` past
/// the window it announced), which then answered a bare timeout. An answer
/// given while the surfaces go up now decides at once, and the WS loop still
/// waits for none of it. `surfaces_asked`: whether any surface was asked
/// (#4016), which an auto-grant's question is not.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn rc_consent_task(
    prompt: impl std::future::Future<Output = crate::consent::Decision>,
    surfaces_up: impl std::future::Future<Output = bool> + Send + 'static,
    surfaces_asked: bool,
    ind: ViewerIndicator,
    outbound: mpsc::Sender<ClientMsg>,
    session_id: bson::oid::ObjectId,
    session_hex: String,
    external_cfg: Option<crate::remote_config::RemoteConfigServices>,
    effective_mode: crate::consent::Mode,
) {
    let (shown_tx, shown) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = shown_tx.send(surfaces_up.await);
    });
    let decision = await_prompt_or_socket_end(prompt, &outbound, &session_hex).await;
    // What the surfaces came to when the question ended: read before anything
    // here takes them down, and never waited for.
    let have_surface = rc_shown_by_now(shown, &session_hex, decision, surfaces_asked);
    // FR-27 — take the native panel down however the question was answered:
    // the click here, the CLI, the companion, the window simply expiring, or
    // the session ending first. This is the ONE place every one of those
    // paths converges, so it is the only place that cannot miss one — a panel
    // still on screen for a resolved session is its own bug, and a stale
    // Approve button is a dangerous one.
    ind.hide_prompt(&session_hex);
    let Some(mut reply) = consent_reply(decision, have_surface) else {
        // #1632 — the session was terminated while the question stood. The
        // server forgot it when it sent the Terminate; there is nobody to
        // answer to. (An external binding ended with that Terminate, ahead of
        // the delegation gate.)
        tracing::info!(
            session = %session_hex,
            ?decision,
            ?effective_mode,
            "consent prompt withdrawn — the session ended before an answer; no rc:consent sent"
        );
        return;
    };
    // FR-52 P4 — an external grant is recorded BEFORE it leaves: the offer it
    // unlocks must never overtake it to `check_offer`. A binding that ended
    // while the question stood cannot be granted any more; anything but a
    // grant ends the binding here.
    if let Some(cfg) = &external_cfg {
        if reply.granted {
            reply.granted = crate::extauth::grant_consent(cfg, session_id);
        } else {
            crate::extauth::end_session(cfg, session_id);
        }
    }
    tracing::info!(
        session = %session_hex,
        ?decision,
        ?effective_mode,
        granted = reply.granted,
        reason = reply.reason.map(|r| r.wire()),
        "consent decision → sending rc:consent"
    );
    if let Err(e) = outbound
        .send(ClientMsg::Consent {
            session_id,
            granted: reply.granted,
            reason: reply.reason.map(|r| r.wire().to_string()),
        })
        .await
    {
        tracing::warn!(session = %session_hex, %e, "outbound consent send failed (channel closed)");
    }
}

/// #3982 — the surfaces of an exec question that no native panel showed, in
/// SSH's order: the desktop companion, started if it is not running
/// ([`crate::companion::ensure_running_verdict`]), which shows the question
/// when it is up and the marker landed; else FR-93 P6f's desktop
/// notification. Whether either showed it, and #4140 if neither did, why,
/// which the command's answer reads at the window's end ([`shown_by_now`],
/// [`exec_refusal`]). Run on a task of its own: the command waits on the
/// broker alone, never on this. Logs the question's surfaces, as an SSH or a
/// remote-control question's are, with FR-149's `session_panel` and `why`
/// from `prompted` on a one-row Mac's root daemon (absent everywhere else).
pub(crate) async fn exec_surfaces_up(
    marker: bool,
    indicator: &ViewerIndicator,
    view: crate::indicator::PromptView,
    prompted: crate::indicator::session_panel::Prompted,
) -> Shown {
    let request_id = view.session_hex.clone();
    let tray = crate::companion::ensure_running_verdict().await;
    let companion = tray.up();
    // A companion that is up with the marker to read IS a surface. One with
    // no marker has nothing to show, so the notification is asked for then
    // too, as for SSH.
    let notified = !(companion && marker) && indicator.show_notification_prompt(view).await;
    let have_surface = (companion && marker) || notified;
    info!(
        %request_id, native = false, session_panel = prompted.session_panel(), why = prompted.why(),
        panel_busy = prompted.panel_busy(), companion, marker, notified, have_surface,
        "consent prompt surface (exec)"
    );
    if have_surface {
        Shown::Yes
    } else {
        // #4164 — a panel busy with another question wins over the app's cause.
        Shown::No(prompted.why_not_shown(tray.why_not_shown(marker)))
    }
}

/// #4140 — what an exec question's surfaces came to ([`exec_surfaces_up`]),
/// as its answer reads it at the window's end ([`shown_by_now`],
/// [`exec_refusal`]): a surface showed it, or none did, and why. Until #4140
/// it was a `bool`, and the answer could not tell a Mac's closed road to the
/// app from an app that is not running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shown {
    /// A surface showed it.
    Yes,
    /// None showed it, for this cause.
    No(crate::consent::NoSurface),
}

/// #3982 — whether a surface showed an exec question, read when its window
/// ends and never waited for: [`exec_surfaces_up`]'s verdict, which comes
/// within seconds of a 30 s window's start. [`Shown::Yes`] while it is not
/// known yet, or when nothing will send one (an auto-granted command asks
/// nobody; a task that ended without one): only a known "nothing showed it"
/// changes the command's words.
pub(crate) fn shown_by_now(mut verdict: tokio::sync::oneshot::Receiver<Shown>) -> Shown {
    verdict.try_recv().unwrap_or(Shown::Yes)
}

/// #4000 — [`shown_by_now`] for an RC question, read when it ends: what its
/// surfaces came to, never waited for. Not known yet (still going up, or a
/// task that ended with no verdict) counts as shown, so the question reads as
/// the person's `timeout` and not `no_prompt_surface`. That takes surfaces
/// slower than the window, which a 30 s or 300 s window and a chain of 11 s at
/// most never are, and is logged so the field can see it. #4016 — only where a
/// surface was `asked`: an auto-grant asks none, and its answer is ready before
/// the task that sends the verdict has run.
fn rc_shown_by_now(
    mut verdict: tokio::sync::oneshot::Receiver<bool>,
    session_hex: &str,
    decision: crate::consent::Decision,
    asked: bool,
) -> bool {
    match verdict.try_recv() {
        Ok(shown) => shown,
        Err(_) => {
            if asked {
                info!(
                    session = %session_hex,
                    ?decision,
                    "consent prompt surface not known when the question ended: the surfaces were still going up, counted as shown (#4000)"
                );
            }
            true
        }
    }
}

/// #3982 — what an exec command's caller reads when the person at the
/// device did not approve it. A window that ran out with no surface to show
/// the question says so, in SSH's words naming the execution policy
/// ([`crate::consent::nobody_could_be_asked`]): the caller then answers it
/// with `roomlerd consent` there, or changes the device's policy, instead of
/// reading it as a person who said nothing. #4140 — and with the cause the
/// device found. Every other refusal reads as before.
pub(crate) fn exec_refusal(decision: crate::consent::Decision, shown: Shown) -> String {
    match (decision, shown) {
        (crate::consent::Decision::Timeout, Shown::No(why)) => {
            crate::consent::nobody_could_be_asked("execution", why)
        }
        _ => format!("the operator at this device did not approve the command ({decision:?})"),
    }
}

/// #4774 — how a connection that the server's `rc:goodbye` ended leaves, once
/// the goodbye arm (`handle_server_msg`) has ended its peers: the socket ends
/// with a close frame, as at a shutdown or a sleep, and the loop gets the error
/// that says what comes next. `AgentDeleted` and `PolicyRejected` end the loop
/// for good: the primary org's `run` writes the sentinel and exits 7, and a
/// secondary org's loop ends alone. A connection that a newer one replaced
/// (`ReplacedByNewerConnection`) backs off and dials again.
///
/// The close goes through [`close_control_socket`] (#4780), which reads to
/// the server's answer, so a link that takes no write holds it for
/// [`WS_SEND_TIMEOUT`] at most. A close that fails or runs out changes nothing
/// else: the error is the same. Before #4774 the loop left without one, and
/// the pod read its end as a failed read (`cause=error kind=eof`).
///
/// At the end of the file's code, so no anchor above moves.
async fn end_on_goodbye(ws: &mut Ws, reason: AgentCloseReason, message: String) -> ConnectError {
    close_control_socket(ws).await;
    match reason {
        AgentCloseReason::AgentDeleted | AgentCloseReason::PolicyRejected => {
            ConnectError::FatalGoodbye { reason, message }
        }
        AgentCloseReason::ReplacedByNewerConnection => ConnectError::ReplacedByNewer { message },
    }
}

/// #4780 — how a connection that the server's key-rotation order ended
/// leaves, once the rotation's arm (`handle_server_msg`) has saved the new key
/// and ended its peers: the socket ends as at every end the daemon chooses
/// ([`close_control_socket`]), and the loop gets the error that carries the
/// new key, on which `run` adopts it and joins under it at once. A close that
/// fails or runs out changes nothing else: the error is the same. Without a
/// close, the socket is dropped with the connection, and the pod reads its end
/// as a failed read (`cause=error kind=eof`).
async fn end_on_key_rotation(ws: &mut Ws, secret_base64: String, key_epoch: u32) -> ConnectError {
    close_control_socket(ws).await;
    ConnectError::KeyRotated {
        secret_base64,
        key_epoch,
    }
}

/// #4780 — how long a close the daemon sends waits for the server's answer:
/// the server's own close, or the socket's end once the server's teardown has
/// let the socket go. Two seconds hold a slow path's round trip, the far
/// side's delayed acknowledgement and a retransmission, and stay well inside
/// [`WS_SEND_TIMEOUT`], which bounds the send and this wait together. A
/// server that never answers holds an end this long.
const CLOSE_ANSWER_WITHIN: Duration = Duration::from_secs(2);

/// #4780 — how the control socket ends at every end the daemon chooses: a
/// shutdown, a sleep, the polled re-key, a goodbye and a key rotation. A close
/// frame goes through [`send_frame`], and then the socket is read, and what it
/// reads is dropped, until the server's answer: its own close, the socket's
/// end or an error, for [`CLOSE_ANSWER_WITHIN`] at most and never past
/// [`WS_SEND_TIMEOUT`] from the start. A send that fails or runs out reads
/// nothing, so a link that takes no write holds the end for `WS_SEND_TIMEOUT`
/// at most.
///
/// The read is what lets the close arrive. A socket dropped with input it has
/// not read is reset at once (on Linux and on Windows), and the reset discards
/// what the kernel still holds to send: a close that waits behind bytes the
/// far end has not acknowledged (Nagle's wait for their acknowledgement, a
/// closed window, a retransmission) is lost with them, and the pod reads the
/// socket's end as a failed read (`cause=error kind=eof`). Read to the
/// server's answer, the socket has nothing left unread when the loop's return
/// drops it, so the drop's FIN follows the close; and the answer came back
/// through every hop on the way (a proxy, a TLS-inspecting middlebox), so
/// none of them saw the daemon's leg end before it relayed the close.
async fn close_control_socket(ws: &mut Ws) {
    let start = tokio::time::Instant::now();
    if send_frame(ws, Message::Close(None)).await.is_err() {
        return;
    }
    let left = WS_SEND_TIMEOUT.saturating_sub(start.elapsed());
    let _ = tokio::time::timeout(CLOSE_ANSWER_WITHIN.min(left), async {
        while let Some(Ok(frame)) = ws.next().await {
            if frame.is_close() {
                break;
            }
        }
    })
    .await;
}

/// FR-163 P2 — `rc:rpc.cancel`'s first step, on the loop: withdraw the Fleet
/// RPC request `request_id` from `engine` if it has not run yet, and, only
/// then, the question it waits on the device's person for, which answers that
/// question `Cancelled`. The broker names a remote-control session's question
/// the same way, so a name that is no Fleet RPC request's withdraws nothing.
/// Returns whether the request was withdrawn, and whether its question was.
/// At the end of the file's code, so no anchor above moves.
fn withdraw_exec(
    engine: &crate::exec::ExecEngine,
    broker: &crate::consent::ConsentBroker,
    request_id: &str,
) -> (bool, bool) {
    let withdrawn = engine.withdraw(request_id);
    (withdrawn, withdrawn && broker.cancel(request_id))
}

/// FR-164 P2a — consent's notice to the controller (FR-34), on a task of its
/// own: the signalling loop goes on at once while `read`, the console's lock
/// as consent reads it (`lock_state::console_lock_soon`), waits its bound
/// there. Locked: `rc:consent.pending` with `host_locked`. Past the bound, a
/// read whose probe panicked, or none started (its kind at its cap): no
/// notice, as when nothing could answer, since it is advisory. A late notice
/// is harmless: the viewer takes it only while it awaits consent, and the
/// server relays it to a live session only.
fn tell_if_locked<R>(
    read: R,
    outbound_tx: mpsc::Sender<ClientMsg>,
    session_id: bson::oid::ObjectId,
    session_hex: String,
) -> tokio::task::JoinHandle<()>
where
    R: std::future::Future<Output = crate::lock_state::Came<crate::lock_state::ConsoleLock>>
        + Send
        + 'static,
{
    tokio::spawn(async move {
        let crate::lock_state::Came::Answer(lock) = read.await else {
            return;
        };
        if lock.is_locked() {
            info!(
                session = %session_hex,
                source = %lock.source_word(),
                "consent prompt on a LOCKED host — signalling the controller to unlock + approve"
            );
            let _ = outbound_tx.try_send(ClientMsg::ConsentPending {
                session_id,
                host_locked: true,
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FR-164 P2a — consent's notice waits off the signalling loop's thread:
    /// on a one-thread runtime the call returns at once while its read waits
    /// at a gate that only a task on that runtime opens, and the notice
    /// follows. A read past its bound, a read whose probe panicked, a kind at
    /// its cap and a reading of unlocked send none.
    #[tokio::test(flavor = "current_thread")]
    async fn consent_s_notice_waits_off_the_signalling_loop_s_thread() {
        use crate::lock_state::stand_in::{self, Gate, Stuck, WITHIN};
        use crate::lock_state::{Caller, Came, ConsoleLock, LockState, Warns, read_soon};
        let session_id = bson::oid::ObjectId::new();
        let locked = stand_in::wts(LockState::Locked).lock;
        let (gate, keeper) = Gate::kept_by_a_task();
        let (tx, mut rx) = mpsc::channel(4);
        let read = read_soon(
            stand_in::fresh::<ConsoleLock>(),
            stand_in::SHARED,
            Caller::Consent,
            WITHIN * 2,
            Warns::Once,
            move || {
                assert!(gate.wait(), "the read was let through");
                locked
            },
        );
        let telling = tell_if_locked(read, tx.clone(), session_id, session_id.to_hex());
        // Back at once, before anything was read: the loop went on.
        assert!(rx.try_recv().is_err());
        let notice = tokio::time::timeout(WITHIN * 2, rx.recv())
            .await
            .expect("the notice follows its read")
            .expect("a notice");
        assert!(
            matches!(notice, ClientMsg::ConsentPending { session_id: s, host_locked: true } if s == session_id),
            "{notice:?}"
        );
        telling.await.unwrap();
        keeper.abort();
        // Past its bound: no notice.
        let (stuck, let_go) = Stuck::new();
        let late = read_soon(
            stand_in::fresh::<ConsoleLock>(),
            stand_in::SHARED,
            Caller::Consent,
            std::time::Duration::from_millis(50),
            Warns::Once,
            move || {
                stuck.wait();
                locked
            },
        );
        tell_if_locked(late, tx.clone(), session_id, session_id.to_hex())
            .await
            .unwrap();
        drop(let_go);
        // A probe that panicked, a kind at its cap that started no read, or a
        // reading of unlocked: no notice.
        for came in [Came::Panicked, Came::Capped] {
            tell_if_locked(
                async move { came },
                tx.clone(),
                session_id,
                session_id.to_hex(),
            )
            .await
            .unwrap();
        }
        let unlocked = stand_in::wts(LockState::Unlocked).lock;
        tell_if_locked(
            async move { Came::Answer(unlocked) },
            tx,
            session_id,
            session_id.to_hex(),
        )
        .await
        .unwrap();
        assert!(rx.recv().await.is_none(), "no other notice was sent");
    }

    /// #3656 — the control socket's URL names the role and the tenant, and the
    /// token goes with it as the dial's credential, never in the URL.
    #[test]
    fn the_control_url_carries_the_tenant_and_no_token() {
        let dial = control_dial("wss://roomler.ai/ws", "64b1f0aa12cd34ef56ab78cd", "a.b/c");
        assert_eq!(
            dial.url,
            "wss://roomler.ai/ws?role=agent&tid=64b1f0aa12cd34ef56ab78cd"
        );
        assert_eq!(
            dial.credential,
            crate::ws_connect::Credential::token("a.b/c")
        );
    }

    /// #3280 — a later caps try reads the registry the session pump writes.
    #[test]
    fn a_session_on_this_device_is_live_for_a_caps_try() {
        let sessions = crate::rc_sessions::RcSessionRegistry::new();
        let live = live_on_this_host(sessions.clone());
        assert!(!live());
        let (kill, _rx) = tokio::sync::mpsc::channel(1);
        let session = bson::oid::ObjectId::new();
        sessions.insert(
            session,
            "a viewer".to_string(),
            "VIEW".to_string(),
            String::new(),
            kill,
        );
        assert!(live());
        sessions.remove(&session);
        assert!(!live());
    }

    fn caps_offering(
        codecs: &[&str],
        transports: &[&str],
    ) -> roomler_ai_remote_control::models::AgentCaps {
        roomler_ai_remote_control::models::AgentCaps {
            codecs: codecs.iter().map(|c| c.to_string()).collect(),
            transports: transports.iter().map(|t| t.to_string()).collect(),
            ..Default::default()
        }
    }

    /// A session's setup with the given codec pick, transport, grant and record
    /// context; the rest as an older server's request leaves it.
    fn a_setup(
        codec: &str,
        browser_caps: Option<Vec<String>>,
        transport: Option<&str>,
        permissions: roomler_ai_remote_control::permissions::Permissions,
        record: bool,
    ) -> SessionSetup {
        SessionSetup {
            codec: PendingCodec {
                chosen: codec.to_string(),
                browser_caps,
            },
            transport: transport.map(str::to_string),
            chroma: None,
            chunk_framing: false,
            audio: false,
            permissions,
            meta: (
                "Controller".to_string(),
                None,
                None,
                record.then_some(RecordMeta {
                    controller_user_id: bson::oid::ObjectId::new(),
                    prompt_window: None,
                }),
                crate::rc_overlay::RcOverlay::resolve(false),
                None,
                None,
                None,
            ),
        }
    }

    /// #3280 — a later try took Media Foundation while a person decided, and the offer
    /// comes minutes after the pick. A track bound to `av1` would carry no video and a
    /// pump for a transport with no cell left would end, so each is picked again. A
    /// pick that still stands is not asked about. #4690 — the setup they come from is
    /// read, never taken.
    #[test]
    fn an_offer_reads_its_picks_again_against_the_answer_in_force() {
        use roomler_ai_remote_control::permissions::Permissions;
        let session = bson::oid::ObjectId::new();
        let browser = vec!["av1".to_string(), "h265".to_string(), "h264".to_string()];
        let hevc_dc = Some("data-channel-hevc");
        let setup = a_setup(
            "av1",
            Some(browser.clone()),
            hevc_dc,
            Permissions::VIEW,
            false,
        );
        assert_eq!(
            picks_for_the_offer(&setup, session, || caps_offering(&["h265", "h264"], &[])),
            ("h264".to_string(), None),
            "gone from the answer in force, so picked again, by the RTP track's rule"
        );
        assert_eq!(
            setup.codec.chosen, "av1",
            "the setup stays as the request left it"
        );
        assert_eq!(setup.transport.as_deref(), hevc_dc);

        let setup = a_setup(
            "h265",
            Some(browser.clone()),
            hevc_dc,
            Permissions::VIEW,
            false,
        );
        assert_eq!(
            picks_for_the_offer(&setup, session, || {
                caps_offering(&["av1", "h265", "h264"], &["data-channel-hevc"])
            }),
            ("h265".to_string(), Some("data-channel-hevc".to_string())),
            "still offered, so it stands, even with a better one there now"
        );

        // A GUI worker's picks are the daemon's, from an answer it does not hold.
        let setup = a_setup("av1", None, hevc_dc, Permissions::VIEW, false);
        assert_eq!(
            picks_for_the_offer(&setup, session, || {
                panic!("a worker does not ask its own answer")
            }),
            ("av1".to_string(), Some("data-channel-hevc".to_string())),
        );
    }

    /// #3468, from review — a re-offer's peer carries the recording only with
    /// RECORD in its grant AND a record context, both in the session's setup,
    /// which a re-offer is built from (#4690). Red when the grant alone, or the
    /// context alone, counts.
    #[test]
    fn only_a_reoffer_with_record_and_its_context_carries_the_recording() {
        use roomler_ai_remote_control::permissions::Permissions;
        let record = Permissions::VIEW | Permissions::RECORD;
        let setup = |permissions, context| a_setup("h264", None, None, permissions, context);
        assert!(!reoffer_carries_record(&setup(Permissions::VIEW, true)));
        assert!(!reoffer_carries_record(&setup(record, false)));
        assert!(reoffer_carries_record(&setup(record, true)));
    }

    /// #4690 (C4) — every setup is cleared only where the device's standing
    /// ends (a goodbye that removes it) or where the store's clock cannot be
    /// trusted (a sleep, a resume from suspend), beside that exit's teardown.
    /// Every other exit sweeps: a refused token sweeps once it has closed every
    /// peer, the key rotation leaves the setups to the sweep after every
    /// connection, and a connection the server replaced keeps them.
    #[test]
    fn only_a_removed_device_or_a_sleep_clears_the_setups_and_every_other_exit_sweeps() {
        let code: String = include_str!("signaling.rs")
            .split("\nmod tests {")
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        let window = |exit: &str, teardown: &str, until: &str| -> String {
            code.split(teardown)
                .nth(1)
                .unwrap_or_else(|| panic!("{exit}: its teardown"))
                .split(until)
                .next()
                .unwrap()
                .to_string()
        };
        let clears = [
            (
                "sleep",
                "peers.end_connection(ConnExit::Sleep).await;close_side(side,ConnExit::Sleep.label()).await;",
                "returnOk(());",
            ),
            (
                "the sleep hold",
                "table.close_all(ConnExit::Sleep.label()).await;close_side(&mutside,ConnExit::Sleep.label()).await;",
                "tokio::select!{",
            ),
            (
                "resume from suspend",
                "peers.end_connection(ConnExit::ResumeFromSuspend).await;close_side(side,ConnExit::ResumeFromSuspend.label()).await;",
                "returnErr(",
            ),
            (
                "resume from suspend at the RX deadline",
                "ifConnExit::after_rx_deadline(paused)==ConnExit::ResumeFromSuspend{close_side(side,ConnExit::ResumeFromSuspend.label()).await;",
                "}",
            ),
            (
                "a goodbye that removes the device",
                "peers.end_connection(ConnExit::Goodbye).await;",
                "returnErr(end_on_goodbye(ws,reason,message).await);",
            ),
        ];
        for (exit, teardown, until) in clears {
            assert!(
                window(exit, teardown, until).contains("setups.clear();"),
                "{exit}"
            );
        }
        assert_eq!(
            code.matches("setups.clear();").count(),
            clears.len(),
            "no other exit clears them"
        );
        let (exit, teardown, until) = clears[clears.len() - 1];
        assert!(
            window(exit, teardown, until).contains(
                "if!matches!(reason,AgentCloseReason::ReplacedByNewerConnection){setups.clear();}"
            ),
            "a replaced connection keeps them"
        );
        assert!(
            window(
                "a refused token",
                "table.close_all(\"token_refused\").await;",
                "//FR-103",
            )
            .contains("setups.sweep("),
            "a refused token sweeps"
        );
        assert!(
            !window(
                "the key rotation",
                "peers.end_connection(ConnExit::KeyRotated).await;",
                "returnErr(end_on_key_rotation(ws,secret_base64,key_epoch).await);",
            )
            .contains("setups.clear();"),
            "the key rotation sweeps"
        );
        assert!(
            window(
                "every connection",
                "letattempt=connect_once(",
                "matchattempt{"
            )
            .contains("setups.sweep("),
            "the sweep after every connection"
        );
    }

    /// #4690 — a GUI worker's setup from the daemon's params waits for its
    /// offer as long as a setup whose request asked the longest consent window
    /// the device takes at its word: the params carry no window, so no consent
    /// the server may ask outlasts the wait. It is bounded all the same.
    #[test]
    fn a_setup_from_the_daemons_params_waits_out_the_longest_consent_window() {
        use crate::session_setup::{
            CONSENT_WINDOW_CAP, OFFER_WAIT, SessionSetups, offer_wait_after,
        };
        let wait = setup_wait(None);
        assert_eq!(wait, offer_wait_after(CONSENT_WINDOW_CAP));
        let t0 = std::time::Instant::now();
        let session = bson::oid::ObjectId::new();
        let mut setups = SessionSetups::default();
        setups.store(session, "the params' setup".to_string(), wait, t0);
        // An offer after ten minutes of consent, longer than any window a
        // server asks today.
        let late = t0 + Duration::from_secs(600) + OFFER_WAIT;
        assert_eq!(setups.sweep(late, |_| false), 0, "still waiting");
        assert_eq!(
            setups.for_offer(&session, late).as_deref(),
            Some("the params' setup")
        );
        let mut setups = SessionSetups::default();
        setups.store(session, "never offered".to_string(), wait, t0);
        assert_eq!(
            setups.sweep(t0 + CONSENT_WINDOW_CAP + OFFER_WAIT, |_| false),
            1,
            "bounded"
        );
    }

    /// #2551 — a `ws.text` stage is refined to the message's wire tag, read
    /// straight from the JSON. Anything without a plain `t` gives `None`, and
    /// the arm then names `?` rather than failing.
    #[test]
    fn a_server_message_tag_is_read_from_its_json() {
        assert_eq!(
            server_msg_tag(r#"{"t":"rc:ssh.response","request_id":"x","port":2222}"#),
            Some("rc:ssh.response")
        );
        assert_eq!(
            server_msg_tag(r#"{"port":2222,"t":"rc:goodbye"}"#),
            Some("rc:goodbye")
        );
        assert_eq!(server_msg_tag(r#"{"request_id":"x"}"#), None);
        assert_eq!(server_msg_tag("not json"), None);
        // Every real tag parses: one the dispatch handles, serialised here.
        let msg = ServerMsg::Goodbye {
            reason: AgentCloseReason::AgentDeleted,
            message: "x".into(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(server_msg_tag(&json), Some("rc:goodbye"));
    }

    /// FR-137 compatibility test 3 — a frame in one of FR-90's retired
    /// families (an older server's `rc:hive.start`, say) no longer decodes as
    /// a `ServerMsg`. The decode-failure arm reads its tag, which starts
    /// `rc:`, so the frame is named in a WARN and dropped; that arm only logs,
    /// so the socket stays up.
    #[test]
    fn a_retired_family_frame_fails_to_decode_and_is_named_by_its_tag() {
        for text in [
            r#"{"t":"rc:hive.start","session_id":"s","prompt":"x"}"#,
            r#"{"t":"rc:vault.leased","req_id":"r"}"#,
            r#"{"t":"rc:knowhow.scan","scan_id":"k"}"#,
        ] {
            assert!(serde_json::from_str::<ServerMsg>(text).is_err(), "{text}");
            let tag = undecodable_frame_tag(text).expect("a `t`");
            assert!(tag.starts_with("rc:"), "{tag}: the WARN arm, not debug");
        }
    }

    /// #2221 — a dropped session that lived restarts the reconnect ladder. A
    /// quick drop, or a failure inside an outage, keeps climbing it.
    #[test]
    fn a_session_that_lived_restarts_the_ladder() {
        let climbed = Duration::from_secs(8);
        assert_eq!(
            ladder_after_drop(climbed, true, LADDER_PROVEN_AFTER),
            Duration::from_secs(1),
            "a session past the bar starts its outage at 1 s"
        );
        assert_eq!(
            ladder_after_drop(
                climbed,
                true,
                LADDER_PROVEN_AFTER - Duration::from_millis(1)
            ),
            climbed,
            "a server that accepts and drops at once must not reset the ladder"
        );
        assert_eq!(
            ladder_after_drop(climbed, false, LADDER_PROVEN_AFTER + Duration::from_secs(1)),
            climbed,
            "an attempt that never sent its hello keeps climbing, however long it hung"
        );
    }

    /// FR-22 P6 — the wait once a socket of this daemon reached the server:
    /// the draw, or what is left of the 10 s spacing since the failed attempt
    /// began, and only when that ends before the ladder's own dial.
    #[test]
    fn a_path_wake_brings_a_dial_forward_and_never_back() {
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        assert_eq!(PATH_WAKE_SPACING, s(10), "the docs and the key say 10 s");
        assert_eq!(
            path_wake_after(s(20), s(15), ms(700)),
            Some(ms(700)),
            "past the spacing, the draw alone"
        );
        assert_eq!(
            path_wake_after(s(29), s(3), ms(700)),
            Some(s(7)),
            "3 s into the attempt, the spacing's 7 s bind"
        );
        assert_eq!(
            path_wake_after(s(29), ms(9_800), ms(700)),
            Some(ms(700)),
            "a draw longer than what is left of the spacing"
        );
        assert_eq!(
            path_wake_after(ms(700), s(15), ms(700)),
            None,
            "a draw equal to the time left brings nothing forward"
        );
        assert_eq!(
            path_wake_after(s(7), s(3), ms(700)),
            None,
            "nor does a spacing equal to the time left"
        );
        assert_eq!(
            path_wake_after(Duration::ZERO, s(15), ms(700)),
            None,
            "with no time left the ladder's dial is due"
        );
    }

    /// FR-22 P6 — only a dial that got no HTTP answer is marked: the path
    /// failed, not the front. An answer of any status and any other protocol
    /// error are the front speaking.
    #[test]
    fn only_a_dial_with_no_http_answer_is_marked() {
        use std::io::ErrorKind;
        use tokio_tungstenite::tungstenite::{self, error::ProtocolError};
        let marked = |e: anyhow::Error| e.downcast_ref::<NoHttpAnswer>().is_some();
        for kind in [
            ErrorKind::HostUnreachable,
            ErrorKind::UnexpectedEof,
            ErrorKind::TimedOut,
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionReset,
        ] {
            let e = tungstenite::Error::Io(std::io::Error::from(kind));
            assert!(got_no_http_answer(&e), "{kind:?}");
            assert!(marked(dial_failed(e)), "{kind:?}");
        }
        let unfinished = tungstenite::Error::Protocol(ProtocolError::HandshakeIncomplete);
        assert!(got_no_http_answer(&unfinished));
        assert!(
            marked(dial_failed(unfinished)),
            "the stream ended unanswered"
        );
        assert!(marked(dial_timed_out()), "the dial's own timeout");

        let answered = |status: u16| {
            tungstenite::Error::Http(Box::new(
                tungstenite::http::Response::builder()
                    .status(status)
                    .body(None)
                    .unwrap(),
            ))
        };
        for status in [401, 502, 503] {
            assert!(!got_no_http_answer(&answered(status)), "{status}");
            assert!(!marked(dial_failed(answered(status))), "{status}");
        }
        for other in [
            ProtocolError::SecWebSocketAcceptKeyMismatch,
            ProtocolError::WrongHttpVersion,
            ProtocolError::MissingUpgradeWebSocketHeader,
            ProtocolError::ResetWithoutClosingHandshake,
        ] {
            let e = tungstenite::Error::Protocol(other);
            assert!(!got_no_http_answer(&e), "{e}");
            assert!(!marked(dial_failed(e)));
        }
    }

    /// FR-22 P6 — the mark changes no line: a marked dial's error reads as the
    /// same dial's error read before it, in the error and in its `cause`, and
    /// FR-28's 502 check still finds the dial's own error under it.
    #[test]
    fn a_marked_dial_error_reads_as_it_always_did() {
        use tokio_tungstenite::tungstenite::{self, error::ProtocolError};
        let io =
            || tungstenite::Error::Io(std::io::Error::from(std::io::ErrorKind::HostUnreachable));
        let unfinished = || tungstenite::Error::Protocol(ProtocolError::HandshakeIncomplete);
        for (marked, before) in [
            (
                dial_failed(io()),
                anyhow::Error::new(io()).context("ws connect"),
            ),
            (
                dial_failed(unfinished()),
                anyhow::Error::new(unfinished()).context("ws connect"),
            ),
            (
                dial_timed_out(),
                anyhow::anyhow!(
                    "ws connect timed out after {}s",
                    WS_CONNECT_TIMEOUT.as_secs()
                ),
            ),
        ] {
            assert!(marked.downcast_ref::<NoHttpAnswer>().is_some());
            assert_eq!(marked.to_string(), before.to_string());
            assert_eq!(format!("{marked:#}"), format!("{before:#}"));
            assert_eq!(error_chain(marked.as_ref()), error_chain(before.as_ref()));
        }
        assert_eq!(dial_failed(io()).to_string(), "ws connect");
        assert_eq!(
            dial_timed_out().to_string(),
            "ws connect timed out after 30s"
        );
        assert!(matches!(
            dial_failed(io()).downcast_ref::<tungstenite::Error>(),
            Some(tungstenite::Error::Io(_))
        ));
    }

    /// FR-22 P6 — the arm hears an upgrade, and once the counter's sender is
    /// gone it turns itself off for good instead of answering at once forever.
    /// With the switch off it has nothing to hear.
    #[tokio::test]
    async fn the_path_wake_hears_an_upgrade_and_turns_off_without_its_sender() {
        let quiet = Duration::from_millis(100);
        let (tx, rx) = tokio::sync::watch::channel(0u64);
        let mut ear = Some(rx);
        tx.send_modify(|n| *n += 1);
        tokio::time::timeout(Duration::from_secs(5), next_upgrade(&mut ear))
            .await
            .expect("an upgrade wakes it");
        assert!(
            tokio::time::timeout(quiet, next_upgrade(&mut ear))
                .await
                .is_err(),
            "the same upgrade does not wake it twice"
        );
        drop(tx);
        assert!(
            tokio::time::timeout(quiet, next_upgrade(&mut ear))
                .await
                .is_err(),
            "a sender gone is no wake"
        );
        assert!(ear.is_none(), "the arm turned itself off");
        let mut off: Option<tokio::sync::watch::Receiver<u64>> = None;
        assert!(
            tokio::time::timeout(quiet, next_upgrade(&mut off))
                .await
                .is_err()
        );
    }

    /// FR-102 P9d — the sample `send_one_session_stats` builds (via the shared
    /// `session_stats_msg`, for both the 30 s tick and the carrier-ready
    /// trigger) carries REAL telemetry and the recorded carrier. ⚠️ Never a
    /// zeros sample: `merge_live_stats` `$set`s every counter, so a zeros
    /// sample would overwrite the server's live totals. This locks that the
    /// builder copies the telemetry through rather than defaulting it.
    #[test]
    fn a_session_stats_sample_carries_real_telemetry_and_the_carrier() {
        let sid = bson::oid::ObjectId::new();
        let t = crate::peer::SessionTelemetry {
            bytes_sent: 1_234,
            bytes_recv: 5_678,
            rtt_ms: 42.0,
            fps: 30.0,
            keyframe_requests: 3,
            input_events: 7,
            shared_seconds: 0,
            mixed_dial_seconds: 0,
            carrier: Some(crate::session_carrier::SessionCarrier::OverlayTurn),
            decode_errors: Some(2),
            video: Some(roomler_ai_remote_control::models::SessionVideo {
                encoder: "h264_qsv".into(),
                capture: "system-context".into(),
                input_path: "cpu".into(),
                input_reason: Some("denied".into()),
                // FR-135 R0 — and the summary rides the same reading.
                chroma: Some("yuv420".into()),
                moving_s: Some(12),
                sparse_s: Some(40),
                frames_encoded: Some(700),
                frames_keepalive: Some(40),
                followers: Some(1),
                first_frame_ms: Some(480),
                // FR-135 R0 — and the viewer's counts.
                frames_painted: Some(690),
                freezes: Some(1),
            }),
        };
        match session_stats_msg(sid, &t, Default::default()) {
            ClientMsg::SessionStats {
                session_id,
                bytes_sent,
                bytes_recv,
                rtt_ms,
                keyframe_requests,
                input_events,
                carrier,
                decode_errors,
                video,
                ..
            } => {
                // FR-132 P1 — the viewer's decode errors ride it too.
                assert_eq!(decode_errors, Some(2));
                // FR-132 P1d — and what the video ran on.
                assert_eq!(video, t.video);
                assert_eq!(session_id, sid.to_hex());
                assert_eq!(bytes_sent, 1_234);
                assert_eq!(bytes_recv, 5_678);
                assert_eq!(rtt_ms, 42.0);
                assert_eq!(keyframe_requests, 3);
                assert_eq!(input_events, 7);
                // The whole point of P9d: the carrier rides the early sample.
                assert_eq!(carrier.as_deref(), Some("overlay_turn"));
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// FR-102 P9d — a carrier the observation could not name still rides the
    /// sample: `unknown` recorded beats absent (P9c's "never direct for an
    /// unknown tier"), and the trigger sends it regardless. A session that
    /// never recorded one carries `None`, which the server reads as unknown.
    #[test]
    fn an_unknown_carrier_rides_the_sample_but_none_is_absent() {
        let unknown = crate::peer::SessionTelemetry {
            carrier: Some(crate::session_carrier::SessionCarrier::Unknown),
            ..Default::default()
        };
        match session_stats_msg(bson::oid::ObjectId::new(), &unknown, Default::default()) {
            ClientMsg::SessionStats { carrier, .. } => {
                assert_eq!(carrier.as_deref(), Some("unknown"))
            }
            other => panic!("wrong variant: {other:?}"),
        }
        let none = crate::peer::SessionTelemetry::default();
        match session_stats_msg(bson::oid::ObjectId::new(), &none, Default::default()) {
            ClientMsg::SessionStats { carrier, .. } => assert_eq!(carrier, None),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// FR-102 P9d — a peer for `send_one_session_stats`: the production
    /// `AgentPeer`, built as `handle_server_msg` builds one, with `tx` as the
    /// sender it is constructed with (the FR-43 P2b-2 seam). Never offered
    /// anything, so it gathers no ICE and its telemetry answers at once.
    async fn peer_with_sender(
        session_id: bson::oid::ObjectId,
        tx: mpsc::Sender<ClientMsg>,
    ) -> AgentPeer {
        AgentPeer::new(
            session_id,
            &[],
            tx,
            crate::encode::EncoderPreference::Software,
            "h264".into(),
            "h264".into(),
            None,
            None,
            false,
            false,
            roomler_ai_remote_control::permissions::Permissions::VIEW,
            "p9d-unit".into(),
            None,
            crate::rc_overlay::RcOverlay::default(),
            crate::rc_sessions::RcSessionRegistry::new(),
            // The carrier-ready signal: nothing reads it here, the test calls
            // the helper the arm would call.
            mpsc::channel(1).0,
            crate::media_paths::MediaPaths::default(),
            Gather::LoopbackOnly,
        )
        .await
        .expect("AgentPeer::new")
    }

    /// FR-102 P9d — a session's stats follow THE PEER'S OWN SENDER (the FR-43
    /// seam), not the loop's WS. Without a supervised Mac this is the only
    /// proof of the delegated road: a peer built with sender `A` — on a
    /// worker, the delegation channel to the daemon — puts its sample, the
    /// carrier riding it, on `A` and nowhere else. The helper is the real one
    /// both the 30 s tick and the carrier-ready arm call.
    #[tokio::test]
    async fn a_session_stats_sample_leaves_through_the_peers_own_sender() {
        let sid = bson::oid::ObjectId::new();
        let (a_tx, mut a_rx) = mpsc::channel::<ClientMsg>(8);
        let peer = peer_with_sender(sid, a_tx).await;
        peer.record_carrier_for_test(crate::session_carrier::SessionCarrier::OverlayTurn);

        let queued = send_one_session_stats(sid, &peer, "p9d-test").await;
        let first = a_rx.try_recv();
        let second = a_rx.try_recv();
        // A WebRTC peer frees nothing on drop: close it before any assertion
        // can panic.
        peer.close().await;

        assert!(queued, "the sample is queued on the peer's sender");
        match first.expect("one message on the peer's sender") {
            ClientMsg::SessionStats {
                session_id,
                carrier,
                ..
            } => {
                assert_eq!(session_id, sid.to_hex());
                assert_eq!(
                    carrier.as_deref(),
                    Some("overlay_turn"),
                    "the recorded carrier rides the sample"
                );
            }
            other => panic!("not a session stats sample: {other:?}"),
        }
        assert!(
            second.is_err(),
            "exactly one sample, nothing else: {second:?}"
        );
    }

    /// FR-148 AC33 — the sample carries the reconciled code. A session
    /// recorded `direct` on a peer-reflexive remote carries `direct` until
    /// the viewer reports its relay, and `turn` from then on, through the
    /// helper both the 30 s tick and the early send call.
    #[tokio::test]
    async fn session_stats_carry_the_reconciled_code() {
        use crate::session_carrier::{CandidateKind, PairView, RemoteRelay, SessionCarrier};
        let sid = bson::oid::ObjectId::new();
        let (tx, mut rx) = mpsc::channel::<ClientMsg>(8);
        let peer = peer_with_sender(sid, tx).await;
        let pair = PairView {
            local_kind: CandidateKind::Host,
            remote_kind: CandidateKind::Prflx,
            local_addr: "192.168.1.9".into(),
            remote_addr: "203.0.113.7".into(),
            remote_relay: RemoteRelay::NotShown,
        };
        peer.carrier_for_test().record(
            SessionCarrier::Direct,
            Some(&pair),
            false,
            std::time::Instant::now(),
        );
        let before = send_one_session_stats(sid, &peer, "ac33-test").await;
        let first = rx.try_recv();
        let changed = peer
            .carrier_for_test()
            .note(sid, Some(crate::media_deadline::ViewerRelay::Tls));
        let after = send_one_session_stats(sid, &peer, "ac33-test").await;
        let second = rx.try_recv();
        // A WebRTC peer frees nothing on drop: close it before any assertion
        // can panic.
        peer.close().await;

        assert!(
            before && after,
            "both samples are queued on the peer's sender"
        );
        assert!(changed, "the viewer's report reconciled the record");
        let code = |m: Result<ClientMsg, mpsc::error::TryRecvError>| match m {
            Ok(ClientMsg::SessionStats { carrier, .. }) => carrier,
            other => panic!("not a session stats sample: {other:?}"),
        };
        assert_eq!(code(first).as_deref(), Some("direct"), "the record");
        assert_eq!(code(second).as_deref(), Some("turn"), "reconciled");
    }

    /// FR-102 P9d — `try_send`, never an await: a sender whose queue is full
    /// (the loop that calls this drains it, so awaiting would wait on itself)
    /// or closed queues nothing this round, hands the FR-101 P3 file notes
    /// back for the next tick, and panics on nothing.
    #[tokio::test]
    async fn a_full_or_closed_sender_restores_the_file_notes_and_sends_nothing() {
        use roomler_ai_remote_control::signaling::TransferDirection;
        let sid = bson::oid::ObjectId::new();
        // Capacity one: the first sample fills it.
        let (a_tx, mut a_rx) = mpsc::channel::<ClientMsg>(1);
        let peer = peer_with_sender(sid, a_tx).await;
        let filled = send_one_session_stats(sid, &peer, "p9d-test").await;

        // Full: the note the sample took comes back for the next tick.
        crate::session_telemetry::counters(sid).note_file(
            TransferDirection::ToHost,
            "report.pdf",
            1234,
        );
        let queued_full = send_one_session_stats(sid, &peer, "p9d-test").await;
        let after_full = crate::session_telemetry::counters(sid).take_transfers();
        let still_queued = a_rx.try_recv();

        // Closed: the receiver is gone.
        drop(a_rx);
        crate::session_telemetry::counters(sid).note_file(
            TransferDirection::FromHost,
            "salaries.xlsx",
            99,
        );
        let queued_closed = send_one_session_stats(sid, &peer, "p9d-test").await;
        let after_closed = crate::session_telemetry::counters(sid).take_transfers();
        peer.close().await;

        assert!(filled, "the first sample fills the one-slot queue");
        assert!(!queued_full, "a full queue takes no sample");
        assert_eq!(after_full.files.len(), 1, "the file note is handed back");
        assert_eq!(after_full.files[0].bytes, 1234);
        assert!(
            matches!(still_queued, Ok(ClientMsg::SessionStats { .. })),
            "the first sample is still the only thing queued: {still_queued:?}"
        );
        assert!(!queued_closed, "a closed queue takes no sample");
        assert_eq!(after_closed.files.len(), 1, "… and hands its note back too");
        assert_eq!(after_closed.files[0].bytes, 99);
    }

    /// #2221 — `note_ws_down` says whether a failure STARTED an outage: the
    /// first failure after a hello does, every later one in that outage does
    /// not.
    #[test]
    fn only_the_first_failure_after_a_hello_starts_an_outage() {
        let ctx = OrgCtx::primary(crate::token_slot::TokenSlot::new("t"));
        assert!(ctx.note_ws_down(), "the first failure starts an outage");
        assert!(!ctx.note_ws_down(), "the next one is inside it");
        ctx.note_ws_up_and_maybe_recheck_update();
        assert!(
            ctx.note_ws_down(),
            "after a hello, the next failure starts a new one"
        );
    }

    /// #4611 — a daemon's session peers gather on every interface, as they did
    /// before the switch: each `OrgCtx` the daemon builds (`run_cmd`'s
    /// primary, unenrolled or not, and its secondaries, each with the
    /// environment's renewal knobs) carries `AllInterfaces`. Only
    /// `with_rc_gather`, which no production code calls, confines it.
    #[test]
    fn a_daemons_session_peers_gather_on_every_interface() {
        let slot = || crate::token_slot::TokenSlot::new("t");
        let renewal = crate::token_renewal::Settings::default;
        assert_eq!(Gather::default(), Gather::AllInterfaces);
        for (what, ctx) in [
            ("primary", OrgCtx::primary(slot())),
            (
                "primary, renewal",
                OrgCtx::primary(slot()).with_renewal(renewal()),
            ),
            (
                "primary, renewal, unenrolled",
                OrgCtx::primary(slot()).with_renewal(renewal()).unenrolled(),
            ),
            ("secondary", OrgCtx::secondary("acme", slot())),
            (
                "secondary, renewal",
                OrgCtx::secondary("acme", slot()).with_renewal(renewal()),
            ),
            (
                "a test's flat redial",
                OrgCtx::primary(slot()).with_flat_redial(crate::ws_connect::FlatRedial::off()),
            ),
        ] {
            assert_eq!(ctx.rc_gather, Gather::AllInterfaces, "{what}");
            // A clone (`run_cmd` hands each loop one) keeps it.
            assert_eq!(
                ctx.clone().rc_gather,
                Gather::AllInterfaces,
                "{what}, cloned"
            );
        }
        let confined = OrgCtx::primary(slot()).with_rc_gather(Gather::LoopbackOnly);
        assert_eq!(confined.rc_gather, Gather::LoopbackOnly);
        assert_eq!(
            confined.with_renewal(renewal()).unenrolled().rc_gather,
            Gather::LoopbackOnly,
            "the other builders leave a test's choice alone"
        );
    }

    /// FR-27 P10 — the host's Disconnect names itself on the wire. The
    /// viewer's "the person at the device ended the session" notice and the
    /// audit both key on this spelling; `agent_hangup` would read as the
    /// daemon giving the session up, which is a different story.
    #[test]
    fn a_host_disconnect_terminates_as_host_disconnect() {
        let sid = bson::oid::ObjectId::new();
        let msg = host_disconnect_terminate(sid);
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""t":"rc:terminate""#), "{json}");
        assert!(json.contains(r#""reason":"host_disconnect""#), "{json}");
        match msg {
            ClientMsg::Terminate {
                session_id,
                reason,
                limit,
            } => {
                assert_eq!(session_id, sid);
                assert_eq!(reason, EndReason::HostDisconnect);
                assert_eq!(limit, None, "a host disconnect is no limit");
            }
            other => panic!("wrong message: {other:?}"),
        }
    }

    /// FR-101 P4b-2 — the idle end on the wire: `idle_timeout`, the reason
    /// every server knows, naming `limit: "idle"`, which the hub honours from
    /// the agent. The host's Disconnect is untouched by it.
    #[test]
    fn an_idle_end_terminates_as_idle_timeout_naming_the_limit() {
        let sid = bson::oid::ObjectId::new();
        let json = serde_json::to_string(&DeviceEnd::Idle.terminate(sid)).unwrap();
        assert!(json.contains(r#""t":"rc:terminate""#), "{json}");
        assert!(json.contains(r#""reason":"idle_timeout""#), "{json}");
        assert!(json.contains(r#""limit":"idle""#), "{json}");
        let host = DeviceEnd::HostDisconnect(crate::rc_sessions::Via::LocalApi);
        let json = serde_json::to_string(&host.terminate(sid)).unwrap();
        assert!(json.contains(r#""reason":"host_disconnect""#), "{json}");
        assert!(!json.contains("limit"), "{json}");
        assert_eq!(DeviceEnd::Idle.label(), "idle_timeout");
        assert_eq!(host.label(), "host_disconnect");
        assert_eq!(DeviceEnd::NoVideo.label(), "no_video");
    }

    /// FR-101 P4b-2 — either channel ends a session, each under its own
    /// reason: the overlay's Disconnect and an idle watcher's hand-back.
    #[tokio::test]
    async fn either_channel_ends_a_session() {
        use crate::rc_sessions::Via;
        let (kill_tx, mut kill_rx) = mpsc::channel(1);
        let (idle_tx, mut idle_rx) = mpsc::channel(1);
        let (a, b) = (bson::oid::ObjectId::new(), bson::oid::ObjectId::new());
        idle_tx.send(a).await.unwrap();
        assert_eq!(
            device_end(&mut kill_rx, &mut idle_rx).await,
            Some((a, DeviceEnd::Idle))
        );
        kill_tx.send((b, Via::OverlayBadge)).await.unwrap();
        assert_eq!(
            device_end(&mut kill_rx, &mut idle_rx).await,
            Some((b, DeviceEnd::HostDisconnect(Via::OverlayBadge)))
        );
    }

    /// #4010, #4016 — the lines logged on this thread while it lives, as the
    /// daemon's log file writes them. A `#[tokio::test]` polls every task it
    /// spawns on this thread, so their lines land here too. Through the one
    /// capture helper (#3403).
    struct Logged {
        log: roomler_log_capture::Captured,
        _scope: roomler_log_capture::Scope,
    }

    impl Logged {
        fn start() -> Self {
            let log = roomler_log_capture::Captured::default();
            let subscriber = roomler_log_capture::fmt(log.clone())
                .with_target(false)
                .without_time()
                .finish();
            Self {
                log,
                _scope: roomler_log_capture::set_default(subscriber),
            }
        }

        /// The lines logged so far that contain `needle`, in order.
        fn lines_with(&self, needle: &str) -> Vec<String> {
            self.log
                .text()
                .lines()
                .filter(|l| l.contains(needle))
                .map(str::to_string)
                .collect()
        }

        /// Where the first line that contains every one of `needles` is.
        fn first(&self, needles: &[&str]) -> usize {
            self.log
                .text()
                .lines()
                .position(|l| needles.iter().all(|n| l.contains(n)))
                .unwrap_or_else(|| panic!("no line with {needles:?}"))
        }
    }

    const HOST_ENDED: &str = "the person at the device ended the session";
    const IDLE_ENDED: &str = "idle limit reached — ending the session";

    /// #4010 — a peer for the tables a device end goes through: it closes and
    /// says nothing, and its pump has an encoder unless told otherwise.
    #[derive(Clone, Default)]
    struct EndsPeer {
        no_video: Arc<AtomicBool>,
    }

    impl TablePeer for EndsPeer {
        async fn close(&self) {}
        fn stop_serving(&self) {}
        fn is_connected(&self) -> bool {
            true
        }
        async fn say_on_control(&self, _text: String) {}
        fn is_dead(&self) -> bool {
            false
        }
        fn no_video(&self) -> bool {
            self.no_video.load(Ordering::SeqCst)
        }
    }

    /// No banner, no recording and no lock behind a test's sessions.
    fn no_real_end() -> crate::session_table::EndHook {
        Arc::new(|_: bson::oid::ObjectId, _: crate::session_table::RealEnd| {})
    }

    /// A session put on `table`, attached, on a link that can keep it.
    async fn attach_one(
        table: &mut SessionTable<EndsPeer>,
        tx: &mpsc::Sender<ClientMsg>,
    ) -> (bson::oid::ObjectId, EndsPeer) {
        let id = bson::oid::ObjectId::new();
        let peer = EndsPeer::default();
        let link = table.link(id, tx);
        table.insert(id, peer.clone(), Some(link)).await;
        (id, peer)
    }

    /// #4010 — the one line a device end logs: the person's names what asked,
    /// the idle limit's says so, and a pump with no encoder logs nothing here.
    /// Every road logs through it. The WS loop's arm logs a direct session's
    /// end once, before a kept session's end, which logs no second one, and a
    /// delegated session's through the function that ends it; nothing else
    /// logs the person's line. The arm needs a live socket, so it is read as
    /// source.
    #[test]
    fn a_device_end_is_logged_once_through_one_function() {
        use crate::rc_sessions::Via;
        let sid = bson::oid::ObjectId::new();
        for (end, want) in [
            (DeviceEnd::HostDisconnect(Via::ShareStop), Some(HOST_ENDED)),
            (DeviceEnd::Idle, Some(IDLE_ENDED)),
            (DeviceEnd::NoVideo, None),
        ] {
            let logs = Logged::start();
            log_device_end(sid, end);
            let all = logs.lines_with("");
            match want {
                Some(text) => {
                    assert_eq!(all.len(), 1, "{end:?}: {all:?}");
                    assert!(all[0].contains(text), "{end:?}: {all:?}");
                    assert!(all[0].contains(&format!("session_id={sid}")), "{all:?}");
                }
                None => assert!(all.is_empty(), "{end:?}: {all:?}"),
            }
        }
        let code: String = include_str!("signaling.rs")
            .split("\nmod tests {")
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        assert_eq!(
            code.matches("crate::rc_sessions::log_host_ended(").count(),
            1,
            "the person's line is logged in one place"
        );
        let arm = code
            .split("Some((sid,end))=device_end(kill_rx,idle_rx)=>{")
            .nth(1)
            .expect("the WS loop's device-end arm");
        let before_kept = arm
            .split("peers.end_kept_by_device(")
            .next()
            .expect("the arm ends a kept session");
        assert_eq!(
            before_kept.matches("log_device_end(sid,end);").count(),
            1,
            "a direct session's end is logged once, before a kept one's end"
        );
        assert_eq!(
            before_kept
                .matches("end_delegated_by_device(&muts.table,sid,end,true).await;")
                .count(),
            1,
            "a delegated session's, by the function that ends it"
        );
    }

    /// #4010 — a session of a GUI worker's delegated table that the device ends
    /// logs its end once, before the table ends it, as a direct session's is:
    /// the person's names what asked, and the idle limit's says so. A pump with
    /// no encoder logs what it did before, the table's line alone. Both roads
    /// that end such a session call this: the WS loop's device-end arm, and
    /// `end_in_gap` while no connection is up.
    ///
    /// Red before #4010: the arm's delegated branch moved on before the line,
    /// and the gap returned before it.
    #[tokio::test(start_paused = true)]
    async fn a_delegated_session_the_device_ends_logs_its_end_once() {
        use crate::rc_sessions::Via;
        let logs = Logged::start();
        let (tx, _channel) = mpsc::channel(64);
        let mut table = SessionTable::for_worker(8, no_real_end(), &tx);
        let (attached, _) = attach_one(&mut table, &tx).await;
        let (kept, _) = attach_one(&mut table, &tx).await;
        let (blind, blind_peer) = attach_one(&mut table, &tx).await;
        table
            .detach_named(&[kept], ConnExit::ReadError, Duration::from_secs(60))
            .await;
        blind_peer.no_video.store(true, Ordering::SeqCst);

        let by_the_person = DeviceEnd::HostDisconnect(Via::Notification);
        end_delegated_by_device(&mut table, attached, by_the_person, true).await;
        end_delegated_by_device(&mut table, kept, DeviceEnd::Idle, false).await;
        let asked_by_the_pump = DeviceEnd::HostDisconnect(Via::NoVideo);
        end_delegated_by_device(&mut table, blind, asked_by_the_pump, true).await;

        let host_ended = logs.lines_with(HOST_ENDED);
        assert_eq!(host_ended.len(), 1, "{host_ended:?}");
        assert!(
            host_ended[0].contains(&format!("session_id={attached}"))
                && host_ended[0].contains(r#"via="being_viewed_notification""#),
            "{host_ended:?}"
        );
        let idle = logs.lines_with(IDLE_ENDED);
        assert_eq!(idle.len(), 1, "{idle:?}");
        assert!(idle[0].contains(&format!("session_id={kept}")), "{idle:?}");
        assert!(
            logs.first(&[HOST_ENDED])
                < logs.first(&["rc session closed (delegated): ended at the device"]),
            "logged before the table ends it"
        );
        assert!(
            logs.first(&[IDLE_ENDED]) < logs.first(&["ended at the device while kept"]),
            "logged before the table ends it"
        );
        let blind_lines = logs.lines_with(&blind.to_hex());
        assert_eq!(
            blind_lines.len(),
            1,
            "the table's line alone: {blind_lines:?}"
        );
        assert!(
            blind_lines[0].contains(r#"why="no_video""#),
            "{blind_lines:?}"
        );
        assert_eq!(table.len(), 0, "each one ended");
    }

    /// #4010 — an end at the device while no connection is up logs once,
    /// before it ends anything: a kept session's, and one the table does not
    /// hold, which the next connection says. An idle hand-back for a session no
    /// longer held ends nothing and logs no end, as in the WS loop's arm.
    ///
    /// Red before #4010: no end in the gap logged the person's line.
    #[tokio::test(start_paused = true)]
    async fn an_end_at_the_device_in_a_gap_logs_once() {
        use crate::rc_sessions::Via;
        let logs = Logged::start();
        let mut table = SessionTable::new(8, no_real_end());
        let (tx, _conn) = mpsc::channel(64);
        assert!(table.begin_connection(true).await.is_empty());
        table.connected(&tx);
        table.set_window(60);
        let (kept, _) = attach_one(&mut table, &tx).await;
        table.end_connection(ConnExit::ReadError).await;
        assert_eq!(table.kept_ids(), vec![kept], "kept through the gap");
        let indicator = ViewerIndicator::disabled();
        let (gone, idle_gone) = (bson::oid::ObjectId::new(), bson::oid::ObjectId::new());

        let by_the_banner = DeviceEnd::HostDisconnect(Via::LocalApi);
        end_in_gap(&mut table, &mut None, kept, by_the_banner, &indicator).await;
        let by_the_badge = DeviceEnd::HostDisconnect(Via::OverlayBadge);
        end_in_gap(&mut table, &mut None, gone, by_the_badge, &indicator).await;
        end_in_gap(
            &mut table,
            &mut None,
            idle_gone,
            DeviceEnd::Idle,
            &indicator,
        )
        .await;

        let host_ended = logs.lines_with(HOST_ENDED);
        assert_eq!(host_ended.len(), 2, "{host_ended:?}");
        assert!(
            host_ended[0].contains(&format!("session_id={kept}"))
                && host_ended[0].contains(r#"via="localapi""#),
            "{host_ended:?}"
        );
        assert!(
            host_ended[1].contains(&format!("session_id={gone}"))
                && host_ended[1].contains(r#"via="overlay_badge""#),
            "{host_ended:?}"
        );
        assert!(
            logs.first(&[HOST_ENDED]) < logs.first(&["ended at the device while kept"]),
            "logged before the table ends it"
        );
        let gone_id = format!("session_id={gone}");
        assert!(
            logs.first(&[HOST_ENDED, &gone_id])
                < logs.first(&["device end for a session this loop does not hold"]),
            "logged before its end is queued"
        );
        assert!(
            logs.lines_with(IDLE_ENDED).is_empty(),
            "an idle hand-back with nothing to end logs no end"
        );
        assert!(table.kept_ids().is_empty(), "the kept one ended");
    }

    /// The grace is a field knob with a kill switch (`0`), never longer than
    /// the close budget, and anything unparseable falls back to the default.
    /// Tested on the parser, not the environment: a test that sets a process
    /// variable races every other test in this binary (#1787).
    #[test]
    fn host_disconnect_grace_is_bounded_and_switchable() {
        assert_eq!(
            host_disconnect_grace_from(None),
            HOST_DISCONNECT_GRACE_DEFAULT
        );
        assert_eq!(host_disconnect_grace_from(Some("0")), Duration::ZERO);
        assert_eq!(
            host_disconnect_grace_from(Some(" 250 ")),
            Duration::from_millis(250)
        );
        assert_eq!(host_disconnect_grace_from(Some("99999")), PEER_CLOSE_BUDGET);
        assert_eq!(
            host_disconnect_grace_from(Some("soon")),
            HOST_DISCONNECT_GRACE_DEFAULT
        );
        assert_eq!(
            host_disconnect_grace_from(Some("")),
            HOST_DISCONNECT_GRACE_DEFAULT
        );
    }

    fn gone(label: &str, reason: AgentCloseReason) -> SecondaryGoodbye {
        SecondaryGoodbye {
            label: label.into(),
            reason,
            message: "agent has been deleted".into(),
        }
    }

    /// #1750 — what `roomler status` shows for a refused secondary org names
    /// every way out, with THAT org's label, and keeps the `server goodbye
    /// (<reason>)` prefix operators and docs already search for.
    #[test]
    fn a_secondary_goodbye_names_every_way_out() {
        let text = gone("demo", AgentCloseReason::AgentDeleted).to_string();
        for want in [
            "server goodbye (AgentDeleted): agent has been deleted",
            "roomlerd re-enroll --org demo --token <new-jwt>",
            "roomlerd org disable demo",
            "roomlerd org enable demo",
            "roomlerd org rm demo",
        ] {
            assert!(text.contains(want), "{want:?} missing from: {text}");
        }
    }

    /// The supervisors choose the log level by TYPE, which must survive
    /// `anyhow` and a `.context()` layer. The same words without the type — the
    /// pre-#1750 error, or any other text — must not pass for one: a fault
    /// quietly demoted to DEBUG is the one outcome worse than the noise.
    #[test]
    fn a_secondary_goodbye_is_recognised_by_type_not_text() {
        let e = anyhow::Error::from(gone("demo", AgentCloseReason::PolicyRejected));
        assert!(is_secondary_goodbye(&e));
        assert!(is_secondary_goodbye(&e.context("org loop")));

        let lookalike = anyhow::anyhow!("{}", gone("demo", AgentCloseReason::AgentDeleted));
        assert!(
            !is_secondary_goodbye(&lookalike),
            "text alone never classifies"
        );
        assert!(!is_secondary_goodbye(&anyhow::anyhow!(
            "duplicate-instance duel: displaced 3× in the window"
        )));
    }

    /// A QUIC tunnel peer on loopback, as the `TunnelQuicSetup` arm builds
    /// one, for the map helpers below. On the loopback test socket, so nothing
    /// it does binds off loopback (#4548).
    fn quic_peer_for(
        sid: bson::oid::ObjectId,
        reap_tx: &crate::tunnel::reap::ReapSender,
    ) -> Arc<crate::tunnel::quic_peer::AgentQuicPeer> {
        Arc::new(
            crate::tunnel::quic_peer::AgentQuicPeer::setup_with(
                sid,
                "tok".to_string(),
                "127.0.0.1:0".parse().unwrap(),
                reap_tx.clone(),
                tunnel_core::transport::quic::QuicSocket::Loopback,
            )
            .expect("quic peer on loopback"),
        )
    }

    /// #1754 — the reap arm's decision. A report for a session no map holds
    /// is `None`, so the arm sends nothing; a held session comes back once
    /// and is gone from BOTH maps, so its own close's echo (the same
    /// handlers fire again) is `None` too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reap_for_an_unknown_or_already_reaped_session_takes_nothing() {
        let mut tunnel_peers = HashMap::new();
        let mut quic_peers: TunnelQuicPeers = HashMap::new();
        let (reap_tx, _reap_rx) = mpsc::channel(8);

        let unknown = bson::oid::ObjectId::new();
        assert!(
            take_reaped_tunnel_peer(unknown, &mut tunnel_peers, &mut quic_peers).is_none(),
            "a session no map holds takes nothing"
        );

        let sid = bson::oid::ObjectId::new();
        quic_peers.insert(sid, quic_peer_for(sid, &reap_tx));
        let first = take_reaped_tunnel_peer(sid, &mut tunnel_peers, &mut quic_peers)
            .expect("the held session is taken");
        assert_eq!(first.transport(), "quic");
        assert!(
            tunnel_peers.is_empty() && quic_peers.is_empty(),
            "taken out of both maps"
        );
        assert!(
            take_reaped_tunnel_peer(sid, &mut tunnel_peers, &mut quic_peers).is_none(),
            "a second report for the same session is a no-op"
        );
        if let ReapedTunnelPeer::Quic(peer) = first {
            peer.close();
        }
    }

    /// #1754 — the R3 reclaim re-adopts only parked peers whose connection
    /// is still open; one whose accept task ended while parked is ended
    /// instead of re-adopted (#4719).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_reclaim_drops_a_parked_quic_peer_whose_connection_ended() {
        let (reap_tx, _reap_rx) = mpsc::channel(8);
        let live_sid = bson::oid::ObjectId::new();
        let dead_sid = bson::oid::ObjectId::new();
        let live = quic_peer_for(live_sid, &reap_tx);
        let dead = quic_peer_for(dead_sid, &reap_tx);
        // End the dead one's accept task the way a client's departure
        // does from the task's point of view: it is over.
        dead.close();
        for _ in 0..100 {
            if dead.accept_ended() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(dead.accept_ended(), "the aborted accept task has ended");
        assert!(!live.accept_ended(), "the live one has not");

        let mut map: TunnelQuicPeers = HashMap::from([(live_sid, live), (dead_sid, dead)]);
        assert_eq!(end_parked_quic_corpses(&mut map), 1, "one corpse ended");
        assert!(map.contains_key(&live_sid), "the live peer is re-adopted");
        assert!(!map.contains_key(&dead_sid), "the corpse is not");
        map[&live_sid].close();
    }

    // ─── #4542: what a terminate closes at the exit ─────────────────────

    /// How long a cell below waits for anything it expects.
    const EXIT_WITHIN: Duration = Duration::from_secs(10);

    /// A relay conn that records when its last `Arc` drops.
    struct DropFlagged(relay::UdpRelayConn, Arc<AtomicBool>);

    #[async_trait::async_trait]
    impl relay::RelayConn for DropFlagged {
        async fn send_to(&self, buf: &[u8], dst: std::net::SocketAddr) -> std::io::Result<usize> {
            self.0.send_to(buf, dst).await
        }
        async fn recv_from(
            &self,
            buf: &mut [u8],
        ) -> std::io::Result<(usize, std::net::SocketAddr)> {
            self.0.recv_from(buf).await
        }
        fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
            self.0.local_addr()
        }
    }

    impl Drop for DropFlagged {
        fn drop(&mut self) {
            self.1.store(true, Ordering::SeqCst);
        }
    }

    /// One QUIC session on loopback with one TCP flow in service, as the exit
    /// runs it: the acceptor dialed `dst` and the client opened the flow.
    struct ExitRig {
        sid: bson::oid::ObjectId,
        tenant: String,
        map: TunnelQuicPeers,
        /// The UDP port the exit's endpoint (or its relay conn) holds.
        port: u16,
        /// Set when the relay conn under the exit's endpoint dropped.
        relay_dropped: Option<Arc<AtomicBool>>,
        conn: tunnel_core::transport::quic::QuicConnection,
        send: tunnel_core::transport::quic::SendStream,
        recv: tunnel_core::transport::quic::RecvStream,
        dst: tokio::net::TcpStream,
        replies: mpsc::Receiver<ClientMsg>,
        reaps: mpsc::Receiver<crate::tunnel::reap::TunnelReap>,
        _client: tunnel_core::transport::quic::QuicPeer,
    }

    async fn exit_rig(over_relay: bool) -> ExitRig {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tunnel_core::transport::quic::{self, QuicPeer, QuicSocket};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dst_port = listener.local_addr().unwrap().port();
        let sid = bson::oid::ObjectId::new();
        let (reap_tx, reaps) = mpsc::channel(8);
        let (peer, client, addr, relay_dropped) = if over_relay {
            let agent_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = agent_sock.local_addr().unwrap();
            let client_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let client_addr = client_sock.local_addr().unwrap();
            let dropped = Arc::new(AtomicBool::new(false));
            let agent_relay: Arc<dyn relay::RelayConn> = Arc::new(DropFlagged(
                relay::UdpRelayConn(agent_sock),
                Arc::clone(&dropped),
            ));
            let peer = Arc::new(
                crate::tunnel::quic_peer::AgentQuicPeer::setup_over_relay(
                    sid,
                    "tok".to_string(),
                    agent_relay,
                    reap_tx,
                )
                .unwrap(),
            );
            peer.permit(client_addr).await.unwrap();
            let client_relay: Arc<dyn relay::RelayConn> =
                Arc::new(relay::UdpRelayConn(client_sock));
            let csock = Arc::new(relay::RelayUdpSocket::new(client_relay).unwrap());
            let client =
                QuicPeer::client_over_abstract_socket(csock, peer.cert_fingerprint()).unwrap();
            (peer, client, addr, Some(dropped))
        } else {
            let peer = quic_peer_for(sid, &reap_tx);
            let addr: std::net::SocketAddr = peer.addrs()[0].parse().unwrap();
            let client = QuicPeer::client_with(
                "127.0.0.1:0".parse().unwrap(),
                peer.cert_fingerprint(),
                QuicSocket::Loopback,
            )
            .unwrap();
            (peer, client, addr, None)
        };
        let conn = client.connect(addr).await.unwrap();
        quic::client_authenticate(&conn, "tok").await.unwrap();

        let (tx, mut replies) = mpsc::channel(16);
        let forward = Arc::clone(&peer);
        tokio::spawn(async move {
            let acl = crate::tunnel::acl::AgentForwardAcl {
                enabled: true,
                allowlist: vec![],
            };
            crate::tunnel::acceptor::handle_forward_request_quic(
                sid,
                1,
                "127.0.0.1",
                dst_port,
                &acl,
                Duration::from_secs(2),
                &forward,
                tx,
                exit_flow(sid, 1, ProtocolKind::Tcp, "127.0.0.1", dst_port),
            )
            .await;
        });
        let (mut dst, _) = listener.accept().await.unwrap();
        assert!(matches!(
            replies.recv().await,
            Some(ClientMsg::TcpForwardAccept { .. })
        ));
        let (mut send, mut recv) = quic::open_flow(&conn, 1).await.unwrap();
        // One round trip, so the flow is in service end to end.
        let mut buf = [0u8; 4];
        send.write_all(b"ping").await.unwrap();
        dst.read_exact(&mut buf).await.unwrap();
        dst.write_all(b"pong").await.unwrap();
        recv.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");

        ExitRig {
            sid,
            tenant: bson::oid::ObjectId::new().to_hex(),
            map: HashMap::from([(sid, peer)]),
            port: addr.port(),
            relay_dropped,
            conn,
            send,
            recv,
            dst,
            replies,
            reaps,
            _client: client,
        }
    }

    impl ExitRig {
        /// An `rc:tunnel.terminate` for this session, from the wire, through
        /// the arm's QUIC half. `close_connection: None` leaves the field out.
        fn terminate(&mut self, reason: &str, close_connection: Option<bool>) {
            let field = close_connection
                .map(|c| format!(r#","close_connection":{c}"#))
                .unwrap_or_default();
            let frame = format!(
                r#"{{"t":"rc:tunnel.terminate","session_id":"{}","reason":"{reason}"{field}}}"#,
                self.sid.to_hex()
            );
            let ServerMsg::TunnelTerminate {
                session_id,
                close_connection,
                ..
            } = serde_json::from_str(&frame).expect("the frame decodes")
            else {
                panic!("not a terminate: {frame}");
            };
            terminate_quic_session(&mut self.map, &self.tenant, session_id, close_connection);
        }

        /// The reap arm takes the peer while the connection is up, as it would
        /// on the accept loop's report. Nothing on the wire ends the loop while
        /// the connection lives: a stream without its preamble costs only that
        /// stream (#4501).
        fn reap_while_up(&mut self) {
            let peer = self.map.remove(&self.sid).expect("the map holds the peer");
            reap_quic_peer(&self.tenant, self.sid, &peer);
        }

        /// The accept loop's report arrives and the reap arm takes the peer.
        async fn reap(&mut self) {
            let report = tokio::time::timeout(EXIT_WITHIN, self.reaps.recv())
                .await
                .expect("the accept loop reports its end")
                .expect("reap channel open");
            assert_eq!(report.session_id, self.sid);
            let peer = self.map.remove(&self.sid).expect("the map holds the peer");
            reap_quic_peer(&self.tenant, self.sid, &peer);
        }

        /// Bytes still cross the flow both ways, and the connection is up.
        async fn flow_runs(&mut self) {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 4];
            tokio::time::timeout(EXIT_WITHIN, async {
                self.send.write_all(b"more").await.unwrap();
                self.dst.read_exact(&mut buf).await.unwrap();
                self.dst.write_all(b"back").await.unwrap();
                self.recv.read_exact(&mut buf).await.unwrap();
            })
            .await
            .expect("the flow still carries bytes both ways");
            assert!(
                self.conn.close_reason().is_none(),
                "the connection is still up"
            );
        }

        /// The exit's flow ended, and why.
        async fn flow_end_at_exit(&mut self) -> CloseReason {
            tokio::time::timeout(EXIT_WITHIN, async {
                loop {
                    match self.replies.recv().await {
                        Some(ClientMsg::TcpClosed { reason, .. }) => break reason,
                        Some(_) => continue,
                        None => panic!("the acceptor's replies closed without TcpClosed"),
                    }
                }
            })
            .await
            .expect("the exit's flow ends")
        }

        /// The destination's socket closed under it.
        async fn dst_closed(&mut self) {
            use tokio::io::AsyncReadExt;
            let mut buf = [0u8; 16];
            let read = tokio::time::timeout(EXIT_WITHIN, self.dst.read(&mut buf))
                .await
                .expect("the destination's socket closes");
            assert_eq!(read.unwrap_or(0), 0, "the destination reads its end");
        }

        /// The connection closed with the session's end code, a stream opened
        /// before reads closed, the exit's flow ended and the destination's
        /// socket closed.
        async fn closed_by_session_end(&mut self) {
            use crate::tunnel::quic_peer::{SESSION_END_CODE, SESSION_END_REASON};
            use tunnel_core::transport::quic::ConnectionError;
            match tokio::time::timeout(EXIT_WITHIN, self.conn.closed())
                .await
                .expect("the connection closes")
            {
                ConnectionError::ApplicationClosed(close) => {
                    assert_eq!(u64::from(close.error_code), u64::from(SESSION_END_CODE));
                    assert_eq!(&close.reason[..], SESSION_END_REASON);
                }
                other => panic!("expected the session's end code, got {other:?}"),
            }
            let mut buf = [0u8; 16];
            assert!(
                tokio::time::timeout(EXIT_WITHIN, self.recv.read(&mut buf))
                    .await
                    .expect("the stream answers")
                    .is_err(),
                "a stream opened before the end reads closed"
            );
            assert_eq!(self.flow_end_at_exit().await, CloseReason::ServerTerminated);
            self.dst_closed().await;
            assert!(!self.map.contains_key(&self.sid));
        }

        /// What the exit held for the session is gone: the UDP port under its
        /// endpoint binds again, and a relay conn under it dropped.
        async fn released(self) {
            let ExitRig {
                port,
                relay_dropped,
                map,
                ..
            } = self;
            drop(map);
            let freed = tokio::time::timeout(EXIT_WITHIN, async {
                while std::net::UdpSocket::bind(("127.0.0.1", port)).is_err() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await;
            assert!(freed.is_ok(), "the exit's UDP port binds again");
            if let Some(dropped) = relay_dropped {
                assert!(
                    dropped.load(Ordering::SeqCst),
                    "the relay conn under the endpoint dropped"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_terminate_that_asks_to_close_closes_the_connection_and_what_runs_on_it() {
        for reason in ["server_terminated", "client_shutdown"] {
            let mut rig = exit_rig(false).await;
            rig.terminate(reason, Some(true));
            rig.closed_by_session_end().await;
        }
    }

    /// A control connection's end keeps the session in service where R3
    /// parks its peer; with R3 off it ends the session (#4721, `org_map`).
    #[tokio::test(flavor = "multi_thread")]
    async fn terminates_that_do_not_ask_and_a_drop_that_r3_parks_keep_the_connection_open() {
        for reason in ["server_terminated", "client_shutdown"] {
            for field in [None, Some(false)] {
                let mut rig = exit_rig(false).await;
                rig.terminate(reason, field);
                rig.flow_runs().await;
            }
        }
        let mut rig = exit_rig(false).await;
        park_quic_peers(&mut rig.map, &rig.tenant, true).await;
        rig.flow_runs().await;
        rig.map = reclaim_quic_peers(&rig.tenant, true);
        assert!(rig.map.contains_key(&rig.sid), "R3 re-adopts the peer");
        rig.flow_runs().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_terminate_that_asks_to_close_closes_a_peer_r3_kept() {
        let mut rig = exit_rig(false).await;
        park_quic_peers(&mut rig.map, &rig.tenant, true).await;
        rig.map = reclaim_quic_peers(&rig.tenant, true);
        rig.terminate("client_shutdown", Some(true));
        rig.closed_by_session_end().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_terminate_that_asks_to_close_after_one_that_did_not_still_closes() {
        let mut rig = exit_rig(false).await;
        rig.terminate("server_terminated", None);
        rig.flow_runs().await;
        rig.terminate("client_shutdown", Some(true));
        rig.closed_by_session_end().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reap_on_a_live_connection_does_not_close_it() {
        let mut rig = exit_rig(false).await;
        rig.reap_while_up();
        rig.flow_runs().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_terminate_that_asks_to_close_after_a_reap_of_a_live_connection_still_closes() {
        let mut rig = exit_rig(false).await;
        rig.reap_while_up();
        rig.terminate("client_shutdown", Some(true));
        rig.closed_by_session_end().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reap_of_a_connection_that_ended_stops_its_flows() {
        let mut rig = exit_rig(false).await;
        rig.conn.close(0u32.into(), b"done");
        rig.reap().await;
        assert_eq!(rig.flow_end_at_exit().await, CloseReason::ServerTerminated);
        rig.dst_closed().await;
        rig.released().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_end_releases_what_the_exit_held_for_it() {
        for over_relay in [false, true] {
            let mut rig = exit_rig(over_relay).await;
            rig.terminate("client_shutdown", Some(true));
            rig.closed_by_session_end().await;
            rig.released().await;
        }
    }

    /// #2416 — a prompt whose control socket closes before an answer is
    /// withdrawn. The waiting task gets `Cancelled` (nothing goes on the wire),
    /// and dropping the prompt clears the broker's entry and the companion's
    /// `.pending` marker. On 0.4.141 it stood, answerable, beside the redialled
    /// session's own question.
    #[tokio::test]
    async fn a_prompt_whose_socket_closes_is_withdrawn() {
        use crate::consent::{ConsentBroker, Decision, Mode};
        let dir = tempfile::tempdir().unwrap();
        let mode = Mode::Prompt {
            timeout: std::time::Duration::from_secs(300),
        };
        let broker = ConsentBroker::new(mode, dir.path().to_path_buf()).unwrap();
        let hex = "6ad3d602aabbccddeeff0011";
        let prompt = broker.request_with_mode(hex, mode);
        let marker = broker.write_pending(hex, "{}").unwrap();
        assert!(marker.exists());
        let (outbound, rx) = mpsc::channel::<ClientMsg>(1);
        drop(rx); // the connection's loop ended with it
        let decision = await_prompt_or_socket_end(prompt, &outbound, hex).await;
        assert_eq!(decision, Decision::Cancelled);
        assert_eq!(
            consent_reply(decision, true),
            None,
            "nothing goes on the wire"
        );
        assert!(!broker.cancel(hex), "the broker no longer holds the prompt");
        assert!(!marker.exists(), "the companion's marker is gone");
    }

    /// FR-163 P2 — a cancel for a command still waiting on the device's
    /// person withdraws its question: the wait answers `Cancelled`, the
    /// companion's marker goes, and the command is withdrawn, so it never
    /// runs. A name that is no Fleet RPC request's withdraws nothing, and a
    /// remote-control session's question asked under it stands.
    #[tokio::test]
    async fn a_cancel_withdraws_a_command_waiting_on_its_question() {
        use crate::consent::{ConsentBroker, Decision, Mode};
        let dir = tempfile::tempdir().unwrap();
        let mode = Mode::Prompt {
            timeout: std::time::Duration::from_secs(300),
        };
        let broker = ConsentBroker::new(mode, dir.path().to_path_buf()).unwrap();
        let engine = crate::exec::ExecEngine::new();
        let (command, session) = ("6ad3d602aabbccddeeff0021", "6ad3d602aabbccddeeff0022");
        let withdrawal = engine.withdrawable(command);
        let question = broker.request_with_mode(command, mode);
        let marker = broker.write_pending(command, "{}").unwrap();
        let session_question = broker.request_with_mode(session, mode);

        assert_eq!(
            withdraw_exec(&engine, &broker, session),
            (false, false),
            "a session's name is no Fleet RPC request's"
        );
        assert!(broker.is_asking(session), "the session's question stands");

        assert_eq!(withdraw_exec(&engine, &broker, command), (true, true));
        let (outbound, _rx) = mpsc::channel::<ClientMsg>(1);
        let decision = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            await_prompt_or_socket_end(question, &outbound, command),
        )
        .await
        .expect("the withdrawn question answers at once");
        assert_eq!(decision, Decision::Cancelled);
        assert!(!marker.exists(), "the companion's marker is gone");
        assert!(withdrawal.is_withdrawn(), "the command will not run");
        assert!(
            broker.is_asking(session),
            "the session's question still stands"
        );
        drop(session_question);
    }

    /// #2416 — while the socket lives the prompt's own answer stands, and an
    /// answer ready as the socket closes still wins.
    #[tokio::test]
    async fn a_prompt_on_a_live_socket_keeps_its_answer() {
        use crate::consent::Decision;
        let (live, _rx) = mpsc::channel::<ClientMsg>(1);
        assert_eq!(
            await_prompt_or_socket_end(async { Decision::Granted }, &live, "a").await,
            Decision::Granted
        );
        let (closed, rx) = mpsc::channel::<ClientMsg>(1);
        drop(rx);
        assert_eq!(
            await_prompt_or_socket_end(async { Decision::Denied }, &closed, "b").await,
            Decision::Denied
        );
    }

    /// #2416 — a socket that lives never withdraws a standing prompt.
    #[tokio::test(start_paused = true)]
    async fn a_live_socket_leaves_a_standing_prompt_alone() {
        let (live, _rx) = mpsc::channel::<ClientMsg>(1);
        let waited = tokio::time::timeout(
            std::time::Duration::from_secs(600),
            await_prompt_or_socket_end(std::future::pending(), &live, "c"),
        )
        .await;
        assert!(waited.is_err(), "still standing after ten minutes");
    }

    /// #4000 — the `rc:consent` an RC prompt's task sends, as the hub reads it.
    async fn said_to_the_hub(
        hub: &mut mpsc::Receiver<ClientMsg>,
        by: Duration,
    ) -> (bool, Option<String>) {
        match tokio::time::timeout(by, hub.recv()).await {
            Ok(Some(ClientMsg::Consent {
                granted, reason, ..
            })) => (granted, reason),
            Ok(other) => panic!("not an rc:consent: {other:?}"),
            Err(_) => panic!("no rc:consent within {by:?}"),
        }
    }

    /// #4000 — an RC prompt's verdict leaves when its window ends, however long
    /// the surfaces take to go up, so it reaches the hub before the hub's own
    /// timer, which runs `CONSENT_VERDICT_GRACE` past the window it announced.
    /// The surfaces are held to their worst case per OS: the tray's start
    /// (Windows, 3 s), the start and then the road to the tray (a Mac's root
    /// daemon, 4 s), the start and then the notification's session walk, a
    /// root's account lookup and the show (a Linux root daemon, 3 + 1.5 + 1.5 +
    /// 5 = 11 s: `SESSION_WALK_WAIT`, `ACCOUNT_LOOKUP_WAIT`, `SHOW_BUDGET`).
    /// Nothing showed the question, so the verdict says nobody could be asked.
    /// The broker's prompt starts its clock at its first look; this one at its
    /// first poll, on the test's clock.
    ///
    /// Red before #4000: the window started once the surfaces had answered, so a
    /// Linux root daemon's verdict left 11 s past the window, after the hub's
    /// timer, which then answered a bare timeout.
    #[tokio::test(start_paused = true)]
    async fn an_rc_verdict_leaves_at_the_windows_end_whatever_the_surfaces_take() {
        use roomler_ai_remote_control::consent::{CONSENT_VERDICT_GRACE, ConsentDenyReason};
        let window = Duration::from_secs(300);
        let notification = Duration::from_millis(1500 + 1500 + 5000);
        // The hosts whose verdict the hub's timer beat, and the ones whose
        // verdict left later than the window's end.
        let (mut beaten, mut late) = (Vec::new(), Vec::new());
        for (os, held) in [
            ("Windows", COMPANION_START_BUDGET),
            (
                "a Mac's root daemon",
                COMPANION_START_BUDGET + crate::consent_relay::RELAY_WITHIN,
            ),
            ("a Linux root daemon", COMPANION_START_BUDGET + notification),
        ] {
            let id = bson::oid::ObjectId::new();
            let (outbound, mut hub) = mpsc::channel::<ClientMsg>(4);
            let asked = tokio::time::Instant::now();
            tokio::spawn(rc_consent_task(
                async move {
                    tokio::time::sleep(window).await;
                    crate::consent::Decision::Timeout
                },
                async move {
                    tokio::time::sleep(held).await;
                    false
                },
                true,
                ViewerIndicator::disabled(),
                outbound,
                id,
                id.to_hex(),
                None,
                crate::consent::Mode::Prompt { timeout: window },
            ));
            let hubs_timer = window + CONSENT_VERDICT_GRACE;
            let Ok(said) = tokio::time::timeout(hubs_timer, hub.recv()).await else {
                beaten.push(os);
                continue;
            };
            let (granted, reason) = match said {
                Some(ClientMsg::Consent {
                    granted, reason, ..
                }) => (granted, reason),
                other => panic!("{os}: not an rc:consent: {other:?}"),
            };
            assert!(!granted, "{os}");
            assert_eq!(
                reason.as_deref(),
                Some(ConsentDenyReason::NoPromptSurface.wire()),
                "{os}: the surfaces had answered by then"
            );
            let took = asked.elapsed();
            if took >= window + Duration::from_millis(500) {
                late.push((os, took));
            }
        }
        assert!(
            beaten.is_empty(),
            "the hub's timer answered before the agent's verdict for {beaten:?}"
        );
        assert!(
            late.is_empty(),
            "the verdict left after the {window:?} window that runs from the request: {late:?}"
        );
    }

    /// #4000 — surfaces that are still going up when the window ends do not
    /// hold the verdict: it leaves then, and counts the question as shown
    /// (`timeout`, exec's rule), since a surface may yet have shown it.
    #[tokio::test(start_paused = true)]
    async fn surfaces_still_going_up_at_the_windows_end_count_as_shown() {
        use roomler_ai_remote_control::consent::ConsentDenyReason;
        let window = Duration::from_secs(2);
        let id = bson::oid::ObjectId::new();
        let (outbound, mut hub) = mpsc::channel::<ClientMsg>(4);
        let asked = tokio::time::Instant::now();
        tokio::spawn(rc_consent_task(
            async move {
                tokio::time::sleep(window).await;
                crate::consent::Decision::Timeout
            },
            async {
                tokio::time::sleep(Duration::from_secs(11)).await;
                false
            },
            true,
            ViewerIndicator::disabled(),
            outbound,
            id,
            id.to_hex(),
            None,
            crate::consent::Mode::Prompt { timeout: window },
        ));
        let (granted, reason) = said_to_the_hub(&mut hub, window + Duration::from_secs(1)).await;
        assert!(!granted);
        assert_eq!(
            reason.as_deref(),
            Some(ConsentDenyReason::HostTimeout.wire())
        );
        assert!(asked.elapsed() < window + Duration::from_millis(500));
    }

    /// #4000 — an answer given while the surfaces are still going up decides
    /// at once. Every surface answers through the broker's `record_decision`:
    /// the native panel and the notification through the loop's consent arm
    /// (`consent_rx`), the tray and `roomlerd consent` over the LocalAPI
    /// (`consent_decide`, `localapi_state.rs`). The surfaces are held to a
    /// Linux root daemon's worst case, 11 s, and the answer comes at 1 s.
    ///
    /// Red before #4000: the prompt took its first look once the surfaces had
    /// answered, so the answer waited for them.
    #[tokio::test(start_paused = true)]
    async fn an_answer_given_while_the_surfaces_go_up_decides_at_once() {
        for allow in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mode = crate::consent::Mode::Prompt {
                timeout: Duration::from_secs(300),
            };
            let broker =
                crate::consent::ConsentBroker::new(mode, dir.path().to_path_buf()).unwrap();
            let id = bson::oid::ObjectId::new();
            let hex = id.to_hex();
            let (outbound, mut hub) = mpsc::channel::<ClientMsg>(4);
            tokio::spawn(rc_consent_task(
                broker.request_with_mode(&hex, mode),
                async {
                    tokio::time::sleep(Duration::from_secs(11)).await;
                    false
                },
                true,
                ViewerIndicator::disabled(),
                outbound,
                id,
                hex.clone(),
                None,
                mode,
            ));
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(
                broker.record_decision(&hex, allow),
                "the question takes the answer"
            );
            let (granted, reason) = said_to_the_hub(&mut hub, Duration::from_secs(1)).await;
            assert_eq!(granted, allow);
            assert_eq!(reason, None, "an answer carries no reason");
        }
    }

    /// #4000's line for a question whose surfaces were still going up.
    const STILL_GOING_UP: &str = "the surfaces were still going up";
    const DECISION_SENT: &str = "consent decision → sending rc:consent";

    /// #4016 — a question that asked no surface (an auto-grant, its answer
    /// ready at once) logs no "still going up" line, and is granted as before.
    /// The WS loop's own call, read the way the daemon reads it: before the
    /// task that sends the surfaces' verdict has run.
    ///
    /// Red before #4016: every auto-granted session logged that its surfaces
    /// were still going up.
    #[tokio::test]
    async fn an_auto_grant_logs_no_surfaces_going_up_and_is_granted_as_before() {
        use crate::consent::{ConsentBroker, Mode};
        let logs = Logged::start();
        let dir = tempfile::tempdir().unwrap();
        let broker = ConsentBroker::new(Mode::AutoGrant, dir.path().to_path_buf()).unwrap();
        let id = bson::oid::ObjectId::new();
        let hex = id.to_hex();
        let (outbound, mut hub) = mpsc::channel::<ClientMsg>(4);
        let surfaces: Option<RcSurfaces> = None;
        let surfaces_asked = surfaces.is_some();
        let surfaces_up = rc_surfaces_verdict(
            surfaces,
            ViewerIndicator::disabled(),
            broker.clone(),
            hex.clone(),
            outbound.clone(),
        );
        rc_consent_task(
            broker.request_with_mode(&hex, Mode::AutoGrant),
            surfaces_up,
            surfaces_asked,
            ViewerIndicator::disabled(),
            outbound,
            id,
            hex,
            None,
            Mode::AutoGrant,
        )
        .await;
        let (granted, reason) = said_to_the_hub(&mut hub, Duration::from_secs(1)).await;
        assert!(granted, "granted as before");
        assert_eq!(reason, None);
        assert_eq!(
            logs.lines_with(DECISION_SENT).len(),
            1,
            "the task's own lines are read"
        );
        assert!(
            logs.lines_with(STILL_GOING_UP).is_empty(),
            "nothing was going up: {:?}",
            logs.lines_with(STILL_GOING_UP)
        );
    }

    /// #4016 — #4000's line stays where it means something: a question that
    /// asked its surfaces and was decided while they were still going up logs
    /// it once (here an answer at once, the surfaces held 11 s). One whose
    /// surfaces' verdict came first logs none, and keeps what the verdict said:
    /// nothing showed it, so the window's end is `no_prompt_surface`.
    #[tokio::test(start_paused = true)]
    async fn only_a_question_decided_while_its_surfaces_go_up_logs_that_they_were() {
        use crate::consent::{Decision, Mode};
        use roomler_ai_remote_control::consent::ConsentDenyReason;
        let window = Duration::from_secs(2);
        let mode = Mode::Prompt { timeout: window };

        let logs = Logged::start();
        let id = bson::oid::ObjectId::new();
        let (outbound, mut hub) = mpsc::channel::<ClientMsg>(4);
        rc_consent_task(
            async { Decision::Granted },
            async {
                tokio::time::sleep(Duration::from_secs(11)).await;
                false
            },
            true,
            ViewerIndicator::disabled(),
            outbound,
            id,
            id.to_hex(),
            None,
            mode,
        )
        .await;
        let (granted, reason) = said_to_the_hub(&mut hub, Duration::from_secs(1)).await;
        assert!(granted && reason.is_none(), "{granted} {reason:?}");
        let going_up = logs.lines_with(STILL_GOING_UP);
        assert_eq!(going_up.len(), 1, "{going_up:?}");
        assert!(going_up[0].contains(&id.to_hex()), "{going_up:?}");
        drop(logs);

        let logs = Logged::start();
        let id = bson::oid::ObjectId::new();
        let (outbound, mut hub) = mpsc::channel::<ClientMsg>(4);
        rc_consent_task(
            async move {
                tokio::time::sleep(window).await;
                Decision::Timeout
            },
            async { false },
            true,
            ViewerIndicator::disabled(),
            outbound,
            id,
            id.to_hex(),
            None,
            mode,
        )
        .await;
        let (granted, reason) = said_to_the_hub(&mut hub, Duration::from_secs(1)).await;
        assert!(!granted);
        assert_eq!(
            reason.as_deref(),
            Some(ConsentDenyReason::NoPromptSurface.wire()),
            "the verdict that came first is kept"
        );
        assert_eq!(logs.lines_with(DECISION_SENT).len(), 1);
        assert!(
            logs.lines_with(STILL_GOING_UP).is_empty(),
            "{:?}",
            logs.lines_with(STILL_GOING_UP)
        );
    }

    /// #4016 — a question answered while its surfaces were still going up: the
    /// line their late verdict logs says its question had ended, and no line
    /// reads as the give-up of a live one. The 0.4.225 lab's case: the answer
    /// 1.3 s on (`roomlerd consent --approve`), the surfaces' verdict at 5 s
    /// (the notification's give-up). The control: a verdict that comes while
    /// its question still stands logs the plain line, as before.
    ///
    /// Red before #4016: the late verdict logged the plain line, as for a
    /// question still asked.
    #[tokio::test(start_paused = true)]
    async fn a_question_that_ended_before_its_surfaces_says_so_in_their_line() {
        use crate::consent::{ConsentBroker, Mode};
        const PLAIN: &str = "consent prompt surface session=";
        const ENDED: &str = "consent prompt surface, after its question had ended";
        let mode = Mode::Prompt {
            timeout: Duration::from_secs(300),
        };
        for (answer_at, verdict_at, ended) in [
            (Duration::from_millis(1300), Duration::from_secs(5), true),
            (Duration::from_secs(2), Duration::from_secs(1), false),
        ] {
            let logs = Logged::start();
            let dir = tempfile::tempdir().unwrap();
            let broker = ConsentBroker::new(mode, dir.path().to_path_buf()).unwrap();
            let id = bson::oid::ObjectId::new();
            let hex = id.to_hex();
            let (outbound, mut hub) = mpsc::channel::<ClientMsg>(4);
            // Nothing showed it: no panel, and no tray to read the marker.
            let surfaces = RcSurfaces {
                shown: crate::indicator::session_panel::Prompted::plain(false),
                marker: true,
                behind: None,
                mark_up: None,
            };
            let verdict = rc_surfaces_verdict(
                Some(surfaces),
                ViewerIndicator::disabled(),
                broker.clone(),
                hex.clone(),
                outbound.clone(),
            );
            let task = tokio::spawn(rc_consent_task(
                broker.request_with_mode(&hex, mode),
                async move {
                    tokio::time::sleep(verdict_at).await;
                    verdict.await
                },
                true,
                ViewerIndicator::disabled(),
                outbound,
                id,
                hex.clone(),
                None,
                mode,
            ));
            tokio::time::sleep(answer_at).await;
            assert!(
                broker.record_decision(&hex, true),
                "the question takes the answer"
            );
            let (granted, _) = said_to_the_hub(&mut hub, Duration::from_secs(1)).await;
            assert!(granted, "the session is right either way");
            task.await.unwrap();
            // Past the late verdict.
            tokio::time::sleep(Duration::from_secs(10)).await;
            let mine = |needle: &str| -> Vec<String> {
                logs.lines_with(needle)
                    .into_iter()
                    .filter(|l| l.contains(&hex))
                    .collect()
            };
            let (plain, late) = (mine(PLAIN), mine(ENDED));
            if ended {
                assert_eq!(late.len(), 1, "{late:?}");
                assert!(
                    plain.is_empty(),
                    "a line reads as a live question's: {plain:?}"
                );
            } else {
                assert_eq!(plain.len(), 1, "{plain:?}");
                assert!(late.is_empty(), "{late:?}");
            }
        }
    }

    /// #1632 — `Cancelled` is the ONE decision that puts nothing on the wire:
    /// the session was terminated while the prompt stood, so no verdict is
    /// owed. Every other decision still answers, and the FR-27 shape holds —
    /// a timeout is never a bare `granted:false` (that reads as "the user
    /// denied you"); it carries `timeout`, or `no_prompt_surface` when nobody
    /// could have been asked.
    #[test]
    fn a_cancelled_prompt_sends_no_consent_and_the_others_keep_their_reason() {
        use crate::consent::Decision;
        use roomler_ai_remote_control::consent::ConsentDenyReason;

        for have_surface in [true, false] {
            assert_eq!(
                consent_reply(Decision::Cancelled, have_surface),
                None,
                "cancelled (surface={have_surface}): nothing is sent"
            );
            assert_eq!(
                consent_reply(Decision::Granted, have_surface),
                Some(ConsentReply {
                    granted: true,
                    reason: None
                })
            );
            assert_eq!(
                consent_reply(Decision::Denied, have_surface),
                Some(ConsentReply {
                    granted: false,
                    reason: None
                })
            );
        }
        assert_eq!(
            consent_reply(Decision::Timeout, true),
            Some(ConsentReply {
                granted: false,
                reason: Some(ConsentDenyReason::HostTimeout)
            }),
            "an unanswered prompt says so"
        );
        assert_eq!(
            consent_reply(Decision::Timeout, false),
            Some(ConsentReply {
                granted: false,
                reason: Some(ConsentDenyReason::NoPromptSurface)
            }),
            "a prompt nobody could see says THAT, not timeout"
        );
    }

    /// Slowness-cycle treadmill (field winhost-a 2026-08-17): cycling on RTT
    /// degradation is allowed twice; a THIRD young-connection conviction
    /// holds instead — but a connection that ran healthy past the fresh
    /// window re-arms the counter (the 2026-08-15 escape-the-zombie regime
    /// must keep working).
    #[test]
    fn slowness_treadmill_caps_young_reconvictions_and_rearms_on_aged_connections() {
        let young = Duration::from_secs(120);
        let aged = WS_TREADMILL_FRESH_WINDOW + Duration::from_secs(1);
        let mut cycles = 0u32;

        // First two young convictions cycle (the proven-useful regime).
        assert!(!slowness_treadmill_holds(&mut cycles, young));
        assert_eq!(cycles, 1);
        assert!(!slowness_treadmill_holds(&mut cycles, young));
        assert_eq!(cycles, 2);
        // Third young conviction: the fresh connections ALSO went slow —
        // cycling is a treadmill; hold.
        assert!(slowness_treadmill_holds(&mut cycles, young));
        // Further convictions on the same held connection keep holding.
        assert!(slowness_treadmill_holds(&mut cycles, young));

        // A connection that stayed healthy past the window before
        // degrading is a NEW episode: counter re-arms at 1 and the cycle
        // fires again.
        assert!(!slowness_treadmill_holds(&mut cycles, aged));
        assert_eq!(cycles, 1);
        // And the treadmill can re-latch from there.
        assert!(!slowness_treadmill_holds(&mut cycles, young));
        assert!(slowness_treadmill_holds(&mut cycles, young));

        // The outer loop's resets (clean close / netstate Major) restore
        // full cycling credit.
        cycles = 0;
        assert!(!slowness_treadmill_holds(&mut cycles, young));
    }

    /// The keepalive ping payload must round-trip through [`pong_rtt`] as a
    /// near-zero RTT, and foreign pong shapes must abstain rather than
    /// vote — the zombie-slow-WS detector (field winhost-a 2026-08-15) only
    /// ever acts on pongs that echo OUR stamp.
    #[test]
    fn pong_rtt_round_trips_and_rejects_foreign_payloads() {
        let epoch = std::time::Instant::now();
        let p = ping_payload(epoch);
        assert_eq!(p.len(), 8);
        let rtt = pong_rtt(&p, epoch).expect("own stamp decodes");
        assert!(
            rtt < WS_PONG_RTT_DEGRADED,
            "an immediate echo must read healthy, got {rtt:?}"
        );
        assert_eq!(
            pong_rtt(&[], epoch),
            None,
            "empty (unsolicited) pong abstains"
        );
        assert_eq!(
            pong_rtt(&[1, 2, 3], epoch),
            None,
            "short foreign payload abstains"
        );
        // A stamp from 25 s ago reads as a degraded round trip. Use an
        // epoch shifted into the past so "now" is ~30 s along it — a fresh
        // epoch's elapsed() is ~0 and the stale stamp would saturate to 0.
        let old_epoch = std::time::Instant::now()
            .checked_sub(Duration::from_secs(30))
            .expect("30 s before now is representable");
        let stale = ((old_epoch.elapsed().as_millis() as u64) - 25_000)
            .to_be_bytes()
            .to_vec();
        let slow = pong_rtt(&stale, old_epoch).expect("stamped payload decodes");
        assert!(
            slow >= WS_PONG_RTT_DEGRADED,
            "a 25 s echo must read degraded, got {slow:?}"
        );
    }

    #[test]
    fn auth_backoff_ladder_pins_each_step() {
        // Step 1 covers both 0 and 1 because the counter is bumped
        // *before* the lookup; first failure passes 1 in.
        assert_eq!(auth_backoff_for(0), Duration::from_secs(30));
        assert_eq!(auth_backoff_for(1), Duration::from_secs(30));
        assert_eq!(auth_backoff_for(2), Duration::from_secs(60));
        assert_eq!(auth_backoff_for(3), Duration::from_secs(5 * 60));
        assert_eq!(auth_backoff_for(4), Duration::from_secs(60 * 60));
        assert_eq!(auth_backoff_for(99), Duration::from_secs(60 * 60));
    }

    #[test]
    fn auth_backoff_is_monotonic_non_decreasing() {
        // Fleet stability: a regression that swapped two ladder
        // entries (e.g. 5min + 1h) would silently flap agents.
        let mut last = Duration::ZERO;
        for n in 1..=10u32 {
            let d = auth_backoff_for(n);
            assert!(
                d >= last,
                "ladder must be monotonic non-decreasing; failed at n={n}"
            );
            last = d;
        }
    }

    /// W4(d) — the displacement ladder pins each rung, stays monotonic and
    /// PARKS at 15 min: a sustained duel must never re-accelerate, and the
    /// default path never escalates to a process exit at any count.
    #[test]
    fn replaced_ladder_parks_at_fifteen_minutes() {
        assert_eq!(replaced_backoff_for(1), Duration::from_secs(60));
        assert_eq!(replaced_backoff_for(2), Duration::from_secs(60));
        assert_eq!(replaced_backoff_for(3), Duration::from_secs(120));
        assert_eq!(replaced_backoff_for(4), Duration::from_secs(240));
        assert_eq!(replaced_backoff_for(5), Duration::from_secs(480));
        assert_eq!(replaced_backoff_for(6), Duration::from_secs(900));
        assert_eq!(replaced_backoff_for(500), Duration::from_secs(900));
        let mut last = Duration::ZERO;
        for n in 1..=20usize {
            let d = replaced_backoff_for(n);
            assert!(d >= last, "ladder must be monotonic; failed at n={n}");
            last = d;
        }
    }

    // ─── rc.58 regression tests ──────────────────────────────────────────────

    #[test]
    fn ws_connect_timeout_is_long_enough_for_healthy_handshake() {
        // A healthy WSS handshake is <1 s typical; the bound exists
        // to catch hangs, not to clip latency. 30 s gives 30× headroom
        // and matches the field-tested value from the rc.58 fix.
        // A regression dropping this below ~5 s would start clipping
        // legitimate slow handshakes (e.g. cold-cache TLS to a far-
        // geo LB) and produce a fresh round of false-positive ws-
        // connect-timeout warnings.
        assert!(
            WS_CONNECT_TIMEOUT >= Duration::from_secs(10),
            "WS_CONNECT_TIMEOUT must give legitimate handshakes room; \
             current={WS_CONNECT_TIMEOUT:?}"
        );
    }

    #[test]
    fn ws_send_timeout_fits_inside_the_watchdog_budget() {
        // The signaling pump's stall threshold is 90 s (app.rs
        // registration). The worst un-ticked dwell in one select arm was
        // TWO bounded sends back-to-back (heartbeat + first session-stats
        // frame). Since FR-102 P9d a session's stats are `try_send`-queued
        // on the peer's own sender, so the heartbeat arm writes ONE frame
        // (plus a ticked 3 s telemetry budget per peer) and the new
        // carrier-ready arm's worst dwell is that 3 s telemetry budget with
        // no WS write in it at all; 2×WS_SEND_TIMEOUT stays the bound, now
        // with margin. It must leave the watchdog real headroom, or
        // the WINHOST-A 2026-08-15 failure comes back: wedged send →
        // stalled=signaling → exit(2) → full overlay teardown on a mere
        // VPN route capture. The lower bound keeps a slow-but-alive
        // link (a few missed RTOs) from being cycled spuriously.
        assert!(
            WS_SEND_TIMEOUT >= Duration::from_secs(5),
            "WS_SEND_TIMEOUT too aggressive — would cycle slow-but-alive \
             links; current={WS_SEND_TIMEOUT:?}"
        );
        assert!(
            2 * WS_SEND_TIMEOUT <= Duration::from_secs(45),
            "2×WS_SEND_TIMEOUT must stay well inside the 90 s signaling \
             stall budget; current={WS_SEND_TIMEOUT:?}"
        );
    }

    #[test]
    fn error_chain_walks_anyhow_context_layers() {
        // The whole point of this helper is to surface root causes
        // that `Display` hides. Pin the format so a future refactor
        // (e.g. swap colon-join for newline-join) doesn't silently
        // change field log shape that operators grep.
        let inner = std::io::Error::other("ECONNREFUSED");
        let middle = anyhow::Error::new(inner).context("tls handshake");
        let outer = middle.context("ws connect");
        let chain = error_chain(outer.as_ref());
        // Each layer present and ordered outer→inner.
        assert!(
            chain.starts_with("ws connect"),
            "outer must lead the chain; got: {chain}"
        );
        assert!(
            chain.contains("tls handshake"),
            "middle layer missing; got: {chain}"
        );
        assert!(
            chain.contains("ECONNREFUSED"),
            "root cause missing; got: {chain}"
        );
        assert!(
            chain.matches(": ").count() >= 2,
            "expected at least two layer separators; got: {chain}"
        );
    }

    #[test]
    fn error_chain_handles_single_layer_error() {
        // A bare error with no `.source()` chain must round-trip its
        // own message — the helper shouldn't panic or emit empty.
        let bare = std::io::Error::other("simple");
        let chain = error_chain(&bare);
        assert_eq!(chain, "simple");
    }

    /// #3530 — the lab guest's 152 s SIGSTOP. The far end reset the control WS
    /// meanwhile, and the first arm to run at the thaw hit the reset: a read
    /// in one round, the heartbeat's send in the other. The keepalive arm last
    /// ran 160 s before (135 s overdue) and the last frame came 170 s before.
    /// The session ended while the agent did not run, and the reconnect says
    /// so, with the cause.
    #[test]
    fn a_session_reset_during_a_freeze_names_the_pause() {
        use tokio_tungstenite::tungstenite::{self, error::ProtocolError};
        let s = Duration::from_secs;
        let none = RememberedPause::default();
        let reset = tungstenite::Error::Protocol(ProtocolError::ResetWithoutClosingHandshake);
        let e = session_ended("ws read", anyhow::Error::new(reset), s(170), s(160), none);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_some());
        // #3553 — the reset once. tungstenite's `Protocol` prints the error it
        // wraps, so the chain no longer appends that error a second time.
        assert_eq!(
            e.to_string(),
            "ws read: WebSocket protocol error: Connection reset without closing handshake: \
             this agent did not run for ~135 s before it (frozen or suspended)"
        );
        // Wording only: the reconnect still downcasts the error it got.
        assert!(matches!(
            e.downcast_ref::<tungstenite::Error>(),
            Some(tungstenite::Error::Protocol(
                ProtocolError::ResetWithoutClosingHandshake
            ))
        ));
        let pipe = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            .context("ws send");
        let e = session_ended("heartbeat send", pipe, s(170), s(160), none);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_some());
        let line = e.to_string();
        assert!(line.starts_with("heartbeat send: ws send: "), "{line}");
        assert!(line.ends_with("did not run for ~135 s before it (frozen or suspended)"));
    }

    /// #3553 — the #3530 lab's heartbeat line printed its io error twice:
    /// `heartbeat send: ws send: IO error: Broken pipe (os error 32): Broken
    /// pipe (os error 32): this agent did not run for ~145 s before it …`.
    /// tungstenite's `Io` prints the io error it wraps and also returns it from
    /// `source()`. The line names it once, paused or not, and the error is
    /// still the one the reconnect downcasts.
    #[test]
    fn a_session_ended_line_names_its_io_cause_once() {
        use tokio_tungstenite::tungstenite;
        let s = Duration::from_secs;
        let none = RememberedPause::default();
        // EPIPE is 32 on Linux and macOS.
        let io_text = std::io::Error::from_raw_os_error(32).to_string();
        let pipe = || {
            anyhow::Error::new(tungstenite::Error::Io(std::io::Error::from_raw_os_error(
                32,
            )))
            .context("ws send")
        };
        // Paused: the reconnect's `why`.
        let e = session_ended("heartbeat send", pipe(), s(170), s(160), none);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_some());
        let why = e.to_string();
        assert_eq!(
            why,
            format!(
                "heartbeat send: ws send: IO error: {io_text}: this agent did not run for \
                 ~135 s before it (frozen or suspended)"
            )
        );
        assert_eq!(why.matches(io_text.as_str()).count(), 1, "{why}");
        assert!(matches!(
            e.downcast_ref::<tungstenite::Error>(),
            Some(tungstenite::Error::Io(_))
        ));
        // Running: the `cause` of `signaling connect failed; backing off`.
        let e = session_ended("heartbeat send", pipe(), s(20), s(20), none);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_none());
        let cause = error_chain(e.as_ref());
        assert_eq!(
            cause,
            format!("heartbeat send: ws send: IO error: {io_text}")
        );
        #[cfg(unix)]
        assert_eq!(
            cause,
            "heartbeat send: ws send: IO error: Broken pipe (os error 32)"
        );
    }

    /// #3530 — a lab guest thawed from a 152 s SIGSTOP: a read failed 2.6 ms
    /// later and logged "connect failed", with no RX-deadline line before it.
    /// So a frame the far end sent before its close had been read first and
    /// refreshed `last_rx`, and the keepalive arm then ran, late by most of
    /// the freeze, without tripping it, and restarted `skew_mono`. The read
    /// that met the close found no lateness in either. The tick's remembered
    /// pause names it.
    #[test]
    fn a_reset_after_the_thaw_tick_names_the_remembered_pause() {
        use tokio_tungstenite::tungstenite::{self, error::ProtocolError};
        let ms = Duration::from_millis;
        let mut pause = RememberedPause::default();
        pause.tick(Duration::from_secs(145));
        let reset = tungstenite::Error::Protocol(ProtocolError::ResetWithoutClosingHandshake);
        let e = session_ended("ws read", anyhow::Error::new(reset), ms(1), ms(2), pause);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_some());
        let line = e.to_string();
        assert!(
            line.starts_with("ws read: WebSocket protocol error: "),
            "{line}"
        );
        assert!(line.ends_with("did not run for ~145 s before it (frozen or suspended)"));
        assert!(e.downcast_ref::<tungstenite::Error>().is_some());
        // The heartbeat's send, after the same tick, the same way.
        let e = session_ended(
            "heartbeat send",
            anyhow::anyhow!("ws send"),
            ms(1),
            ms(2),
            pause,
        );
        assert!(e.downcast_ref::<AgentDidNotRun>().is_some());
        // The larger lateness wins: a smaller pause kept from an earlier tick
        // does not shorten a freeze the keepalive arm has not run since.
        let s = Duration::from_secs;
        let mut earlier = RememberedPause::default();
        earlier.tick(s(40));
        let e = session_ended("ws read", anyhow::anyhow!("reset"), s(170), s(160), earlier);
        assert!(e.to_string().contains("~135 s"), "{e}");
    }

    /// The same read with no pause remembered: the loop ran, and the line is
    /// today's.
    #[test]
    fn a_reset_with_no_remembered_pause_keeps_its_error() {
        let ms = Duration::from_millis;
        let none = RememberedPause::default();
        let e = session_ended("ws read", anyhow::anyhow!("reset"), ms(1), ms(2), none);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_none());
        assert_eq!(e.to_string(), "ws read");
        assert_eq!(error_chain(e.as_ref()), "ws read: reset");
    }

    /// A tick on time forgets the pause, about 25 s after the thaw's tick,
    /// and an error after it keeps today's line. Only a tick at the floor or
    /// later is kept at all, so a loop held by one wedged send keeps none.
    #[test]
    fn an_on_time_tick_forgets_the_pause() {
        let ms = Duration::from_millis;
        let mut pause = RememberedPause::default();
        pause.tick(Duration::from_secs(145));
        assert_eq!(pause.late(), Duration::from_secs(145));
        pause.tick(ms(3));
        assert_eq!(pause.late(), Duration::ZERO);
        let e = session_ended("ws read", anyhow::anyhow!("reset"), ms(1), ms(2), pause);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_none());
        assert_eq!(e.to_string(), "ws read");
        pause.tick(WS_PAUSE_MIN - ms(1));
        assert_eq!(pause.late(), Duration::ZERO);
        pause.tick(WS_SEND_TIMEOUT);
        assert_eq!(pause.late(), Duration::ZERO);
        pause.tick(WS_PAUSE_MIN);
        assert_eq!(pause.late(), WS_PAUSE_MIN);
    }

    /// Each session starts with no pause remembered, so a reset early in a
    /// new session, after the reconnect, keeps today's line.
    #[test]
    fn a_session_starts_with_no_remembered_pause() {
        let start = RememberedPause::default();
        assert_eq!(start.late(), Duration::ZERO);
        let s = Duration::from_secs;
        let e = session_ended("ws read", anyhow::anyhow!("reset"), s(1), s(1), start);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_none());
    }

    /// A send or read that fails while the loop runs keeps today's error, so
    /// the reconnect still logs "connect failed" with its cause.
    #[test]
    fn a_session_reset_while_running_keeps_its_error() {
        let s = Duration::from_secs;
        let none = RememberedPause::default();
        // The keepalive ran 20 s ago: no lateness at all.
        let e = session_ended("ws read", anyhow::anyhow!("reset"), s(20), s(20), none);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_none());
        assert_eq!(e.to_string(), "ws read");
        assert_eq!(error_chain(e.as_ref()), "ws read: reset");
        // A loop that ran but sat on one send until it wedged (a corp VPN took
        // the route) holds the keepalive back by up to `WS_SEND_TIMEOUT`.
        let held = WS_KEEPALIVE_EVERY + WS_SEND_TIMEOUT;
        let e = session_ended(
            "heartbeat send",
            anyhow::anyhow!("ws send"),
            held,
            held,
            none,
        );
        assert!(e.downcast_ref::<AgentDidNotRun>().is_none());
        // A silence that began long before a pause is not the pause's.
        let e = session_ended("ws read", anyhow::anyhow!("reset"), s(300), s(100), none);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_none());
    }

    /// The floor sits where the RX-deadline line's own does, above a wedged
    /// send, so all three exits name a pause on the same terms.
    #[test]
    fn the_pause_floor_matches_the_rx_deadline_line() {
        assert_eq!(WS_PAUSE_MIN, WS_RX_DEADLINE - WS_QUIET_WHILE_RUNNING);
        assert!(WS_PAUSE_MIN > WS_SEND_TIMEOUT);
        assert!(WS_PAUSE_MIN >= tunnel_core::frozen::LATE_MIN);
        // Right at the floor it names the pause; just under, it does not.
        let s = Duration::from_secs;
        let none = RememberedPause::default();
        let at = WS_KEEPALIVE_EVERY + WS_PAUSE_MIN;
        let e = session_ended("ws read", anyhow::anyhow!("reset"), s(60), at, none);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_some());
        let under = at - Duration::from_millis(1);
        let e = session_ended("ws read", anyhow::anyhow!("reset"), s(60), under, none);
        assert!(e.downcast_ref::<AgentDidNotRun>().is_none());
    }

    // #2815 — the exec prompt said "On behalf of primary": its own copy of
    // the org rule took the loop's label even on the primary enrollment.
    #[test]
    fn prompt_org_names_the_org_never_the_primary_label() {
        // The server's name wins, on the primary as on a secondary.
        assert_eq!(
            prompt_org(true, Some("Grox"), true, "primary").as_deref(),
            Some("Grox")
        );
        assert_eq!(
            prompt_org(true, Some("Grox"), false, "acme").as_deref(),
            Some("Grox")
        );
        // No name from the server: a secondary's label still tells it apart…
        assert_eq!(
            prompt_org(true, None, false, "acme").as_deref(),
            Some("acme")
        );
        // …but the primary's label is the word `primary`, so no line at all.
        assert_eq!(prompt_org(true, None, true, "primary"), None);
        // A blank name is no name.
        assert_eq!(prompt_org(true, Some("  "), true, "primary"), None);
        assert_eq!(
            prompt_org(true, Some(""), false, "acme").as_deref(),
            Some("acme")
        );
    }

    #[test]
    fn prompt_org_is_silent_on_a_single_org_device() {
        // Nothing to tell apart: one org asks every question.
        assert_eq!(prompt_org(false, Some("Grox"), true, "primary"), None);
        assert_eq!(prompt_org(false, None, true, "primary"), None);
    }

    /// FR-22 P5-0 — a tunnel peer whose close takes `takes`, counted at its
    /// start and at its end.
    struct SlowTunnelPeer {
        takes: Duration,
        closes: Arc<TunnelCloses>,
    }

    #[derive(Default)]
    struct TunnelCloses {
        started: std::sync::atomic::AtomicUsize,
        ended: std::sync::atomic::AtomicUsize,
    }

    impl TunnelCloses {
        fn started(&self) -> usize {
            self.started.load(Ordering::SeqCst)
        }
        fn ended(&self) -> usize {
            self.ended.load(Ordering::SeqCst)
        }
    }

    impl TunnelPeerClose for SlowTunnelPeer {
        async fn close(&self) {
            self.closes.started.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.takes).await;
            self.closes.ended.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// `n` tunnel peers whose close takes `takes`, and what their closes did.
    fn slow_tunnel_peers(
        n: usize,
        takes: Duration,
    ) -> (
        HashMap<bson::oid::ObjectId, Arc<SlowTunnelPeer>>,
        Arc<TunnelCloses>,
    ) {
        let closes = Arc::new(TunnelCloses::default());
        let peers = (0..n)
            .map(|_| {
                let peer = SlowTunnelPeer {
                    takes,
                    closes: closes.clone(),
                };
                (bson::oid::ObjectId::new(), Arc::new(peer))
            })
            .collect();
        (peers, closes)
    }

    const TUNNELS_TORN_DOWN: &str = "torn down agent tunnel peers on ws disconnect";
    const CLOSE_OVERRAN: &str = "peer close overran its budget";

    /// A paused clock moves in whole timer ticks: `elapsed` is `want`, give
    /// or take a few of them.
    fn took_about(elapsed: Duration, want: Duration) -> bool {
        elapsed >= want && elapsed < want + Duration::from_millis(20)
    }

    /// FR-22 P5-0 — an exit a dial follows does not wait for its tunnel
    /// peers. Three peers on a path that is gone, each close outlasting its
    /// budget: the caller is not held at all, every close is under way at
    /// once, each overrun says so, and the one line counts them when the
    /// budget they share has run out.
    ///
    /// Red before P5-0: the closes ran one after the other and the caller
    /// waited for each, three budgets (15 s) before the dial could start.
    #[tokio::test(start_paused = true)]
    async fn an_exit_a_dial_follows_does_not_wait_for_its_tunnel_peers() {
        let logs = Logged::start();
        let (mut peers, closes) = slow_tunnel_peers(3, PEER_CLOSE_BUDGET * 4);
        let before = tokio::time::Instant::now();

        close_all_tunnel_peers(&mut peers, ConnExit::NetChangeProbe).await;

        assert_eq!(
            before.elapsed(),
            Duration::ZERO,
            "the caller waited for a close"
        );
        assert!(peers.is_empty(), "the map still holds a peer");
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(closes.started(), 3, "every close is under way, together");
        assert!(
            logs.lines_with(TUNNELS_TORN_DOWN).is_empty(),
            "said before they closed"
        );

        tokio::time::sleep(PEER_CLOSE_BUDGET).await;
        let overran = logs.lines_with(CLOSE_OVERRAN);
        assert_eq!(overran.len(), 3, "{overran:?}");
        let torn_down = logs.lines_with(TUNNELS_TORN_DOWN);
        assert_eq!(torn_down.len(), 1, "{torn_down:?}");
        assert!(
            torn_down[0].contains("count=3") && torn_down[0].contains(r#"exit="netchange_probe""#),
            "{torn_down:?}"
        );
    }

    /// FR-22 P5-0 — "does not wait" is not "does not close". Closes that end
    /// inside their budget all end, together and in the background, with no
    /// overrun line.
    #[tokio::test(start_paused = true)]
    async fn tunnel_peers_left_behind_by_an_exit_still_close() {
        let logs = Logged::start();
        let took = Duration::from_secs(1);
        let (mut peers, closes) = slow_tunnel_peers(3, took);

        close_all_tunnel_peers(&mut peers, ConnExit::ReadError).await;
        assert_eq!(closes.ended(), 0, "a close was waited for");

        tokio::time::sleep(took + Duration::from_millis(1)).await;
        assert_eq!(
            (closes.started(), closes.ended()),
            (3, 3),
            "one close's time, not three"
        );
        assert!(logs.lines_with(CLOSE_OVERRAN).is_empty());
        assert_eq!(logs.lines_with(TUNNELS_TORN_DOWN).len(), 1);
    }

    const TUNNELS_STRANDED: &str =
        "a connection ended without its exit arm; closing the tunnel peers it left";

    /// #4592 — a connection that ends through a `?` runs no exit arm, so the
    /// tunnel peers it held are still in `run`'s map when it returns. The
    /// loop's net closes each of them, says how many it found, and does not
    /// hold the dial that follows.
    ///
    /// Red before #4592: the map was a local of `connect_once`, a `?` dropped
    /// it, and no close ran (dropping a tunnel peer starts none).
    #[tokio::test(start_paused = true)]
    async fn tunnel_peers_a_connection_left_without_its_arm_close_after_it() {
        let logs = Logged::start();
        let took = Duration::from_secs(1);
        let (mut peers, closes) = slow_tunnel_peers(3, took);
        let mut quic = TunnelQuicPeers::new();
        let before = tokio::time::Instant::now();

        close_stranded_tunnel_peers(&mut peers, &mut quic, "tenant").await;

        assert_eq!(
            before.elapsed(),
            Duration::ZERO,
            "the dial that follows was held"
        );
        assert!(peers.is_empty(), "the map still holds a peer");
        let said = logs.lines_with(TUNNELS_STRANDED);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("webrtc=3") && said[0].contains("quic=0"),
            "{said:?}"
        );

        tokio::time::sleep(took + Duration::from_millis(1)).await;
        assert_eq!(
            (closes.started(), closes.ended()),
            (3, 3),
            "a peer was left unclosed"
        );
        let torn_down = logs.lines_with(TUNNELS_TORN_DOWN);
        assert_eq!(torn_down.len(), 1, "{torn_down:?}");
        assert!(
            torn_down[0].contains("count=3") && torn_down[0].contains(r#"exit="connection_ended""#),
            "{torn_down:?}"
        );
    }

    /// #4592 — an exit that ran its arm leaves the net nothing: no line, and
    /// no peer closed a second time.
    #[tokio::test(start_paused = true)]
    async fn tunnel_peers_of_an_exit_that_ran_its_arm_leave_the_net_nothing() {
        let logs = Logged::start();
        let took = Duration::from_millis(10);
        let (mut peers, closes) = slow_tunnel_peers(2, took);
        let mut quic = TunnelQuicPeers::new();

        close_all_tunnel_peers(&mut peers, ConnExit::ReadError).await;
        tokio::time::sleep(took + Duration::from_millis(1)).await;
        close_stranded_tunnel_peers(&mut peers, &mut quic, "tenant").await;
        tokio::time::sleep(took + Duration::from_millis(1)).await;

        assert_eq!(
            (closes.started(), closes.ended()),
            (2, 2),
            "a peer closed twice"
        );
        assert!(logs.lines_with(TUNNELS_STRANDED).is_empty());
        assert_eq!(logs.lines_with(TUNNELS_TORN_DOWN).len(), 1);
    }

    /// FR-22 P5-0 — before a sleep the closes take turns, as they did before
    /// P5-0, and the loop does not wait for them. When this was written, a
    /// close the suspend landed in was cut at its ceiling at the wake, where
    /// the monotonic clock counts the sleep, and in turn kept that to one
    /// peer. Since #4593 such a close goes on at the wake; the order stays.
    ///
    /// Red on P5-0's first cut: all three closes were under way at once.
    #[tokio::test(start_paused = true)]
    async fn a_sleep_closes_its_tunnel_peers_in_turn_and_does_not_wait() {
        let logs = Logged::start();
        let took = Duration::from_secs(1);
        let (mut peers, closes) = slow_tunnel_peers(3, took);
        let before = tokio::time::Instant::now();

        close_all_tunnel_peers(&mut peers, ConnExit::Sleep).await;

        assert_eq!(
            before.elapsed(),
            Duration::ZERO,
            "the caller waited for a close"
        );
        assert!(peers.is_empty(), "the map still holds a peer");
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(
            (closes.started(), closes.ended()),
            (1, 0),
            "one close at a time"
        );
        tokio::time::sleep(took).await;
        assert_eq!(
            (closes.started(), closes.ended()),
            (2, 1),
            "the next starts when one ends"
        );
        tokio::time::sleep(took * 2).await;
        assert_eq!((closes.started(), closes.ended()), (3, 3));
        let torn_down = logs.lines_with(TUNNELS_TORN_DOWN);
        assert_eq!(torn_down.len(), 1, "{torn_down:?}");
        assert!(
            torn_down[0].contains("count=3") && torn_down[0].contains(r#"exit="sleep""#),
            "{torn_down:?}"
        );
    }

    /// FR-22 P5-0 — the closes' tasks carry their loop's span. On a daemon
    /// with several orgs an overrun and the count name their org, as they did
    /// when the loop wrote them itself.
    ///
    /// Red on P5-0's first cut: a spawned task starts with no span.
    #[tokio::test(start_paused = true)]
    async fn a_tunnel_closes_lines_name_their_loops_org() {
        let logs = Logged::start();
        let (mut peers, _closes) = slow_tunnel_peers(1, PEER_CLOSE_BUDGET * 4);
        let org = tracing::info_span!("org", label = %"second");

        tracing::Instrument::instrument(
            close_all_tunnel_peers(&mut peers, ConnExit::ReadError),
            org,
        )
        .await;

        tokio::time::sleep(PEER_CLOSE_BUDGET + Duration::from_millis(1)).await;
        for line in [CLOSE_OVERRAN, TUNNELS_TORN_DOWN] {
            let found = logs.lines_with(line);
            assert_eq!(found.len(), 1, "{line}: {found:?}");
            assert!(found[0].contains("org{label=second}"), "{line}: {found:?}");
        }
    }

    /// FR-22 P5-0 — a shutdown and a goodbye wait, because the process may end
    /// next, and they wait for all the closes together: one close's time, and
    /// one budget at most where every close overruns.
    ///
    /// Red before P5-0: three closes of 1 s held a shutdown for 3 s, and three
    /// that overran held it for three budgets.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_waits_for_its_tunnel_peers_together() {
        for exit in [ConnExit::Shutdown, ConnExit::Goodbye] {
            let took = Duration::from_secs(1);
            let (mut peers, closes) = slow_tunnel_peers(3, took);
            let before = tokio::time::Instant::now();
            close_all_tunnel_peers(&mut peers, exit).await;
            let waited = before.elapsed();
            assert!(took_about(waited, took), "{exit:?}: {waited:?}");
            assert_eq!(
                closes.ended(),
                3,
                "{exit:?}: closed before the process ends"
            );

            let (mut gone, closes) = slow_tunnel_peers(3, PEER_CLOSE_BUDGET * 4);
            let before = tokio::time::Instant::now();
            close_all_tunnel_peers(&mut gone, exit).await;
            let waited = before.elapsed();
            assert!(
                took_about(waited, PEER_CLOSE_BUDGET),
                "{exit:?}: {waited:?}"
            );
            assert_eq!(closes.started(), 3, "{exit:?}");
        }
    }

    /// FR-22 P5-0 — the rule itself, over every exit. Only the two after which
    /// the process may end are waited for, and only the goodbye before a sleep
    /// closes in turn. `tunnel_sweep_at` has no wildcard arm, so a new exit
    /// compiles only once it is placed there, and it is one a dial follows
    /// unless this test is changed on purpose.
    #[test]
    fn each_exit_says_how_its_tunnel_closes_run() {
        for exit in ConnExit::ALL {
            let want = match exit {
                ConnExit::Shutdown | ConnExit::Goodbye => TunnelSweep::Waited,
                ConnExit::Sleep => TunnelSweep::InTurn,
                _ => TunnelSweep::Together,
            };
            assert_eq!(tunnel_sweep_at(exit), want, "{exit:?}");
        }
    }

    /// What the fleet census (`scripts/peer-close-census.cjs`) names by
    /// `name`: the words between quotes on that line, or on the lines of the
    /// block it opens. The census reads the daemon's lines from every upload,
    /// so a message reworded here alone, a field renamed, or an exit moved
    /// into or out of the waits would leave it counting nothing, or counting
    /// on the wrong side. The three tests below hold it to this file.
    fn census_names(name: &str) -> Vec<String> {
        let census = include_str!("../../../scripts/peer-close-census.cjs");
        let start = format!("const {name} = ");
        let mut lines = census
            .lines()
            .skip_while(|line| !line.starts_with(start.as_str()));
        let first = lines
            .next()
            .unwrap_or_else(|| panic!("the census names {name}"));
        let block: Vec<&str> = if first.ends_with('{') {
            lines.take_while(|line| *line != "};").collect()
        } else {
            vec![first]
        };
        block
            .iter()
            .flat_map(|line| line.split('\'').skip(1).step_by(2))
            .map(str::to_string)
            .collect()
    }

    /// The census counts a slow sweep as a wait by design by the `exit` its
    /// line names: the exits whose closes are not sent off together.
    #[test]
    fn the_census_names_the_exits_whose_sweep_waits_by_design() {
        let mut reads = census_names("WAITS_BY_DESIGN");
        reads.sort_unstable();
        let mut waits: Vec<String> = ConnExit::ALL
            .iter()
            .filter(|exit| tunnel_sweep_at(**exit) != TunnelSweep::Together)
            .map(|exit| exit.label().to_string())
            .collect();
        waits.sort_unstable();
        assert_eq!(reads, waits);
        // The net under the exits (#4592) sweeps together, under a word that
        // is no exit's: a slow sweep of its own must not read as a wait.
        assert!(
            !reads.iter().any(|name| name.as_str() == STRANDED_SWEEP),
            "{reads:?}"
        );
    }

    /// The census finds a line by how its message starts. Every line it looks
    /// for starts a message that this file, or the close's own
    /// (`peer_close`), writes outside its tests.
    #[test]
    fn the_census_looks_for_lines_the_daemon_writes() {
        let kinds = census_names("KINDS");
        assert_eq!(kinds.len(), 10, "the census's lines: {kinds:?}");
        let shipped = |source: &'static str| source.split("mod tests {").next().unwrap_or_default();
        let written = [
            shipped(include_str!("signaling.rs")),
            shipped(include_str!("peer_close.rs")),
        ];
        for phrase in &kinds {
            let starts = format!("\"{phrase}");
            assert!(
                written
                    .iter()
                    .any(|source| source.contains(starts.as_str())),
                "no message starts with {phrase:?}"
            );
        }
        for line in [TUNNELS_TORN_DOWN, CLOSE_OVERRAN] {
            assert!(kinds.iter().any(|phrase| phrase.as_str() == line), "{line}");
        }
        // The line of the net (#4592) is longer than the 64 characters a line
        // leaves the server with, so the census knows it by a shorter start.
        assert!(
            kinds
                .iter()
                .any(|phrase| TUNNELS_STRANDED.starts_with(phrase.as_str())),
            "{TUNNELS_STRANDED}"
        );
    }

    /// A sweep that met a slow close writes both of its lines with the reason
    /// and the fields the census reads them by, and the net under the exits
    /// (#4592) writes its line with its two counts.
    #[tokio::test(start_paused = true)]
    async fn the_census_reads_a_sweep_by_the_fields_its_lines_carry() {
        let logs = Logged::start();
        let (mut peers, _closes) = slow_tunnel_peers(1, PEER_CLOSE_BUDGET * 2);
        close_all_tunnel_peers(&mut peers, ConnExit::Shutdown).await;
        let fields = census_names("FIELDS");
        let carries = |line: &str, names: &[&str]| {
            names.iter().all(|name| {
                fields.iter().any(|field| field.as_str() == *name)
                    && line.contains(format!("{name}=").as_str())
            })
        };
        let torn_down = logs.lines_with(TUNNELS_TORN_DOWN);
        assert_eq!(torn_down.len(), 1, "{torn_down:?}");
        assert!(
            carries(&torn_down[0], &["count", "exit", "took_ms"]),
            "{torn_down:?}"
        );
        let overran = logs.lines_with(CLOSE_OVERRAN);
        assert_eq!(overran.len(), 1, "{overran:?}");
        assert!(
            carries(&overran[0], &["session", "why", "budget_ms"]),
            "{overran:?}"
        );
        let why = census_names("SWEEP_WHY");
        assert!(
            overran[0].contains(format!("why=\"{}\"", why[0]).as_str()),
            "{overran:?}"
        );

        let (mut left, _left_closes) = slow_tunnel_peers(1, Duration::from_millis(10));
        let mut quic = TunnelQuicPeers::new();
        close_stranded_tunnel_peers(&mut left, &mut quic, "tenant").await;
        let stranded = logs.lines_with(TUNNELS_STRANDED);
        assert_eq!(stranded.len(), 1, "{stranded:?}");
        assert!(carries(&stranded[0], &["webrtc", "quic"]), "{stranded:?}");
    }

    /// An agent that serves no tunnel: no work, no line and no wait, at any
    /// exit.
    #[tokio::test(start_paused = true)]
    async fn an_exit_with_no_tunnel_peers_does_nothing() {
        let logs = Logged::start();
        let before = tokio::time::Instant::now();
        for exit in ConnExit::ALL {
            let (mut peers, _closes) = slow_tunnel_peers(0, Duration::from_secs(1));
            close_all_tunnel_peers(&mut peers, exit).await;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(took_about(before.elapsed(), Duration::from_millis(1)));
        assert!(logs.lines_with(TUNNELS_TORN_DOWN).is_empty());
    }

    /// FR-165 P0's read (`scripts/netchange-read.cjs`) finds a probe by the
    /// start of its line and joins it to the netstate line of the Major that
    /// started it by its one field, `change`: the summary that Major was
    /// published with, which that line names as `delta.summary`. It pairs a
    /// race with the probe written a moment before the race began. A line
    /// reworded here alone, its field renamed, or a probe that says another
    /// summary would leave that read joining races to nothing, or to another
    /// change.
    #[test]
    fn the_netchange_reader_reads_the_probe_and_its_change() {
        let reader = include_str!("../../../scripts/netchange-read.cjs");
        let named = |name: &str| {
            let start = format!("const {name} = ");
            reader
                .lines()
                .find_map(|line| line.strip_prefix(start.as_str()))
                .and_then(|rest| rest.strip_suffix(';'))
                .unwrap_or_else(|| panic!("the reader names {name}"))
        };
        let probe = named("PROBE_MSG").trim_matches('\'');
        let shipped = include_str!("signaling.rs")
            .split("mod tests {")
            .next()
            .unwrap_or_default();
        // The line, whole, with its one field, written in one place.
        let line = format!("info!(change = %summary, \"{probe}\");");
        assert_eq!(shipped.matches(line.as_str()).count(), 1, "{line}");
        assert_eq!(named("PROBE_FIELDS"), "['change']");
        // The server's filter finds it with its dash matched as `\S+`.
        let kind = reader
            .lines()
            .find_map(|line| line.trim().strip_prefix("['probe', '^"))
            .and_then(|rest| rest.strip_suffix("'],"))
            .expect("the reader has the kind probe");
        let (before, after) = kind
            .split_once("\\\\S+")
            .unwrap_or_else(|| panic!("{kind:?} matches the dash as \\S+"));
        let dash = probe
            .strip_prefix(before)
            .and_then(|rest| rest.strip_suffix(after))
            .unwrap_or_else(|| panic!("{kind:?} finds {probe:?}"));
        assert!(
            !dash.is_empty() && !dash.contains(char::is_whitespace),
            "{dash:?}"
        );
        // `change` is the summary of the Major that was published.
        assert!(shipped.contains("summary = next_major_netchange(&mut net_rx) =>"));
        assert!(
            shipped.contains(
                "Ok(d) if d.material && d.severity == Severity::Major => return d.summary,"
            )
        );
        // The race starts in the probe's own arm, after its line: one call.
        assert_eq!(shipped.matches("ctx.handover.probe(").count(), 1);
        let arm = &shipped[shipped.find(line.as_str()).unwrap_or_default()..];
        let race = arm
            .find("ctx.handover.probe(")
            .expect("a race after the line");
        let next_arm = arm
            .find("offer = ctx.handover.offered()")
            .expect("the arm after the probe's");
        assert!(race < next_arm, "the race starts in the probe's arm");
    }

    // ─── #4719: every way out of R3's stash ends the peer ───────────────

    /// #4719 — R3's stash ([`TUNNEL_QUIC_SURVIVAL`]): every way a peer leaves
    /// it, but a reclaim that re-adopts it, ends the peer
    /// ([`crate::tunnel::quic_peer::AgentQuicPeer::end`]). A cell reads the end
    /// on the peer's own link, which only an end stops
    /// ([`crate::tunnel::quic_peer::SessionLink::ended`]). The stash is the
    /// process's, so each cell parks for a tenant of its own.
    mod r3_stash {
        use super::*;
        use crate::tunnel::quic_peer::{AgentQuicPeer, SessionLink};
        use bson::oid::ObjectId;

        /// The sessions the stash holds for `tenant`, or `None` when it holds
        /// no slot for it.
        fn stashed(tenant: &str) -> Option<Vec<ObjectId>> {
            TUNNEL_QUIC_SURVIVAL
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(tenant)
                .map(|slot| slot.keys().copied().collect())
        }

        /// The peer the stash holds for `tenant`'s session `sid`.
        fn stashed_peer(tenant: &str, sid: ObjectId) -> Option<Arc<AgentQuicPeer>> {
            TUNNEL_QUIC_SURVIVAL
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(tenant)
                .and_then(|slot| slot.get(&sid))
                .cloned()
        }

        /// A peer on loopback for a session of its own, and its link.
        fn peer_and_link(
            reap_tx: &crate::tunnel::reap::ReapSender,
        ) -> (ObjectId, Arc<AgentQuicPeer>, SessionLink) {
            let sid = ObjectId::new();
            let peer = quic_peer_for(sid, reap_tx);
            let link = peer.link();
            (sid, peer, link)
        }

        /// What the stash still holds for `tenant` ends with the cell.
        fn end_stashed(tenant: &str) {
            for peer in reclaim_quic_peers(tenant, true).into_values() {
                peer.end();
            }
        }

        /// Parked past the cap: the stash keeps the cap's worth, and each peer
        /// it does not keep is ended.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_peer_evicted_past_the_cap_is_ended() {
            let tenant = ObjectId::new().to_hex();
            let (reap_tx, _reap_rx) = mpsc::channel(8);
            let mut map = TunnelQuicPeers::new();
            let mut links = HashMap::new();
            for _ in 0..TUNNEL_QUIC_SURVIVAL_CAP + 2 {
                let (sid, peer, link) = peer_and_link(&reap_tx);
                map.insert(sid, peer);
                links.insert(sid, link);
            }
            park_quic_peers(&mut map, &tenant, true).await;
            let kept = stashed(&tenant).expect("the stash holds the tenant's slot");
            assert_eq!(kept.len(), TUNNEL_QUIC_SURVIVAL_CAP, "the cap holds");
            let evicted: Vec<&ObjectId> = links.keys().filter(|s| !kept.contains(s)).collect();
            assert_eq!(evicted.len(), 2, "two went past the cap");
            for sid in evicted {
                assert!(links[sid].ended(), "a peer evicted past the cap is ended");
            }
            for sid in &kept {
                assert!(!links[sid].ended(), "a peer the stash keeps is not");
            }
            end_stashed(&tenant);
        }

        /// Two parks with no reclaim between them, each with a peer for the
        /// same session: the stash holds one peer a session, and the one a
        /// park displaced is ended.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_peer_a_park_displaces_for_its_own_session_is_ended() {
            let tenant = ObjectId::new().to_hex();
            let (reap_tx, _reap_rx) = mpsc::channel(8);
            let (sid, first, first_link) = peer_and_link(&reap_tx);
            park_quic_peers(&mut HashMap::from([(sid, first)]), &tenant, true).await;
            let second = quic_peer_for(sid, &reap_tx);
            let second_link = second.link();
            park_quic_peers(&mut HashMap::from([(sid, second)]), &tenant, true).await;
            assert!(
                first_link.ended(),
                "the peer a park displaced for its own session is ended"
            );
            assert!(!second_link.ended(), "the one the stash holds now is not");
            end_stashed(&tenant);
        }

        /// The same peer parked twice stays the one the stash holds for its
        /// session: it does not leave the stash, and it is not ended.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_peer_parked_again_is_not_ended() {
            let tenant = ObjectId::new().to_hex();
            let (reap_tx, _reap_rx) = mpsc::channel(8);
            let (sid, peer, link) = peer_and_link(&reap_tx);
            park_quic_peers(
                &mut HashMap::from([(sid, Arc::clone(&peer))]),
                &tenant,
                true,
            )
            .await;
            park_quic_peers(&mut HashMap::from([(sid, peer)]), &tenant, true).await;
            assert!(!link.ended(), "a peer parked again is not ended");
            assert_eq!(
                stashed(&tenant),
                Some(vec![sid]),
                "and the stash still holds it"
            );
            end_stashed(&tenant);
        }

        /// A reclaim that reads R3's switch off re-adopts nothing, and what the
        /// stash held for the tenant leaves it ended.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_reclaim_that_reads_r3_off_ends_what_the_stash_held() {
            let tenant = ObjectId::new().to_hex();
            let (reap_tx, _reap_rx) = mpsc::channel(8);
            let (sid, peer, link) = peer_and_link(&reap_tx);
            park_quic_peers(&mut HashMap::from([(sid, peer)]), &tenant, true).await;
            assert!(
                reclaim_quic_peers(&tenant, false).is_empty(),
                "with R3 off nothing is re-adopted"
            );
            assert!(
                link.ended(),
                "a peer the stash held is ended at a reclaim that reads R3 off"
            );
            assert_eq!(
                stashed(&tenant),
                None,
                "and the stash keeps nothing for the tenant"
            );
        }

        /// A device that never turns R3 on: its park puts nothing in the
        /// stash, and its reclaim and the end of its org's loop find nothing
        /// there and say nothing of R3.
        #[tokio::test]
        async fn with_r3_never_on_the_stash_holds_and_ends_nothing() {
            let logs = Logged::start();
            let tenant = ObjectId::new().to_hex();
            let (reap_tx, _reap_rx) = mpsc::channel(8);
            let sid = ObjectId::new();
            let mut peers = HashMap::from([(sid, quic_peer_for(sid, &reap_tx))]);
            park_quic_peers(&mut peers, &tenant, false).await;
            assert_eq!(stashed(&tenant), None, "nothing is parked");
            assert!(
                reclaim_quic_peers(&tenant, false).is_empty(),
                "nothing is reclaimed"
            );
            drop(EndParkedQuicPeers(tenant));
            let said = logs.lines_with("R3:");
            assert!(said.is_empty(), "nothing of R3 is said: {said:?}");
        }

        /// A parked peer whose accept loop ended is not re-adopted at the
        /// reclaim, and it leaves the stash ended: one whose client closed the
        /// connection, and one whose accept loop the cell stops by hand.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_parked_peer_whose_accept_loop_ended_leaves_the_stash_ended() {
            for client_closed in [true, false] {
                let mut rig = exit_rig(false).await;
                let link = rig.map[&rig.sid].link();
                park_quic_peers(&mut rig.map, &rig.tenant, true).await;
                let parked = stashed_peer(&rig.tenant, rig.sid).expect("the stash holds the peer");
                if client_closed {
                    rig.conn.close(0u32.into(), b"done");
                } else {
                    parked.close();
                }
                tokio::time::timeout(EXIT_WITHIN, async {
                    while !parked.accept_ended() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .expect("its accept loop ends");
                drop(parked);
                rig.map = reclaim_quic_peers(&rig.tenant, true);
                assert!(
                    rig.map.is_empty(),
                    "a peer whose accept loop ended is not re-adopted"
                );
                assert!(
                    link.ended(),
                    "it leaves the stash ended (client closed: {client_closed})"
                );
                if !client_closed {
                    rig.closed_by_session_end().await;
                }
            }
        }

        /// An org loop that ends: no connection of it comes back for what its
        /// tenant parked. This loop's stop is given before it starts, so it
        /// ends at its first look and dials nothing.
        #[test]
        fn an_org_loop_that_ends_ends_what_its_tenant_parked() {
            let probe = crate::encode::caps::loop_fixture();
            probe.block_on(async {
                let dir = tempfile::tempdir().unwrap();
                let mut cfg = crate::config::test_fixture();
                cfg.tenant_id = ObjectId::new().to_hex();
                let tenant = cfg.tenant_id.clone();
                let (reap_tx, _reap_rx) = mpsc::channel(8);
                let (sid, peer, link) = peer_and_link(&reap_tx);
                park_quic_peers(&mut HashMap::from([(sid, peer)]), &tenant, true).await;
                assert_eq!(stashed(&tenant), Some(vec![sid]), "parked for the tenant");
                let (_stop, stopped) = tokio::sync::watch::channel(true);
                let (view_tx, _view) = tokio::sync::watch::channel(OverlayView::default());
                let ended = tokio::time::timeout(
                    EXIT_WITHIN,
                    crate::signaling::run(
                        OrgCtx::secondary("r3", crate::token_slot::TokenSlot::new("tok")),
                        crate::delegate::Delegation::Off,
                        cfg,
                        crate::encode::EncoderPreference::Software,
                        stopped,
                        Arc::new(AtomicBool::new(false)),
                        view_tx,
                        Default::default(),
                        crate::consent::ConsentBroker::new(
                            crate::consent::Mode::AutoGrant,
                            dir.path().join("consent"),
                        )
                        .unwrap(),
                        crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
                        crate::remote_config::RemoteConfigServices::new(
                            dir.path().join("config.toml"),
                            Arc::new(tokio::sync::Mutex::new(())),
                            false,
                            false,
                        ),
                        crate::rc_sessions::RcSessionRegistry::new(),
                    ),
                )
                .await;
                assert!(
                    matches!(ended, Ok(Ok(()))),
                    "the loop ends at its first look: {ended:?}"
                );
                assert!(
                    link.ended(),
                    "an org loop that ends ends what its tenant parked"
                );
                assert_eq!(
                    stashed(&tenant),
                    None,
                    "and the stash keeps nothing for the tenant"
                );
            });
        }
    }

    // ─── #4721: every way out of the org loop's map ends the peer ───────

    /// #4721 — the org loop's map of QUIC tunnel peers (`tunnel_quic_peers`,
    /// owned by `run`): every way a peer leaves it ends the peer
    /// ([`crate::tunnel::quic_peer::AgentQuicPeer::end`]). A cell reads the end
    /// on the peer's own link, which only an end stops
    /// ([`crate::tunnel::quic_peer::SessionLink::ended`]).
    mod org_map {
        use super::*;
        use crate::tunnel::quic_peer::{AgentQuicPeer, SessionLink};
        use bson::oid::ObjectId;

        /// This file's code above its tests, without whitespace.
        fn code() -> String {
            include_str!("signaling.rs")
                .split("\nmod tests {")
                .next()
                .unwrap()
                .split_whitespace()
                .collect()
        }

        /// `n` peers on loopback, each for a session of its own, held as the
        /// org loop holds them, and their links.
        fn held_peers(
            n: usize,
            reap_tx: &crate::tunnel::reap::ReapSender,
        ) -> (TunnelQuicPeers, Vec<SessionLink>) {
            let mut map = TunnelQuicPeers::new();
            let mut links = Vec::new();
            for _ in 0..n {
                let sid = ObjectId::new();
                let peer = quic_peer_for(sid, reap_tx);
                links.push(peer.link());
                map.insert(sid, peer);
            }
            (map, links)
        }

        /// A peer for `sid` on loopback, as the ready of `flavour` builds it:
        /// on a socket of its own, over a relay conn, or over DERP's conn.
        async fn peer_of(
            flavour: &str,
            sid: ObjectId,
            reap_tx: &crate::tunnel::reap::ReapSender,
        ) -> Arc<AgentQuicPeer> {
            if flavour == "direct" {
                return quic_peer_for(sid, reap_tx);
            }
            let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let conn: Arc<dyn relay::RelayConn> = Arc::new(relay::UdpRelayConn(sock));
            let peer = if flavour == "relay" {
                AgentQuicPeer::setup_over_relay(sid, "tok".into(), conn, reap_tx.clone())
            } else {
                AgentQuicPeer::setup_over_derp(
                    sid,
                    "tok".into(),
                    conn,
                    "00".repeat(32),
                    reap_tx.clone(),
                )
            };
            Arc::new(peer.expect("a peer on loopback"))
        }

        /// A shutdown, a goodbye and a key rotation each take the peers out
        /// of the map with its sweep ([`close_all_tunnel_quic_peers`]), and
        /// the sweep ends every peer it takes.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_shutdown_a_goodbye_and_a_key_rotation_end_every_peer() {
            let code = code();
            for (exit, teardown, until) in [
                (
                    "a shutdown",
                    "peers.end_connection(ConnExit::Shutdown).await;",
                    "returnOk(());",
                ),
                (
                    "a goodbye",
                    "peers.end_connection(ConnExit::Goodbye).await;",
                    "returnErr(end_on_goodbye(ws,reason,message).await);",
                ),
                (
                    "a key rotation",
                    "peers.end_connection(ConnExit::KeyRotated).await;",
                    "returnErr(end_on_key_rotation(ws,secret_base64,key_epoch).await);",
                ),
            ] {
                let arm = code
                    .split(teardown)
                    .nth(1)
                    .unwrap_or_else(|| panic!("{exit}: its teardown"))
                    .split(until)
                    .next()
                    .unwrap();
                assert!(
                    arm.contains("close_all_tunnel_quic_peers(tunnel_quic_peers).await;"),
                    "{exit} sweeps the map"
                );
            }
            let (reap_tx, _reap_rx) = mpsc::channel(8);
            let (mut map, links) = held_peers(3, &reap_tx);
            close_all_tunnel_quic_peers(&mut map).await;
            assert!(map.is_empty(), "the sweep takes every peer");
            for link in &links {
                assert!(link.ended(), "a peer the sweep takes is ended");
            }
        }

        /// A control connection's end with R3's switch off, its default (a
        /// transient exit, a sleep, a hand-over, and a connection that ended
        /// without its exit arm, each through the park): the peer leaves the
        /// map ended, R3's stash keeps nothing, and the session in service
        /// ends as a terminate that asks to close ends it.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_control_connection_end_with_r3_off_ends_its_peers() {
            let mut rig = exit_rig(false).await;
            let link = rig.map[&rig.sid].link();
            park_quic_peers(&mut rig.map, &rig.tenant, false).await;
            assert!(rig.map.is_empty(), "the park takes every peer");
            assert!(link.ended(), "a peer the park takes with R3 off is ended");
            assert!(
                TUNNEL_QUIC_SURVIVAL
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&rig.tenant)
                    .is_none(),
                "R3's stash keeps nothing"
            );
            rig.closed_by_session_end().await;
        }

        /// A new ready for a session the map holds, on each flavour: the map
        /// holds one peer a session, and the one the new peer displaced is
        /// ended. Each flavour's ready and the R3 reclaim put their peers in
        /// the map this way ([`hold_tunnel_quic_peer`]), and nothing else puts
        /// one there.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_peer_a_new_ready_displaces_is_ended_on_each_flavour() {
            let code = code();
            assert_eq!(
                code.matches("hold_tunnel_quic_peer(tunnel_quic_peers,")
                    .count(),
                4,
                "three readies and the reclaim hold their peers"
            );
            for put in ["tunnel_quic_peers.insert(", "tunnel_quic_peers.extend("] {
                assert!(
                    !code.contains(put),
                    "nothing else puts a peer in the map: {put}"
                );
            }
            let (reap_tx, _reap_rx) = mpsc::channel(8);
            for flavour in ["direct", "relay", "quic-derp-v1"] {
                let sid = ObjectId::new();
                let mut map = TunnelQuicPeers::new();
                let first = peer_of(flavour, sid, &reap_tx).await;
                let first_link = first.link();
                hold_tunnel_quic_peer(&mut map, sid, first);
                let second = peer_of(flavour, sid, &reap_tx).await;
                let second_link = second.link();
                hold_tunnel_quic_peer(&mut map, sid, second);
                assert!(
                    first_link.ended(),
                    "{flavour}: the peer a new ready displaced is ended"
                );
                assert!(!second_link.ended(), "{flavour}: the one held now is not");
                close_all_tunnel_quic_peers(&mut map).await;
            }
        }

        /// The same peer held again stays the one the map holds for its
        /// session, and it is not ended.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_peer_held_again_is_not_ended() {
            let (reap_tx, _reap_rx) = mpsc::channel(8);
            let sid = ObjectId::new();
            let peer = quic_peer_for(sid, &reap_tx);
            let link = peer.link();
            let mut map = TunnelQuicPeers::new();
            hold_tunnel_quic_peer(&mut map, sid, Arc::clone(&peer));
            hold_tunnel_quic_peer(&mut map, sid, peer);
            assert!(!link.ended(), "a peer held again is not ended");
            assert_eq!(map.len(), 1, "and the map still holds it");
            close_all_tunnel_quic_peers(&mut map).await;
        }

        /// A reaped session that both data planes' maps held: the reap takes
        /// it out of both and hands back the WebRTC peer, and the QUIC peer
        /// held beside it is ended.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_reaped_session_both_maps_held_ends_its_quic_peer() {
            let (reap_tx, _reap_rx) = mpsc::channel(8);
            let sid = ObjectId::new();
            let offerer = tunnel_core::transport::webrtc_dc::TunnelPeer::new_with(
                vec![],
                Gather::LoopbackOnly,
            )
            .await
            .unwrap();
            let offer = offerer.create_offer().await.unwrap();
            let (outbound_tx, _outbound_rx) = mpsc::channel(64);
            let (webrtc, _answer) = crate::tunnel::peer::AgentTunnelPeer::accept_offer(
                sid,
                &offer.sdp,
                vec![],
                outbound_tx,
                reap_tx.clone(),
                Gather::LoopbackOnly,
            )
            .await
            .unwrap();
            let quic = quic_peer_for(sid, &reap_tx);
            let link = quic.link();
            let mut tunnel_peers = HashMap::from([(sid, Arc::new(webrtc))]);
            let mut quic_peers = TunnelQuicPeers::from([(sid, quic)]);
            let held = take_reaped_tunnel_peer(sid, &mut tunnel_peers, &mut quic_peers)
                .expect("the held session is taken");
            assert_eq!(
                held.transport(),
                "webrtc-dc",
                "the WebRTC peer is handed back"
            );
            assert!(
                tunnel_peers.is_empty() && quic_peers.is_empty(),
                "taken out of both maps"
            );
            let ended = link.ended();
            if let ReapedTunnelPeer::WebRtc(peer) = held {
                peer.close().await;
            }
            offerer.close().await;
            assert!(ended, "the QUIC peer held beside it is ended");
        }
    }

    /// FR-158 P3a — the exit's kept table in the org loop: the seam a test's
    /// daemon takes its switch through, the park arms, and the answers to a
    /// claim. The table itself is `crate::tunnel::kept`'s.
    mod tunnel_keep {
        use super::*;
        use bson::oid::ObjectId;

        /// This file's code above its tests, without whitespace.
        fn code() -> String {
            include_str!("signaling.rs")
                .split("\nmod tests {")
                .next()
                .unwrap()
                .split_whitespace()
                .collect()
        }

        /// A connection's table with the switch on and a 60 s window.
        fn keeping_table(reap_tx: &crate::tunnel::reap::ReapSender) -> KeptQuicPeers {
            let mut kept = KeptQuicPeers::new(reap_tx.clone());
            kept.begin_connection(true);
            kept.set_window(60);
            kept
        }

        /// FR-158 P3a — every `OrgCtx` a daemon builds leaves `tunnel_keep`
        /// unset, so each connection reads the switch from the environment;
        /// only a test's `with_tunnel_keep` sets it, and no daemon code calls
        /// that.
        #[test]
        fn production_never_sets_tunnel_keep() {
            let slot = || crate::token_slot::TokenSlot::new("t");
            let renewal = crate::token_renewal::Settings::default;
            for (what, ctx) in [
                ("primary", OrgCtx::primary(slot())),
                (
                    "primary, renewal, unenrolled",
                    OrgCtx::primary(slot()).with_renewal(renewal()).unenrolled(),
                ),
                ("secondary", OrgCtx::secondary("acme", slot())),
                (
                    "secondary, renewal",
                    OrgCtx::secondary("acme", slot()).with_renewal(renewal()),
                ),
            ] {
                assert_eq!(ctx.tunnel_keep, None, "{what}");
                assert_eq!(ctx.clone().tunnel_keep, None, "{what}, cloned");
            }
            let test_daemon = OrgCtx::primary(slot()).with_tunnel_keep(true);
            assert_eq!(test_daemon.tunnel_keep, Some(true));
            assert_eq!(
                test_daemon
                    .with_rc_gather(Gather::LoopbackOnly)
                    .with_renewal(renewal())
                    .tunnel_keep,
                Some(true),
                "the other builders leave a test's choice alone"
            );
            let code = code();
            assert!(
                code.contains("ctx.tunnel_keep.unwrap_or_else(tunnel_sessions_survive_enabled)"),
                "a connection reads the seam, else the switch"
            );
            for (file, src) in [
                ("app.rs", include_str!("app.rs")),
                ("unenrolled.rs", include_str!("unenrolled.rs")),
                ("signaling.rs", code.as_str()),
            ] {
                assert!(!src.contains(".with_tunnel_keep("), "{file} sets the seam");
            }
        }

        /// FR-158 P3a — each of the sixteen arms that park the QUIC peers names
        /// its exit, which decides what the table keeps: a park with no exit
        /// would read as none.
        #[test]
        fn every_park_names_its_exit() {
            let code = code();
            let named = code
                .matches(
                    "park_survived_quic_peers(tunnel_quic_peers,kept_quic_peers,&cfg.tenant_id,ConnExit::",
                )
                .count();
            assert_eq!(named, 16, "the sixteen park arms each name their exit");
            assert_eq!(
                code.matches("park_survived_quic_peers(").count(),
                named + 1,
                "and nothing else parks (the one more is the definition)"
            );
        }

        /// FR-158 P3a — `rc:tunnel.resumed` for a session the exit no longer
        /// holds is answered with `rc:tunnel.terminate`. With the switch off
        /// the frame is not the connection's to answer.
        #[tokio::test]
        async fn a_resumed_answer_for_a_session_no_longer_held_is_answered_with_terminate() {
            let (reap_tx, _reap_rx) = mpsc::channel(8);
            let mut map = TunnelQuicPeers::new();
            let sid = ObjectId::new();
            let mut kept = keeping_table(&reap_tx);
            let answer = answer_tunnel_resumed(&mut kept, &mut map, sid, true);
            assert!(
                matches!(
                    answer,
                    Some(ClientMsg::TunnelTerminate {
                        session_id,
                        reason: CloseReason::IoError,
                    }) if session_id == sid
                ),
                "{answer:?}"
            );
            let mut off = KeptQuicPeers::new(reap_tx.clone());
            off.begin_connection(false);
            assert!(
                answer_tunnel_resumed(&mut off, &mut map, sid, true).is_none(),
                "the switch off: not answered"
            );
        }

        /// FR-163 P2 — a session that goes on (a repeated answer here: the
        /// session is live and the table holds no claim for it) is answered,
        /// by a device whose switch is on, with the flows it carries as the
        /// session's exit and that are not ended, never its origin's flows;
        /// with the switch off, or with no flow, it is answered with nothing,
        /// as before.
        #[tokio::test]
        async fn a_resumed_session_that_goes_on_is_answered_with_its_exit_flows() {
            use roomler_ai_remote_control::signaling::TunnelFlowReport;
            use tunnel_core::live_flows::{FlowSide, live_flows};

            let (reap_tx, _reap_rx) = mpsc::channel(8);
            let sid = ObjectId::new();
            let peer = quic_peer_for(sid, &reap_tx);
            let mut map = TunnelQuicPeers::from([(sid, Arc::clone(&peer))]);
            let mut kept = keeping_table(&reap_tx);
            assert!(
                answer_tunnel_resumed(&mut kept, &mut map, sid, true).is_none(),
                "no flow: nothing to name"
            );

            let _db = exit_flow(sid, 4, ProtocolKind::Tcp, "db", 5432);
            let _dns = exit_flow(sid, 2, ProtocolKind::Udp, "dns", 53);
            let ended = exit_flow(sid, 3, ProtocolKind::Tcp, "gone", 1);
            ended.end().end();
            let _origin =
                live_flows().register(sid, 5, FlowSide::Origin, ProtocolKind::Tcp, "o", 1);
            let report = |words: Option<ClientMsg>| match words {
                Some(ClientMsg::TunnelFlows { session_id, flows }) if session_id == sid => {
                    Some(flows)
                }
                Some(other) => panic!("not the session's flows: {other:?}"),
                None => None,
            };
            assert_eq!(
                report(answer_tunnel_resumed(&mut kept, &mut map, sid, true)),
                Some(vec![
                    TunnelFlowReport {
                        flow_id: 2,
                        proto: ProtocolKind::Udp,
                        dst_host: "dns".into(),
                        dst_port: 53,
                    },
                    TunnelFlowReport {
                        flow_id: 4,
                        proto: ProtocolKind::Tcp,
                        dst_host: "db".into(),
                        dst_port: 5432,
                    },
                ])
            );
            assert_eq!(
                report(answer_tunnel_resumed(&mut kept, &mut map, sid, false)),
                None,
                "the switch off: nothing named"
            );
            peer.end();
        }

        /// FR-158 P3a — a refused claim, `rc:tunnel.terminate` asking to close
        /// the connection, ends the claimed session and its deadline. A
        /// terminate for a claimed session that does not ask so ends it too:
        /// every way out of the table ends the peer.
        #[tokio::test]
        async fn a_refused_exit_claim_ends_the_peer_and_its_deadline() {
            for close_connection in [true, false] {
                let (reap_tx, _reap_rx) = mpsc::channel(8);
                let tenant = format!("fr158-refused-{close_connection}");
                let sid = ObjectId::new();
                let peer = quic_peer_for(sid, &reap_tx);
                let link = peer.link();
                let mut map = TunnelQuicPeers::from([(sid, Arc::clone(&peer))]);
                let mut kept = keeping_table(&reap_tx);
                assert!(
                    kept.detach(&mut map, Some(ConnExit::ReadError)),
                    "kept at a read error"
                );
                assert_eq!(kept.begin_connection(true), vec![sid], "claimed");
                for (sid, adopted) in kept.adopt() {
                    hold_tunnel_quic_peer(&mut map, sid, adopted);
                }
                assert!(kept.is_claimed(sid), "the claim waits for its answer");

                terminate_tunnel_quic_session(&mut map, &mut kept, &tenant, sid, close_connection);

                assert!(link.ended(), "close_connection {close_connection}: ended");
                assert!(
                    !map.contains_key(&sid),
                    "close_connection {close_connection}"
                );
                assert!(
                    !kept.is_claimed(sid) && !kept.is_kept(sid) && kept.deadline(sid).is_none(),
                    "close_connection {close_connection}: its deadline went with it"
                );
            }
        }
    }
}

/// #3857 — FR-93 P6f's notification for an RC prompt, off the WS loop, with
/// logind stood in for the session walk
/// (`crate::companion::session_walk_stand_in`). The loop and the consent task
/// are modelled as they run: the loop handles one frame before it reads the
/// next, and for an RC prompt the companion cannot show it calls
/// [`notification_for_rc`] as the RC path does; the consent task waits on
/// [`notification_shown`]. Everything below them is the daemon's own. Each
/// test runs on a two-worker runtime, the daemon's shape, and is read from
/// the test's own thread (#3836's shape).
#[cfg(all(test, target_os = "linux", feature = "portal-capture"))]
mod notification_off_the_loop_tests {
    use super::{ClientMsg, notification_for_rc, notification_shown};
    use crate::companion::SESSION_WALK_WAIT;
    use crate::companion::session_walk_stand_in::{Held, OpenedAtTheEnd, StandIn, ana, asking};
    use crate::indicator::{PromptView, ViewerIndicator};
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

    /// What an answer may take past the walk's wait on a busy runner.
    const SLACK: Duration = Duration::from_secs(1);
    /// What anything that answers may take on a busy runner.
    const RUNS_WITHIN: Duration = Duration::from_secs(10);
    /// How late "at once" may be on a busy runner: #3836's bar.
    const AT_ONCE: Duration = Duration::from_millis(500);

    /// A runtime like the daemon's: more than one worker, timers and I/O.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime")
    }

    /// An indicator with notification prompts. The channels it answers on
    /// stay open with it.
    struct Indicator {
        ind: ViewerIndicator,
        _answers: mpsc::Receiver<(String, bool)>,
        _disconnects: mpsc::Receiver<crate::rc_sessions::KillOrder>,
    }

    fn indicator() -> Indicator {
        let (kill_tx, disconnects) = mpsc::channel(1);
        let (consent_tx, answers) = mpsc::channel(4);
        Indicator {
            ind: ViewerIndicator::new(
                kill_tx,
                crate::rc_sessions::RcSessionRegistry::new(),
                consent_tx,
            )
            .expect("an indicator"),
            _answers: answers,
            _disconnects: disconnects,
        }
    }

    /// An RC prompt's question, open for 30 s.
    fn view(session_hex: &str) -> PromptView {
        PromptView {
            session_hex: session_hex.into(),
            title: "Remote control request".into(),
            lead: "Alice is requesting to control this device.".into(),
            detail: String::new(),
            permissions: "VIEW|INPUT".into(),
            org: String::new(),
            expires_at: Instant::now() + Duration::from_secs(30),
        }
    }

    /// Waits until a show has reached logind.
    fn walk_began(held: &Held) {
        let asked = Instant::now();
        while held.began() == 0 {
            assert!(asked.elapsed() < RUNS_WITHIN, "no show reached logind");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// #3857 — while logind holds the notification's session walk, the WS
    /// loop handles its next frame at once: it starts the notification and
    /// does not wait for it. The consent task hears within the walk's wait
    /// that it did not come up.
    ///
    /// Red before #3857: the loop waited for the show, and the show for
    /// logind, so no frame was read while logind held the walk.
    #[test]
    fn the_loop_handles_its_next_frame_while_logind_holds_the_notification() {
        let rt = runtime();
        let held = Held::default();
        let _opened = OpenedAtTheEnd(held.clone());
        let stood = StandIn::held(&held, ana());
        let at_screen = indicator();
        let ind = at_screen.ind.clone();
        let (frames, mut frames_rx) = mpsc::channel::<Option<u32>>(4);
        let (handled_tx, handled) = std::sync::mpsc::channel::<(u32, Instant)>();
        let (verdict_tx, verdict) = std::sync::mpsc::channel::<(bool, Duration)>();
        rt.spawn(asking(stood, async move {
            // The WS loop, as far as it goes here: a frame is handled before
            // the next one is read. `None` is an RC request whose prompt the
            // companion cannot show.
            while let Some(frame) = frames_rx.recv().await {
                let Some(n) = frame else {
                    let asked = Instant::now();
                    let notifying = notification_for_rc(&ind, false, true, view("a1")).await;
                    // The consent task.
                    let (ind, verdict_tx) = (ind.clone(), verdict_tx.clone());
                    tokio::spawn(async move {
                        let (outbound, inbox) = mpsc::channel::<ClientMsg>(1);
                        let shown = notification_shown(notifying, &ind, "a1", &outbound).await;
                        drop(inbox);
                        let _ = verdict_tx.send((shown, asked.elapsed()));
                    });
                    continue;
                };
                let _ = handled_tx.send((n, Instant::now()));
            }
        }));
        frames.blocking_send(None).expect("the loop reads frames");
        walk_began(&held);
        let sent = Instant::now();
        frames
            .blocking_send(Some(7))
            .expect("the loop reads frames");
        let (n, at) = handled
            .recv_timeout(SESSION_WALK_WAIT + SLACK)
            .expect("a frame sent while logind holds the notification is handled");
        assert_eq!(n, 7);
        assert!(
            at.duration_since(sent) < AT_ONCE,
            "the frame waited {:?} behind the notification",
            at.duration_since(sent)
        );
        let (shown, waited) = verdict
            .recv_timeout(SESSION_WALK_WAIT + SLACK)
            .expect("the consent task hears within the walk's wait");
        assert!(
            !shown,
            "a notification that did not come up is never reported up"
        );
        assert!(
            waited >= SESSION_WALK_WAIT,
            "the verdict came in {waited:?}, before the walk's wait"
        );
    }

    /// #3857 — a request that ends while its notification is on its way up
    /// (a `Terminate`, which takes the session's prompts down from the loop:
    /// `hide_prompt`) drops the show. Once logind answers, no session helper
    /// is started for it and nothing is put on the screen, and the consent
    /// task hears once that it did not come up, and why.
    ///
    /// Red before #3857: the show went on to start the session helper for a
    /// question that was over.
    #[test]
    fn a_request_that_ends_while_its_notification_comes_up_drops_it() {
        let rt = runtime();
        let held = Held::default();
        let _opened = OpenedAtTheEnd(held.clone());
        let stood = StandIn::held(&held, ana());
        let at_screen = indicator();
        let ind = at_screen.ind.clone();
        let (verdict_tx, verdict) = std::sync::mpsc::channel::<Result<(), String>>();
        rt.spawn(asking(stood, async move {
            let Some(notifying) = notification_for_rc(&ind, false, true, view("b2")).await else {
                return;
            };
            let _ = verdict_tx.send(notifying.outcome().await);
        }));
        walk_began(&held);
        // The `Terminate`: the loop takes the session's prompts down.
        at_screen.ind.hide_prompt("b2");
        held.open();
        let outcome = verdict
            .recv_timeout(SESSION_WALK_WAIT + SLACK)
            .expect("the show answers once its walk does");
        let why = outcome.expect_err("a question that ended is never reported up");
        assert!(
            why.contains("ended"),
            "the reason says its question ended: {why}"
        );
        assert!(
            !at_screen.ind.notification_is_up("b2"),
            "nothing is left on the screen"
        );
        assert!(
            verdict.recv_timeout(Duration::from_millis(200)).is_err(),
            "one verdict, delivered once"
        );
    }

    /// #3857 — when the prompt's control socket closes while its notification
    /// is on its way up (the viewer gone, #2416), the consent task stops
    /// waiting at once and takes the show down, and its late verdict reaches
    /// no one: nothing is put up once logind answers.
    ///
    /// Red before #3857: the consent task waited out the show, for as long
    /// as logind held it.
    #[test]
    fn a_socket_that_closes_while_the_notification_comes_up_drops_it() {
        let rt = runtime();
        let held = Held::default();
        let _opened = OpenedAtTheEnd(held.clone());
        let stood = StandIn::held(&held, ana());
        let at_screen = indicator();
        let ind = at_screen.ind.clone();
        let (outbound, inbox) = mpsc::channel::<ClientMsg>(1);
        let (verdict_tx, verdict) = std::sync::mpsc::channel::<(bool, Instant)>();
        rt.spawn(asking(stood, async move {
            let notifying = notification_for_rc(&ind, false, true, view("c3")).await;
            let shown = notification_shown(notifying, &ind, "c3", &outbound).await;
            let _ = verdict_tx.send((shown, Instant::now()));
        }));
        walk_began(&held);
        let closed = Instant::now();
        // The connection's loop is gone, and its receiver with it.
        drop(inbox);
        let (shown, at) = verdict
            .recv_timeout(SESSION_WALK_WAIT + SLACK)
            .expect("the consent task hears that its socket closed");
        assert!(!shown, "a question nobody can answer is never reported up");
        assert!(
            at.duration_since(closed) < AT_ONCE,
            "the consent task waited {:?} after its socket closed",
            at.duration_since(closed)
        );
        held.open();
        // The show's own end, once logind answers.
        std::thread::sleep(AT_ONCE);
        assert!(
            !at_screen.ind.notification_is_up("c3"),
            "nothing comes up for it"
        );
    }

    /// #3857 — prompts asking again and again while logind holds the walk
    /// hold no async worker, and one walk between them: on a two-worker
    /// runtime a 10 ms timer wakes on time (#3836's measure).
    ///
    /// Red before #3857: every show walked on a blocking thread of its own,
    /// for as long as logind held it.
    #[test]
    fn prompts_while_logind_holds_the_walk_delay_no_timer_and_share_one_walk() {
        let rt = runtime();
        let held = Held::default();
        let _opened = OpenedAtTheEnd(held.clone());
        let stood = StandIn::held(&held, ana());
        let at_screen = indicator();
        // More prompts than the runtime has workers.
        for i in 0..4u32 {
            let ind = at_screen.ind.clone();
            rt.spawn(asking(stood.clone(), async move {
                for k in 0..1_000u32 {
                    let hex = format!("d{i}{k:04}");
                    let notifying = notification_for_rc(&ind, false, true, view(&hex)).await;
                    let (outbound, _inbox) = mpsc::channel::<ClientMsg>(1);
                    let _ = notification_shown(notifying, &ind, &hex, &outbound).await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }));
        }
        walk_began(&held);
        let (tx, rx) = std::sync::mpsc::channel();
        rt.spawn(async move {
            let tick = Duration::from_millis(10);
            let mut worst = Duration::ZERO;
            for _ in 0..100 {
                let asked = tokio::time::Instant::now();
                tokio::time::sleep(tick).await;
                worst = worst.max(asked.elapsed().saturating_sub(tick));
            }
            let _ = tx.send(worst);
        });
        let worst = rx
            .recv_timeout(RUNS_WITHIN)
            .expect("a 10 ms timer kept waking while logind held the walk");
        assert!(
            worst < AT_ONCE,
            "a 10 ms timer woke {worst:?} late while logind held the walk"
        );
        assert_eq!(
            held.began(),
            1,
            "one walk in flight, however many prompts asked"
        );
    }

    /// The control: FR-93 P6f's place in FR-27's order stays. A companion
    /// that is up with its marker to read asks for no notification; without
    /// either, one is started, and it finds what logind says, as before.
    #[test]
    fn a_notification_is_asked_for_only_where_the_companion_cannot_show_the_question() {
        let rt = runtime();
        let stood = StandIn::new(|_, _| {
            Err("no active graphical session — nobody is at this machine's screen".into())
        });
        let at_screen = indicator();
        let outcome = |companion_up: bool, marker: bool| {
            let ind = at_screen.ind.clone();
            rt.block_on(asking(stood.clone(), async move {
                match notification_for_rc(&ind, companion_up, marker, view("e5")).await {
                    None => None,
                    Some(notifying) => Some(notifying.outcome().await),
                }
            }))
        };
        assert_eq!(outcome(true, true), None, "the companion shows it");
        assert_eq!(
            outcome(false, true),
            Some(Err("no graphical session".to_string())),
            "no companion up: a notification, and nobody is at the screen"
        );
        assert_eq!(
            outcome(true, false),
            Some(Err("no graphical session".to_string())),
            "no marker for the companion to read: a notification"
        );
    }
}

/// #3982 — what an exec command's caller reads when the person at the device
/// did not approve it ([`exec_refusal`]), and when it reads what the
/// question's surfaces came to ([`shown_by_now`]).
#[cfg(test)]
mod exec_answer_tests {
    use super::{Shown, exec_refusal, shown_by_now};
    use crate::consent::{Decision, NoSurface};

    /// The verdict is read when the window ends, never waited for. One that
    /// came says what it says, #4140 the cause with it. One not known yet, or
    /// one nothing will send (an auto-granted command; a task that ended
    /// without one), reads as a surface, so the words stay "did not approve
    /// the command".
    #[test]
    fn a_verdict_not_known_by_the_windows_end_keeps_todays_words() {
        for sent in [
            Shown::No(NoSurface::NothingUp),
            Shown::No(NoSurface::RoadClosed),
            Shown::Yes,
        ] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            tx.send(sent).unwrap();
            assert_eq!(shown_by_now(rx), sent, "a verdict that came");
        }
        let (_tx, rx) = tokio::sync::oneshot::channel::<Shown>();
        assert_eq!(shown_by_now(rx), Shown::Yes, "not known yet");
        let (tx, rx) = tokio::sync::oneshot::channel::<Shown>();
        drop(tx);
        assert_eq!(shown_by_now(rx), Shown::Yes, "nothing will say");
    }

    /// A window that ran out with no surface to show the question says that
    /// nobody could be asked, in SSH's words naming the execution policy, and
    /// #4140 for the cause the device found: nothing up keeps #3982's words,
    /// and a Mac's closed road to the app says so. One a surface showed is
    /// the person's timeout, as before. An answer, and a question withdrawn,
    /// read as they always did, surface or not.
    ///
    /// Red before #3982: every refusal read "did not approve the command".
    #[test]
    fn only_a_window_no_surface_showed_says_nobody_could_be_asked() {
        assert_eq!(
            exec_refusal(Decision::Timeout, Shown::No(NoSurface::NothingUp)),
            "nobody could be asked at this device — it has no prompt surface (no one at its screen and the Roomler desktop app is not running); answer with `roomlerd consent` there, start the desktop app, or set this device's execution policy to auto"
        );
        assert_eq!(
            exec_refusal(Decision::Timeout, Shown::No(NoSurface::RoadClosed)),
            "nobody could be asked at this device — the question could not reach the Roomler desktop app there (the app gets this device's questions through a part of Roomler in the person's session, and that part is not running or did not answer); answer with `roomlerd consent` there, or set this device's execution policy to auto"
        );
        assert_eq!(
            exec_refusal(Decision::Timeout, Shown::Yes),
            "the operator at this device did not approve the command (Timeout)"
        );
        for shown in [
            Shown::Yes,
            Shown::No(NoSurface::NothingUp),
            Shown::No(NoSurface::RoadClosed),
        ] {
            assert_eq!(
                exec_refusal(Decision::Denied, shown),
                "the operator at this device did not approve the command (Denied)",
                "denied ({shown:?})"
            );
            assert_eq!(
                exec_refusal(Decision::Cancelled, shown),
                "the operator at this device did not approve the command (Cancelled)",
                "withdrawn ({shown:?})"
            );
        }
    }

    /// #4164 — a window that ran out while a consent panel busy with another
    /// question kept the command's question from the person says that the
    /// device's consent panel was showing another question, naming the
    /// execution policy. The verdict carries it to the window's end. An
    /// answer, and a question withdrawn, read as they always did.
    ///
    /// Red before #4164: a busy panel read "no one at its screen and the
    /// Roomler desktop app is not running".
    #[test]
    fn a_window_a_busy_panel_kept_from_the_person_says_the_panel_was_busy() {
        let busy = Shown::No(NoSurface::PanelBusy);
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(busy).unwrap();
        assert_eq!(shown_by_now(rx), busy, "a verdict that came");
        assert_eq!(
            exec_refusal(Decision::Timeout, busy),
            "nobody could be asked at this device — its consent panel was showing another question, and nothing else there could show this one; answer with `roomlerd consent` there, ask again once the panel is free, or set this device's execution policy to auto"
        );
        assert_eq!(
            exec_refusal(Decision::Denied, busy),
            "the operator at this device did not approve the command (Denied)"
        );
        assert_eq!(
            exec_refusal(Decision::Cancelled, busy),
            "the operator at this device did not approve the command (Cancelled)"
        );
    }
}

/// #3992 — the hello and the heartbeat announce one snapshot: the words
/// [`Announcer::now`] reads, in the caps [`Announcer::caps`] builds. A word the
/// worker says after the hello wakes the loop: the hello subscribes before it
/// reads. Each test holds the probe's lock
/// ([`crate::encode::caps::loop_fixture`]), so the answer's generation cannot
/// move between two reads.
#[cfg(test)]
mod announce_tests {
    use super::Announcer;
    use crate::delegate::{DelegateHost, PersonFloor};
    use crate::macos_supervisor::{Action, WordConfig};
    use roomler_ai_remote_control::models::{
        AgentCaps, FeaturePolicy, GuiWorkerBrief, SessionPolicy, VideoCell,
    };
    use std::time::Duration;

    /// A primary org's loop. No SYSTEM service is anchored for this id. Its
    /// process says no screen-worker word, as every process off macOS.
    fn primary() -> Announcer<'static> {
        Announcer {
            agent_id: "000000000000000000003992",
            ssh_enabled: false,
            multi_org_tun: false,
            is_primary: true,
            survive: false,
            tunnel_resume: false,
            handover: false,
            gui_worker: None,
        }
    }

    /// FR-157 P1 — the primary loop of a Mac's one-row daemon, as
    /// `connect_once` builds it there: it says the screen-worker word.
    fn mac_daemon() -> Announcer<'static> {
        Announcer {
            gui_worker: crate::macos_supervisor::word_without_host(true, None, true),
            ..primary()
        }
    }

    /// FR-157 P1 — a one-row Mac's root daemon, with the supervisor on.
    fn one_row_host() -> DelegateHost {
        let host = DelegateHost::new();
        host.set_word_config(WordConfig {
            is_root: true,
            supervise: true,
            one_row: true,
        });
        host
    }

    /// FR-157 P1 — the word some caps carry, as `(state, reason, one_row)`.
    fn said(caps: &AgentCaps) -> Option<(&str, Option<&str>, bool)> {
        caps.gui_worker
            .as_ref()
            .map(|w| (w.state.as_str(), w.reason.as_deref(), w.one_row))
    }

    /// A daemon whose worker has announced this permission pair.
    fn worker_said(permissions: &[&str], has_input: bool) -> DelegateHost {
        let host = DelegateHost::new();
        let _frames = host.attach_for_test();
        host.hold_worker_caps_for_test(AgentCaps {
            permissions: Some(permissions.iter().map(|w| w.to_string()).collect()),
            has_input_permission: has_input,
            ..Default::default()
        });
        host
    }

    /// Every feature off: stricter than any device's floor.
    fn all_off() -> SessionPolicy {
        SessionPolicy {
            clipboard: FeaturePolicy::Off,
            files: FeaturePolicy::Off,
            audio: FeaturePolicy::Off,
        }
    }

    /// The caps of a worker that holds the screen and not input.
    fn screen_only() -> AgentCaps {
        AgentCaps {
            permissions: Some(vec!["screen-capture".into()]),
            ..Default::default()
        }
    }

    /// The loop's wake for the worker's news fires, within 5 s.
    async fn woken(news: &mut Option<tokio::sync::watch::Receiver<u64>>) {
        tokio::time::timeout(Duration::from_secs(5), super::next_worker_news(news))
            .await
            .expect("the loop is woken")
            .expect("the host lives");
    }

    /// T1 — a worker that holds neither permission: the hello says `[]`, as
    /// the issue's Mac measured, never the root daemon's `no-gui-session`.
    #[test]
    fn the_hello_carries_a_worker_that_holds_neither_permission() {
        let _probe = crate::encode::caps::loop_fixture();
        let host = worker_said(&[], false);
        let hello = primary().hello(Some(&host)).caps;
        assert_eq!(hello.permissions, Some(Vec::new()));
        assert!(!hello.has_input_permission);
    }

    /// T2 — a worker that holds both: exactly its words, and input.
    #[test]
    fn the_hello_carries_a_worker_that_holds_both_permissions() {
        let _probe = crate::encode::caps::loop_fixture();
        let host = worker_said(&["screen-capture", "input"], true);
        let hello = primary().hello(Some(&host)).caps;
        assert_eq!(
            hello.permissions,
            Some(vec!["screen-capture".to_string(), "input".to_string()])
        );
        assert!(hello.has_input_permission);
    }

    /// T3 — a loop that holds no host says our own pair.
    #[test]
    fn with_no_worker_the_hello_carries_our_own_permissions() {
        let _probe = crate::encode::caps::loop_fixture();
        let own = crate::encode::caps::answer_now();
        let hello = primary().hello(None);
        assert_eq!(hello.last.words().permissions, None, "nothing to override");
        assert_eq!(hello.caps.permissions, own.permissions);
        assert_eq!(hello.caps.has_input_permission, own.has_input_permission);
    }

    /// T4 — and so does one whose worker is attached but has sent no caps.
    #[test]
    fn with_a_worker_that_has_said_nothing_the_hello_carries_our_own_permissions() {
        let _probe = crate::encode::caps::loop_fixture();
        let own = crate::encode::caps::answer_now();
        let host = DelegateHost::new();
        let _frames = host.attach_for_test();
        let hello = primary().hello(Some(&host));
        assert_eq!(hello.last.words().permissions, None, "nothing to override");
        assert_eq!(hello.caps.permissions, own.permissions);
        assert_eq!(hello.caps.has_input_permission, own.has_input_permission);
    }

    /// T5 — one row, the person's floor stricter than the device's: the hello
    /// carries the stricter of the two, feature by feature, as the `Request`
    /// arm enforces it. Worked out here from the two inputs, not taken from a
    /// beat, which builds its caps the same way.
    #[test]
    fn on_one_row_the_hello_carries_the_stricter_of_the_persons_floor_and_the_devices() {
        let _probe = crate::encode::caps::loop_fixture();
        let device = crate::session_policy::device_policy();
        let person = SessionPolicy {
            clipboard: FeaturePolicy::Off,
            files: FeaturePolicy::Ask,
            audio: FeaturePolicy::On,
        };
        let host = worker_said(&[], false);
        host.set_one_row();
        host.note_person_floor_for_test(PersonFloor {
            auto_grant_session: false,
            session_policy: person,
        });
        let stricter = SessionPolicy {
            clipboard: device.clipboard.stricter(person.clipboard),
            files: device.files.stricter(person.files),
            audio: device.audio.stricter(person.audio),
        };
        assert_eq!(stricter.clipboard, FeaturePolicy::Off, "the person's off");
        let hello = primary().hello(Some(&host));
        assert_eq!(hello.caps.session_policy, Some(stricter));
        assert_eq!(
            hello.last.words().session_policy,
            Some(stricter),
            "and what the hello announced"
        );
    }

    /// T6 — with no person's floor, the device's own, as before: no host, a
    /// one-row host whose worker sent none, and a host off one row, which
    /// ignores one.
    #[test]
    fn with_no_persons_floor_the_hello_carries_the_devices_policy() {
        let _probe = crate::encode::caps::loop_fixture();
        let device = crate::session_policy::caps_policy();
        let no_host = primary().hello(None).caps;
        assert_eq!(no_host.session_policy, device);

        let one_row = worker_said(&[], false);
        one_row.set_one_row();
        let quiet = primary().hello(Some(&one_row)).caps;
        assert_eq!(quiet.session_policy, device);

        let two_rows = worker_said(&[], false);
        two_rows.note_person_floor_for_test(PersonFloor {
            auto_grant_session: false,
            session_policy: all_off(),
        });
        let ignored = primary().hello(Some(&two_rows)).caps;
        assert_eq!(ignored.session_policy, device);
    }

    /// T7 — after a hello that carried the worker's words, a beat with nothing
    /// new carries no caps. What the loop compares with starts as the hello's:
    /// only [`Announcer::hello`] makes it.
    #[test]
    fn a_beat_after_a_hello_with_the_workers_words_carries_none() {
        let _probe = crate::encode::caps::loop_fixture();
        let host = worker_said(&[], false);
        let announcer = primary();
        let mut last = announcer.hello(Some(&host)).last;
        assert!(announcer.beat(&mut last, Some(&host)).is_none());
    }

    /// T8 — a worker that announces after the hello: the next beat carries its
    /// words, and the one after it nothing.
    #[test]
    fn a_worker_that_announces_after_the_hello_is_news_once() {
        let _probe = crate::encode::caps::loop_fixture();
        let host = DelegateHost::new();
        let _frames = host.attach_for_test();
        let announcer = primary();
        let mut last = announcer.hello(Some(&host)).last;
        assert!(
            announcer.beat(&mut last, Some(&host)).is_none(),
            "nothing yet"
        );
        host.hold_worker_caps_for_test(AgentCaps {
            permissions: Some(vec!["screen-capture".into()]),
            ..Default::default()
        });
        let beat = announcer
            .beat(&mut last, Some(&host))
            .expect("the worker's words are news");
        assert_eq!(beat.permissions, Some(vec!["screen-capture".to_string()]));
        assert!(!beat.has_input_permission);
        assert!(announcer.beat(&mut last, Some(&host)).is_none(), "once");
    }

    /// T9 — what the daemon holds of its worker's caps is the worker's words
    /// alone (the filter, `delegate::worker_words`): a worker's codecs,
    /// encoders and cells never reach the row; ours do, the half that answers
    /// `rc:session.request` (the P2b-3 lesson).
    #[test]
    fn the_held_worker_words_bring_no_codecs_encoders_or_cells() {
        let _probe = crate::encode::caps::loop_fixture();
        let own = crate::encode::caps::answer_now();
        let host = DelegateHost::new();
        let _frames = host.attach_for_test();
        host.hold_worker_caps_for_test(AgentCaps {
            codecs: vec!["av1".into(), "vp9".into()],
            hw_encoders: vec!["a worker's encoder".into()],
            video_cells: vec![VideoCell {
                codec: "av1".into(),
                backend: "videotoolbox".into(),
                chroma: vec!["yuv444".into()],
                hw: true,
            }],
            permissions: Some(vec!["screen-capture".into(), "input".into()]),
            has_input_permission: true,
            ..Default::default()
        });
        let hello = primary().hello(Some(&host)).caps;
        assert_eq!(hello.codecs, own.codecs);
        assert_eq!(hello.hw_encoders, own.hw_encoders);
        assert_eq!(hello.video_cells, own.video_cells);
        assert_eq!(
            hello.permissions,
            Some(vec!["screen-capture".to_string(), "input".to_string()]),
            "while its permissions do"
        );
    }

    /// T9' — the builder ([`Announcer::caps`]) keeps our codecs, encoders and
    /// cells whatever words it is given: here a worker's, taken from caps that
    /// name others and never filtered, so the builder alone stands between
    /// them and the row. The worker's own words are written in.
    #[test]
    fn the_builder_keeps_our_codecs_encoders_and_cells() {
        let _probe = crate::encode::caps::loop_fixture();
        let own = crate::encode::caps::answer_now();
        let worker = AgentCaps {
            codecs: vec!["a worker's codec".into()],
            hw_encoders: vec!["a worker's encoder".into()],
            video_cells: vec![VideoCell {
                codec: "a worker's codec".into(),
                backend: "a worker's backend".into(),
                chroma: vec!["yuv444".into()],
                hw: true,
            }],
            permissions: Some(vec!["screen-capture".into(), "input".into()]),
            has_input_permission: true,
            apps: vec!["status".into()],
            audio: vec!["opus".into()],
            ..Default::default()
        };
        let announcer = primary();
        let mut words = announcer.now(None);
        words.permissions = Some((
            worker.permissions.clone().unwrap_or_default(),
            worker.has_input_permission,
        ));
        words.record = worker.record.clone();
        words.apps = Some(worker.apps.clone());
        words.audio = Some(crate::encode::caps::AudioWords::of(&worker));
        let caps = announcer.caps(&words);
        assert_eq!(caps.codecs, own.codecs);
        assert_eq!(caps.hw_encoders, own.hw_encoders);
        assert_eq!(caps.video_cells, own.video_cells);
        assert_eq!(caps.permissions, worker.permissions, "the worker's words");
        assert!(caps.has_input_permission);
        assert_eq!(caps.apps, worker.apps);
        assert_eq!(caps.audio, worker.audio);
    }

    /// W5 — a word the worker says between the hello's subscription and its
    /// read: the hello carries it, and the beat its wake brings carries
    /// nothing. With the read taken before the subscription, the hello missed
    /// the word and nothing woke the loop: the row waited for the next beat.
    #[tokio::test]
    async fn a_word_said_while_the_hello_is_made_is_in_the_hello() {
        let _probe = crate::encode::caps::loop_fixture();
        let host = DelegateHost::new();
        let _frames = host.attach_for_test();
        let announcer = primary();
        let mut hello = announcer.hello_with(Some(&host), || {
            host.hold_worker_caps_for_test(screen_only())
        });
        assert_eq!(
            hello.last.words().permissions,
            Some((vec!["screen-capture".to_string()], false)),
            "the hello carries the word"
        );
        assert_eq!(
            hello.caps.permissions,
            Some(vec!["screen-capture".to_string()])
        );
        woken(&mut hello.worker_news).await;
        assert!(
            announcer.beat(&mut hello.last, Some(&host)).is_none(),
            "the woken beat carries nothing"
        );
    }

    /// W6 — a worker that speaks after the hello wakes the loop: the woken
    /// beat carries its words, and the beat after that nothing. Before, nothing
    /// woke it, and the words waited for the next beat, up to 30 s.
    #[tokio::test]
    async fn a_worker_that_speaks_after_the_hello_wakes_the_loop() {
        let _probe = crate::encode::caps::loop_fixture();
        let host = DelegateHost::new();
        let _frames = host.attach_for_test();
        let announcer = primary();
        let mut hello = announcer.hello(Some(&host));
        let news = hello.worker_news.as_ref().expect("the loop holds the host");
        assert!(!news.has_changed().unwrap(), "nothing said yet");
        host.hold_worker_caps_for_test(screen_only());
        woken(&mut hello.worker_news).await;
        let beat = announcer
            .beat(&mut hello.last, Some(&host))
            .expect("the woken beat carries the words");
        assert_eq!(beat.permissions, Some(vec!["screen-capture".to_string()]));
        assert!(!beat.has_input_permission);
        assert!(
            announcer.beat(&mut hello.last, Some(&host)).is_none(),
            "the beat after it nothing"
        );
    }

    /// W7 — a loop that does not hold the host (off one row, a secondary
    /// org's) takes no subscription and says our own words, and a host's news
    /// never wakes it.
    #[tokio::test]
    async fn a_loop_without_the_host_says_our_words_and_is_never_woken() {
        let _probe = crate::encode::caps::loop_fixture();
        let mut hello = primary().hello(None);
        assert!(hello.worker_news.is_none(), "no subscription");
        let words = hello.last.words();
        assert_eq!(words.permissions, None);
        assert_eq!(words.apps, None);
        assert_eq!(words.audio, None);
        assert_eq!(words.record, super::record_caps());
        // The host another loop holds hears from its worker; this loop not.
        let host = DelegateHost::new();
        let _frames = host.attach_for_test();
        host.hold_worker_caps_for_test(screen_only());
        assert!(
            tokio::time::timeout(
                Duration::from_millis(200),
                super::next_worker_news(&mut hello.worker_news)
            )
            .await
            .is_err(),
            "nothing wakes it"
        );
    }

    /// W8 — a worker that says again what it said: the beat its wake brings
    /// costs no caps, since the beat decides what is sent.
    #[tokio::test]
    async fn a_word_that_changes_nothing_the_row_says_costs_no_caps() {
        let _probe = crate::encode::caps::loop_fixture();
        let host = DelegateHost::new();
        let _frames = host.attach_for_test();
        host.hold_worker_caps_for_test(screen_only());
        let announcer = primary();
        let mut hello = announcer.hello(Some(&host));
        host.hold_worker_caps_for_test(screen_only());
        assert!(
            announcer.beat(&mut hello.last, Some(&host)).is_none(),
            "nothing the row says changed"
        );
    }

    /// FR-157 P1 — a Mac daemon's hello carries the screen-worker word: the
    /// host's on a loop that holds it, and `unsupervised` on one that holds
    /// none, which never hands a session to the worker.
    #[test]
    fn a_macs_hello_carries_the_screen_worker_word() {
        let _probe = crate::encode::caps::loop_fixture();
        let host = one_row_host();
        host.note_supervisor(Action::GaveUp);
        let hello = mac_daemon().hello(Some(&host)).caps;
        assert_eq!(
            said(&hello),
            Some((
                GuiWorkerBrief::NOT_ATTACHED,
                Some(GuiWorkerBrief::GAVE_UP),
                true
            )),
            "#3802's state, on the row"
        );
        assert_eq!(hello.gui_worker, Some(host.gui_worker_word()), "the host's");
        let without_host = mac_daemon().hello(None).caps;
        assert_eq!(
            said(&without_host),
            Some((GuiWorkerBrief::UNSUPERVISED, None, true))
        );
    }

    /// FR-157 P1 (AC3) — a beat on which only the word changed announces caps
    /// that carry it, with the permissions the hello had; and the beat after
    /// it nothing.
    #[test]
    fn a_beat_on_which_only_the_word_changed_announces_caps_that_carry_it() {
        let _probe = crate::encode::caps::loop_fixture();
        let host = one_row_host();
        host.note_supervisor(Action::NoGuiSession);
        let announcer = mac_daemon();
        let hello = announcer.hello(Some(&host));
        let hello_caps = hello.caps;
        let mut last = hello.last;
        assert!(
            announcer.beat(&mut last, Some(&host)).is_none(),
            "nothing new"
        );
        host.note_supervisor(Action::Spawn(501));
        let beat = announcer
            .beat(&mut last, Some(&host))
            .expect("the word alone is news");
        assert_eq!(
            said(&beat),
            Some((
                GuiWorkerBrief::NOT_ATTACHED,
                Some(GuiWorkerBrief::STARTING),
                true
            ))
        );
        assert_eq!(beat.permissions, hello_caps.permissions, "as they were");
        assert_eq!(beat.has_input_permission, hello_caps.has_input_permission);
        assert!(announcer.beat(&mut last, Some(&host)).is_none(), "once");
    }

    /// FR-157 P1 — a change of the supervisor's state wakes a loop that holds
    /// the host, and the woken beat carries the word, as the attach's does.
    #[tokio::test]
    async fn a_supervisor_move_wakes_the_loop_and_its_beat_carries_the_word() {
        let _probe = crate::encode::caps::loop_fixture();
        let host = one_row_host();
        let announcer = mac_daemon();
        let mut hello = announcer.hello(Some(&host));
        host.note_supervisor(Action::NoGuiSession);
        woken(&mut hello.worker_news).await;
        let beat = announcer
            .beat(&mut hello.last, Some(&host))
            .expect("the woken beat carries the word");
        assert_eq!(
            said(&beat),
            Some((
                GuiWorkerBrief::NOT_ATTACHED,
                Some(GuiWorkerBrief::NO_CONSOLE_USER),
                true
            ))
        );
    }

    /// FR-157 P1 (D1) — the `--supervised` worker and every other platform
    /// announce no word, with a host or without, in the hello and on a beat,
    /// and their caps carry no `gui_worker` key. The same host on a Mac
    /// daemon's loop announces one, so the silence is the process's.
    #[test]
    fn the_worker_and_other_platforms_announce_no_word() {
        use crate::supervision::Supervision;
        let _probe = crate::encode::caps::loop_fixture();
        let host = one_row_host();
        host.note_supervisor(Action::Healthy);
        let worker = Announcer {
            gui_worker: crate::macos_supervisor::word_without_host(
                true,
                Some(Supervision::MacosSupervisor),
                true,
            ),
            ..primary()
        };
        let other_os = Announcer {
            gui_worker: crate::macos_supervisor::word_without_host(false, None, false),
            ..primary()
        };
        for (who, announcer) in [("the worker", worker), ("another OS", other_os)] {
            for caps in [
                announcer.hello(Some(&host)).caps,
                announcer.hello(None).caps,
            ] {
                assert_eq!(caps.gui_worker, None, "{who}");
                let wire = serde_json::to_string(&caps).unwrap();
                assert!(!wire.contains("gui_worker"), "{who}: {wire}");
            }
            let mut last = announcer.hello(Some(&host)).last;
            host.note_supervisor(Action::GaveUp);
            assert!(
                announcer.beat(&mut last, Some(&host)).is_none(),
                "{who}: the word's move is no news where none is said"
            );
            host.note_supervisor(Action::Healthy);
        }
        assert!(
            mac_daemon().hello(Some(&host)).caps.gui_worker.is_some(),
            "a Mac's daemon says it"
        );
    }

    /// FR-157 P1 (AC4) — the word leaves `permissions` as they were in every
    /// cell: with no worker, and with a worker that holds both, under each of
    /// the supervisor's states, the caps a Mac's daemon announces carry the
    /// permissions a loop that says no word announces with the same host.
    #[test]
    fn the_word_leaves_the_permissions_as_they_were_in_every_cell() {
        let _probe = crate::encode::caps::loop_fixture();
        let lasts = [
            None,
            Some(Action::NoGuiSession),
            Some(Action::LaunchdOwns),
            Some(Action::Spawn(501)),
            Some(Action::Healthy),
            Some(Action::GaveUp),
        ];
        for worker in [false, true] {
            for last in lasts {
                let host = if worker {
                    worker_said(&["screen-capture", "input"], true)
                } else {
                    DelegateHost::new()
                };
                host.set_word_config(WordConfig {
                    is_root: true,
                    supervise: true,
                    one_row: true,
                });
                if let Some(action) = last {
                    host.note_supervisor(action);
                }
                let with = mac_daemon().hello(Some(&host)).caps;
                let without = primary().hello(Some(&host)).caps;
                assert!(with.gui_worker.is_some(), "worker={worker} {last:?}");
                assert_eq!(
                    with.permissions, without.permissions,
                    "worker={worker} {last:?}"
                );
                assert_eq!(
                    with.has_input_permission, without.has_input_permission,
                    "worker={worker} {last:?}"
                );
            }
        }
        // A loop that holds no host keeps our own pair beside its word.
        let with = mac_daemon().hello(None).caps;
        let without = primary().hello(None).caps;
        assert!(with.gui_worker.is_some());
        assert_eq!(with.permissions, without.permissions);
        assert_eq!(with.has_input_permission, without.has_input_permission);
    }

    /// FR-67 P5 / #3332 — the two health words ride the hello, and a change in
    /// either is news on the next beat, once. On Windows the first hello after
    /// an update carries `InProgress`, because the verdict lands after the new
    /// service started (`docs/update-outcome.md` §3), and the clean-run
    /// promotion clears a crash count five minutes into a run. Each
    /// re-announces the caps, and a beat with no change carries none. A
    /// secondary org's loop says the same words: they are the host's.
    #[test]
    fn a_changed_health_word_is_news_on_the_next_beat_once() {
        use crate::health_words::{Words, restore_after_test, set_for_test};
        use roomler_ai_remote_control::models::{CrashHealth, LastInstallWord};
        let _probe = crate::encode::caps::loop_fixture();
        let _restore = restore_after_test();
        let at_work = LastInstallWord {
            status: LastInstallWord::IN_PROGRESS.into(),
            never_reported: false,
            expected_version: Some("agent-v0.4.240".into()),
            new_binary_version: None,
            started_unix: Some(1_795_000_000),
            finished_unix: None,
        };
        let crashing = CrashHealth {
            state: CrashHealth::CRASHING.into(),
            crashes: 2,
            window_secs: 600,
            last_crash_unix: Some(1_794_999_990),
            accused_version: None,
            last_known_good: Some("0.4.239".into()),
        };
        set_for_test(Words {
            last_install: Some(at_work.clone()),
            crash_health: Some(crashing.clone()),
        });
        let announcer = primary();
        let mut hello = announcer.hello(None);
        assert_eq!(hello.caps.last_install.as_ref(), Some(&at_work));
        assert_eq!(hello.caps.crash_health.as_ref(), Some(&crashing));
        assert!(
            announcer.beat(&mut hello.last, None).is_none(),
            "no change, no caps"
        );
        let secondary = Announcer {
            is_primary: false,
            ..primary()
        };
        let other = secondary.hello(None).caps;
        assert_eq!(other.last_install.as_ref(), Some(&at_work));
        assert_eq!(other.crash_health.as_ref(), Some(&crashing));

        // The verdict lands.
        let verified = LastInstallWord {
            status: LastInstallWord::SUCCEEDED_VERIFIED.into(),
            new_binary_version: Some("0.4.240".into()),
            finished_unix: Some(1_795_000_020),
            ..at_work.clone()
        };
        set_for_test(Words {
            last_install: Some(verified.clone()),
            crash_health: Some(crashing.clone()),
        });
        let beat = announcer
            .beat(&mut hello.last, None)
            .expect("the verdict is news");
        assert_eq!(beat.last_install.as_ref(), Some(&verified));
        assert_eq!(
            beat.crash_health.as_ref(),
            Some(&crashing),
            "the other word rides along: a beat's caps replace the row's"
        );
        assert!(announcer.beat(&mut hello.last, None).is_none(), "once");

        // The clean-run promotion.
        let ok = CrashHealth {
            state: CrashHealth::OK.into(),
            crashes: 0,
            last_crash_unix: None,
            last_known_good: Some("0.4.240".into()),
            ..crashing.clone()
        };
        set_for_test(Words {
            last_install: Some(verified.clone()),
            crash_health: Some(ok.clone()),
        });
        let beat = announcer
            .beat(&mut hello.last, None)
            .expect("the promotion is news");
        assert_eq!(beat.crash_health.as_ref(), Some(&ok));
        assert!(announcer.beat(&mut hello.last, None).is_none(), "once");
    }

    /// FR-156 W17 — the report's word for a push rides the hello and every
    /// beat, as `update_mode` and `last_install` do, and only on the primary
    /// enrollment's caps. A new state is news on the next beat, once.
    #[test]
    fn the_update_wait_word_rides_every_announcement() {
        use roomler_ai_remote_control::models::UpdateWaitWord;
        let _probe = crate::encode::caps::loop_fixture();
        let waiting = UpdateWaitWord {
            push_id: "65f0c2d4e1b3a79f00a1b2c3".into(),
            state: UpdateWaitWord::WAITING.into(),
            waits_for: vec!["1 remote-control session(s)".into()],
            until_unix: Some(1_795_000_900),
            version: Some("0.4.243".into()),
        };
        let _waits = crate::updater::word_here_for_test(Some(waiting.clone()));
        let announcer = primary();
        let mut hello = announcer.hello(None);
        assert_eq!(hello.caps.update_wait.as_ref(), Some(&waiting), "the hello");
        assert!(
            announcer.beat(&mut hello.last, None).is_none(),
            "no change, no caps"
        );
        let secondary = Announcer {
            is_primary: false,
            ..primary()
        };
        assert_eq!(secondary.hello(None).caps.update_wait, None, "a secondary");

        let installing = UpdateWaitWord {
            state: UpdateWaitWord::INSTALLING.into(),
            waits_for: Vec::new(),
            until_unix: None,
            ..waiting
        };
        let _installs = crate::updater::word_here_for_test(Some(installing.clone()));
        let beat = announcer
            .beat(&mut hello.last, None)
            .expect("a new state is news");
        assert_eq!(beat.update_wait.as_ref(), Some(&installing));
        assert!(announcer.beat(&mut hello.last, None).is_none(), "once");
    }

    /// FR-158 P3a — the hello says `tunnel-resume` exactly while the
    /// connection's tunnel switch is on, once, and the word stays its own:
    /// FR-138's switch says only `rc-resume`.
    #[test]
    fn the_hello_says_tunnel_resume_exactly_while_the_switch_is_on() {
        let _probe = crate::encode::caps::loop_fixture();
        let said = |announcer: &Announcer<'_>, word: &str| {
            announcer
                .hello(None)
                .caps
                .rpc
                .iter()
                .filter(|w| *w == word)
                .count()
        };
        assert_eq!(said(&primary(), "tunnel-resume"), 0, "off: not said");
        let on = Announcer {
            tunnel_resume: true,
            ..primary()
        };
        assert_eq!(said(&on, "tunnel-resume"), 1, "on: said once");
        assert_eq!(said(&on, "rc-resume"), 0, "and no other switch's word");
        let rc_only = Announcer {
            survive: true,
            ..primary()
        };
        assert_eq!(said(&rc_only, "tunnel-resume"), 0);
        assert_eq!(said(&rc_only, "rc-resume"), 1);
    }

    /// FR-163 P2 — a build with the SSH server says `ssh-revoke` while the
    /// device's switch is on, and the announcement after it goes off
    /// withdraws it; `ssh`, its prefix, stays either way. A flipped switch is
    /// news to the next beat. Off is `ROOMLERD_ACCESS_ENDS=0`; unset is on.
    #[test]
    fn the_revoke_word_follows_the_build_and_the_switch() {
        use roomler_ai_remote_control::models::RpcCap;

        let _probe = crate::encode::caps::loop_fixture();
        let announcer = primary();
        let now = announcer.now(None);
        let on = super::Announced {
            access_ends: true,
            ..now.clone()
        };
        let off = super::Announced {
            access_ends: false,
            ..now
        };
        let says = |words: &super::Announced, cap: RpcCap| {
            announcer
                .caps(words)
                .rpc
                .iter()
                .filter(|w| *w == cap.wire())
                .count()
        };
        let built = usize::from(cfg!(feature = "ssh-server"));
        assert_eq!(says(&on, RpcCap::SshRevoke), built, "on: said by the build");
        assert_eq!(says(&off, RpcCap::SshRevoke), 0, "off: withdrawn");
        for kept in [RpcCap::Ssh, RpcCap::SshConsent, RpcCap::SshGrantAck] {
            assert_eq!(says(&off, kept), built, "off keeps {}", kept.wire());
        }
        assert_ne!(on, off, "a flipped switch is news to the next beat");

        // The switch's reading: on unless an off spelling is set.
        assert!(tunnel_core::env::flag_value(None, true));
        assert!(!tunnel_core::env::flag_value(Some("0"), true));
        // And the switch never adds the word to a build without it.
        let mut rpc = vec![RpcCap::Ssh.wire().to_string()];
        super::apply_revoke_word(&mut rpc, true);
        assert_eq!(rpc, vec![RpcCap::Ssh.wire().to_string()]);
    }

    /// FR-163 P2 — every build says `tunnel-flow-end`, once, while the
    /// device's switch is on, and the announcement after it goes off withdraws
    /// it, by equality: the other tunnel words stay. A flipped switch is news
    /// to the next beat.
    #[test]
    fn the_flow_end_word_follows_the_switch() {
        use roomler_ai_remote_control::models::RpcCap;

        let _probe = crate::encode::caps::loop_fixture();
        let announcer = Announcer {
            tunnel_resume: true,
            ..primary()
        };
        let now = announcer.now(None);
        let on = super::Announced {
            access_ends: true,
            ..now.clone()
        };
        let off = super::Announced {
            access_ends: false,
            ..now
        };
        let says = |words: &super::Announced, cap: RpcCap| {
            announcer
                .caps(words)
                .rpc
                .iter()
                .filter(|w| *w == cap.wire())
                .count()
        };
        assert_eq!(says(&on, RpcCap::TunnelFlowEnd), 1, "on: said once");
        assert_eq!(says(&off, RpcCap::TunnelFlowEnd), 0, "off: withdrawn");
        assert_eq!(says(&off, RpcCap::TunnelResume), 1, "off keeps the others");
        assert_ne!(on, off, "a flipped switch is news to the next beat");

        // The switch never adds the word.
        let mut rpc = vec![RpcCap::TunnelResume.wire().to_string()];
        super::apply_flow_end_word(&mut rpc, true);
        assert_eq!(rpc, vec![RpcCap::TunnelResume.wire().to_string()]);
    }

    /// FR-163 P2 — `rc:tunnel.tcp.end` / `rc:tunnel.udp.end` end the flow at
    /// every end this process is of it, by session, flow id and protocol, and
    /// nothing else; with the device's switch off a frame that still arrives
    /// ends nothing.
    #[test]
    fn a_flow_end_ends_its_flow_at_every_end_and_nothing_with_the_switch_off() {
        use roomler_ai_remote_control::models::ProtocolKind;
        use tunnel_core::live_flows::{FlowSide, live_flows};

        let sid = bson::oid::ObjectId::new();
        let exit = super::exit_flow(sid, 1, ProtocolKind::Tcp, "db", 5432);
        let origin = live_flows().register(sid, 1, FlowSide::Origin, ProtocolKind::Tcp, "db", 5432);
        let udp = super::exit_flow(sid, 1, ProtocolKind::Udp, "dns", 53);
        let other = super::exit_flow(sid, 2, ProtocolKind::Tcp, "db", 5432);

        assert_eq!(
            super::end_tunnel_flow(sid, 1, ProtocolKind::Tcp, false),
            0,
            "the switch off: nothing ends"
        );
        assert!(!exit.end().is_ended() && !origin.end().is_ended());

        assert_eq!(super::end_tunnel_flow(sid, 1, ProtocolKind::Tcp, true), 2);
        assert!(
            exit.end().is_ended() && origin.end().is_ended(),
            "both ends"
        );
        assert!(!udp.end().is_ended(), "the other protocol goes on");
        assert!(!other.end().is_ended(), "another flow goes on");
        assert_eq!(super::end_tunnel_flow(sid, 1, ProtocolKind::Udp, true), 1);
        assert!(udp.end().is_ended());
        assert_eq!(
            super::end_tunnel_flow(sid, 9, ProtocolKind::Tcp, true),
            0,
            "a flow this process does not carry"
        );
    }

    /// FR-163 P2 — the switch in a service's `Environment` value, as a worker
    /// the Windows service host started as the person reads it: off under the
    /// first of `node_env`'s prefixes it is named with, in any case, read as
    /// `flag` reads it. A value that names another switch, a retired
    /// spelling, or a value that could not be read leaves it on.
    #[test]
    fn the_services_environment_says_whether_access_ends() {
        let on = |entries: &[(&str, &str)]| {
            let env: Vec<(String, String)> = entries
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            crate::companion::switch_on_in(Some(&env), super::ACCESS_ENDS_SWITCH)
        };
        for value in ["0", "off", "No", " false "] {
            assert!(
                !on(&[("Path", "x"), ("ROOMLERD_ACCESS_ENDS", value)]),
                "{value:?}"
            );
        }
        assert!(!on(&[("roomlerd_access_ends", "0")]));
        assert!(!on(&[("ROOMLER_NODE_ACCESS_ENDS", "0")]));
        assert!(on(&[
            ("ROOMLERD_ACCESS_ENDS", "1"),
            ("ROOMLER_NODE_ACCESS_ENDS", "0"),
        ]));
        for value in ["1", "", "garbage"] {
            assert!(on(&[("ROOMLERD_ACCESS_ENDS", value)]), "{value:?}");
        }
        for retired in tunnel_core::env::RETIRED_PREFIXES {
            let name = format!("{retired}ACCESS_ENDS");
            assert!(on(&[(name.as_str(), "0")]), "{name}");
        }
        assert!(on(&[("ROOMLERD_COMPANION_SYNC", "0")]), "another switch");
        assert!(on(&[]));
        assert!(crate::companion::switch_on_in(
            None,
            super::ACCESS_ENDS_SWITCH
        ));
    }
}
#[cfg(test)]
mod connected_guard_tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// #4367 — the guard marks the socket up, and its drop stamps when the
    /// socket was lost before the flag goes down, so a reader that sees the
    /// flag down reads the time of this loss.
    #[test]
    fn the_guard_stamps_the_loss_time_before_the_flag_drops() {
        let flag = Arc::new(AtomicBool::new(false));
        let lost_at = Arc::new(AtomicU64::new(0));
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let guard = ConnectedGuard::mark(flag.clone(), lost_at.clone(), false);
        assert!(flag.load(Ordering::Acquire), "marked up");
        assert_eq!(lost_at.load(Ordering::Relaxed), 0, "nothing was lost yet");

        drop(guard);
        assert!(!flag.load(Ordering::Acquire), "down on drop");
        let stamped = lost_at.load(Ordering::Relaxed);
        assert!(
            stamped >= before,
            "the loss time is this drop's: {stamped} < {before}"
        );

        // A reconnect does not clear the time (the reader ignores it while
        // the flag is up), and the next loss stamps a newer one.
        let guard = ConnectedGuard::mark(flag.clone(), lost_at.clone(), false);
        assert_eq!(lost_at.load(Ordering::Relaxed), stamped);
        drop(guard);
        assert!(lost_at.load(Ordering::Relaxed) >= stamped);
        assert!(!flag.load(Ordering::Acquire));
    }
}

/// #4569 — each control connection asks for its own regional relay ticket,
/// once, and the renewal runs on the live connection. Driven through the
/// arms' seam ([`crate::relay_probe::DerpTicketConn`]) with one outbound
/// queue per connection: the test answers a ticket request as the server
/// does, on the connection that sent it, and paused time drives the renewal.
#[cfg(test)]
mod derp_ticket_tests {
    use crate::relay_probe::{DerpTicketConn, DerpTicketSlot};
    use roomler_ai_remote_control::signaling::{ClientMsg, RelayRegionInfo};
    use std::time::Duration;
    use tokio::sync::mpsc;

    /// The wall clock when the first ticket is minted, unix seconds.
    const NOW: u64 = 1_800_000_000;
    /// How long a ticket the test mints is valid.
    const DAY: u64 = 24 * 3600;

    /// A region list that names the central relay and one regional relay.
    fn regions() -> Vec<RelayRegionInfo> {
        vec![
            RelayRegionInfo {
                id: "central".into(),
                stun: "stun.central.test:3478".into(),
                derp_url: None,
                relay_band: None,
            },
            RelayRegionInfo {
                id: "pop".into(),
                stun: "stun.pop.test:3478".into(),
                derp_url: Some("wss://pop.test/derp".into()),
                relay_band: None,
            },
        ]
    }

    /// One control connection: the arms' seam for it, its outbound queue and
    /// the server's end of that queue.
    struct Connection {
        derp: DerpTicketConn,
        outbound: mpsc::Sender<ClientMsg>,
        server: mpsc::Receiver<ClientMsg>,
    }

    impl Connection {
        fn up(slot: &DerpTicketSlot) -> Self {
            let (outbound, server) = mpsc::channel(super::PEER_OUTBOUND_CAP);
            Self {
                derp: DerpTicketConn::new(slot.clone()),
                outbound,
                server,
            }
        }

        /// The server pushes its region list on this connection.
        fn push_regions(&mut self) {
            self.derp.on_regions(&regions(), &self.outbound);
        }

        /// The ticket requests this connection sent since the last read.
        fn requests(&mut self) -> usize {
            let mut n = 0;
            while let Ok(msg) = self.server.try_recv() {
                if matches!(msg, ClientMsg::DerpTicketRequest {}) {
                    n += 1;
                }
            }
            n
        }

        /// The server answers on this connection with a ticket minted at `now`.
        fn answer(&self, ticket: &str, now: u64) {
            self.derp
                .on_ticket(ticket.to_string(), now + DAY, now, &self.outbound);
        }
    }

    fn in_slot(slot: &DerpTicketSlot) -> Option<String> {
        slot.lock().unwrap().as_ref().map(|(t, _)| t.clone())
    }

    /// After a reconnect, the new connection's first region list that names a
    /// regional relay asks for a ticket, though the slot holds the one the
    /// earlier connection was given.
    #[tokio::test(start_paused = true)]
    async fn after_a_reconnect_the_first_region_list_asks_though_the_slot_holds_a_ticket() {
        let slot = DerpTicketSlot::default();
        let mut first = Connection::up(&slot);
        first.push_regions();
        assert_eq!(first.requests(), 1, "the first connection asks");
        first.answer("ticket-1", NOW);
        drop(first); // the control socket reconnects

        assert_eq!(in_slot(&slot).as_deref(), Some("ticket-1"));
        let mut second = Connection::up(&slot);
        second.push_regions();
        assert_eq!(
            second.requests(),
            1,
            "the new connection asks for a ticket of its own"
        );
    }

    /// The ask is once per connection: a second region list on the same
    /// connection does not ask again, before the ticket arrives or after.
    #[tokio::test(start_paused = true)]
    async fn a_second_region_list_on_the_same_connection_does_not_ask_again() {
        let slot = DerpTicketSlot::default();
        let mut conn = Connection::up(&slot);
        conn.push_regions();
        conn.push_regions();
        assert_eq!(
            conn.requests(),
            1,
            "two region lists before the ticket ask once"
        );
        conn.answer("ticket-1", NOW);
        conn.push_regions();
        assert_eq!(
            conn.requests(),
            0,
            "a region list after the ticket does not ask again"
        );
    }

    /// After a reconnect the renewal runs on the live connection: the ticket
    /// the new connection asked for is renewed on it, once, and the slot holds
    /// the live connection's ticket.
    #[tokio::test(start_paused = true)]
    async fn after_a_reconnect_the_renewal_runs_on_the_live_connection() {
        let slot = DerpTicketSlot::default();
        let mut first = Connection::up(&slot);
        first.push_regions();
        for _ in 0..first.requests() {
            first.answer("ticket-1", NOW);
        }
        drop(first); // the control socket reconnects an hour later
        tokio::time::sleep(Duration::from_secs(3600)).await;
        let mut second = Connection::up(&slot);
        second.push_regions();
        for _ in 0..second.requests() {
            second.answer("ticket-2", NOW + 3600);
        }

        // Past the renewal of a ticket that is valid for a day.
        tokio::time::sleep(Duration::from_secs(DAY)).await;
        assert_eq!(
            second.requests(),
            1,
            "the renewal asks on the live connection, once"
        );
        assert_eq!(in_slot(&slot).as_deref(), Some("ticket-2"));
    }

    /// The renewal a connection scheduled ends with that connection: once the
    /// connection's end of its queue is gone, the renewal keeps no sender to it.
    #[tokio::test(start_paused = true)]
    async fn the_renewal_of_a_connection_that_ended_ends_with_it() {
        let slot = DerpTicketSlot::default();
        let conn = Connection::up(&slot);
        conn.answer("ticket-1", NOW);
        let outbound = conn.outbound.clone();
        assert_eq!(outbound.strong_count(), 3, "the renewal is scheduled");
        drop(conn); // the connection ends

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            outbound.strong_count(),
            1,
            "the renewal ended with its connection"
        );
    }
}

/// FR-22 P5b — the hand-over's last look at the old socket.
#[cfg(test)]
mod last_look_tests {
    use super::{Inbound, Message, Ws, answers, last_look};
    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Error;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    fn frame(message: Message) -> Option<Inbound> {
        Some(Some(Ok(message)))
    }

    /// A frame is the socket's answer, whatever it carries. A socket that is
    /// closing, has ended or has failed says nothing a hand-over waits for:
    /// before this, a Close that was ready sent the replacement away, and the
    /// loop then dialled a third socket.
    #[test]
    fn a_frame_is_an_answer_and_a_closing_socket_is_none() {
        assert!(answers(&frame(Message::Text("{}".to_string().into()))));
        assert!(answers(&frame(Message::Pong(Vec::<u8>::new().into()))));
        assert!(answers(&frame(Message::Ping(Vec::<u8>::new().into()))));
        assert!(!answers(&frame(Message::Close(None))));
        assert!(!answers(&Some(Some(Err(Error::ConnectionClosed)))));
        assert!(!answers(&Some(None)));
        assert!(!answers(&None));
    }

    /// A last look reads a frame that is there even where the task has spent
    /// its cooperative budget. tokio answers "not ready" on a spent budget, so
    /// without the look's own allowance a working socket read as silent.
    #[tokio::test]
    async fn a_last_look_reads_a_ready_frame_on_a_spent_budget() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (near, far) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let (near, (far, _)) = (near.unwrap(), far.unwrap());
        let mut far = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
        let mut ws: Ws =
            WebSocketStream::from_raw_socket(MaybeTlsStream::Plain(near), Role::Client, None).await;
        assert!(last_look(&mut ws).is_none(), "nothing was sent yet");

        far.send(Message::Text("{}".to_string().into()))
            .await
            .unwrap();
        // The frame has arrived before the look: a peek waits for it and
        // takes nothing off the socket.
        let MaybeTlsStream::Plain(tcp) = ws.get_ref() else {
            unreachable!("the socket was made plain")
        };
        assert!(tcp.peek(&mut [0u8; 1]).await.unwrap() > 0);

        // Spend what this poll has left, without yielding.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..4096 {
            tx.send(()).unwrap();
        }
        while tokio::task::coop::has_budget_remaining() {
            assert!(
                futures::FutureExt::now_or_never(rx.recv()).is_some(),
                "the channel ran dry before the budget did"
            );
        }
        // The premise: with the budget spent, a plain poll reads nothing.
        assert!(futures::FutureExt::now_or_never(rx.recv()).is_none());

        let ready = last_look(&mut ws);
        assert!(
            matches!(ready, Some(Some(Ok(Message::Text(_))))),
            "{ready:?}"
        );
        assert!(answers(&ready));
    }
}

#[cfg(test)]
mod key_order_tests {
    //! FR-155 P3-3 — a key order on an `[[orgs]]` entry whose overlay is off
    //! waits while the host holds live work, and is carried out when that
    //! work ends (`docs/fr/FR-155-one-row-new-credentials.md`, M18 and M43 to
    //! M48). On fakes: a config in a temp folder, the server as a channel, the
    //! mint and the live work handed in.
    use super::*;
    use crate::busy::Busy;
    use crate::credential_rotation::testing::each_kind_of_live_work;
    use crate::key_order::KeyOrders;
    use roomler_ai_remote_control::models::KeyRotationOutcome;

    /// Each entry's epoch before any order.
    const EPOCH: u32 = 7;

    /// An active handle: an `[[orgs]]` loop of root's daemon on a Mac, with
    /// the switch on.
    fn active() -> KeyOrders {
        KeyOrders::for_orgs_entry(true, true)
    }

    fn secret_for(request_id: &str) -> String {
        format!("NEW-{request_id}")
    }

    fn public_for(request_id: &str) -> String {
        format!("PUB-{request_id}")
    }

    fn old_secret(tenant: &str) -> String {
        format!("OLD-{tenant}")
    }

    /// The server's end of one control connection.
    fn connection() -> (mpsc::Sender<ClientMsg>, mpsc::Receiver<ClientMsg>) {
        mpsc::channel(16)
    }

    /// One key-rotation report, as the device sent it.
    #[derive(Debug, Clone, PartialEq)]
    struct Sent {
        request_id: String,
        outcome: KeyRotationOutcome,
        old_public_key: Option<String>,
        new_public_key: Option<String>,
        key_epoch: u32,
    }

    /// The report of `request_id` carried out on `tenant`'s entry.
    fn rotated_report(tenant: &str, request_id: &str) -> Sent {
        Sent {
            request_id: request_id.to_string(),
            outcome: KeyRotationOutcome::Rotated,
            old_public_key: crate::key_rotation::wg_public_of(&old_secret(tenant)),
            new_public_key: Some(public_for(request_id)),
            key_epoch: EPOCH + 1,
        }
    }

    /// Every key-rotation report sent on this connection so far.
    fn reports(rx: &mut mpsc::Receiver<ClientMsg>) -> Vec<Sent> {
        let mut sent = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let ClientMsg::KeyRotated {
                request_id,
                outcome,
                old_public_key,
                new_public_key,
                key_epoch,
                ..
            } = msg
            {
                sent.push(Sent {
                    request_id,
                    outcome,
                    old_public_key,
                    new_public_key,
                    key_epoch,
                });
            }
        }
        sent
    }

    /// The key and epoch the step ends the connection under, if it does.
    fn rotated(step: &KeyOrderStep) -> Option<(String, u32)> {
        match step {
            KeyOrderStep::Rotated {
                secret_base64,
                key_epoch,
            } => Some((secret_base64.clone(), *key_epoch)),
            KeyOrderStep::Stays => None,
        }
    }

    /// A config with one `[[orgs]]` entry per tenant, in its own temp folder.
    struct Rig {
        dir: std::path::PathBuf,
        path: std::path::PathBuf,
        base: AgentConfig,
        remote_cfg: crate::remote_config::RemoteConfigServices,
    }

    impl Rig {
        /// `entries`: each tenant id, and whether its overlay is on.
        fn new(cell: &str, entries: &[(&str, bool)]) -> Self {
            let dir =
                std::env::temp_dir().join(format!("fr155-p3-3-{cell}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("config.toml");
            let mut base = crate::config::test_fixture();
            for (i, (tenant, overlay_on)) in entries.iter().enumerate() {
                base.orgs.push(crate::config::OrgEntry {
                    label: format!("org-{i}"),
                    server_url: base.server_url.clone(),
                    ws_url: None,
                    agent_token: format!("tok-{tenant}"),
                    agent_id: format!("aid-{tenant}"),
                    tenant_id: tenant.to_string(),
                    enabled: true,
                    overlay_mode: if *overlay_on {
                        crate::config::OrgOverlayMode::Netstack
                    } else {
                        crate::config::OrgOverlayMode::Off
                    },
                    overlay_wg_secret_key: Some(old_secret(tenant)),
                    overlay_wg_key_epoch: EPOCH,
                    overlay_advertised_routes: Vec::new(),
                    overlay_exit_node_enabled: false,
                    advertise_routes: Vec::new(),
                    netstack_socks_port: overlay_on.then_some(21080 + i as u16),
                });
            }
            crate::config::save(&path, &base).unwrap();
            let remote_cfg = crate::remote_config::RemoteConfigServices::new(
                path.clone(),
                Arc::new(tokio::sync::Mutex::new(())),
                false,
                true,
            );
            Self {
                dir,
                path,
                base,
                remote_cfg,
            }
        }

        fn entry(&self, tenant: &str) -> &crate::config::OrgEntry {
            self.base
                .orgs
                .iter()
                .find(|o| o.tenant_id == tenant)
                .unwrap()
        }

        /// The entry's config, as its loop holds it.
        fn agent_cfg(&self, tenant: &str) -> AgentConfig {
            self.base.for_org(self.entry(tenant))
        }

        /// The entry's loop context, with `key_orders` as its handle.
        fn ctx(&self, tenant: &str, key_orders: KeyOrders) -> OrgCtx {
            let org = self.entry(tenant);
            OrgCtx::secondary(
                &org.label,
                crate::token_slot::TokenSlot::new(org.agent_token.clone()),
            )
            .with_key_orders(key_orders)
        }

        /// The entry's key and epoch, as the file holds them.
        fn saved(&self, tenant: &str) -> (Option<String>, u32) {
            let back = crate::config::load(&self.path).unwrap();
            let org = back.orgs.iter().find(|o| o.tenant_id == tenant).unwrap();
            (org.overlay_wg_secret_key.clone(), org.overlay_wg_key_epoch)
        }

        /// One key order to the entry's loop, with `live_work` on the host.
        async fn order(
            &self,
            ctx: &OrgCtx,
            tenant: &str,
            request_id: &str,
            live_work: Busy,
            outbound: &mpsc::Sender<ClientMsg>,
        ) -> KeyOrderStep {
            let cfg = self.agent_cfg(tenant);
            key_order(
                ctx,
                tenant,
                request_id,
                &cfg,
                &self.remote_cfg,
                outbound,
                0,
                || live_work,
                || Some((secret_for(request_id), public_for(request_id))),
            )
            .await
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// M18 (P3-3) — a key order that finds live work, while the entry's
    /// overlay is off, is carried out when that work ends; with the overlay
    /// on, at once.
    #[tokio::test]
    async fn a_rekey_waits_while_the_entry_holds_a_session() {
        let kinds = each_kind_of_live_work();
        let tenants: Vec<String> = (0..kinds.len())
            .map(|i| format!("ko-m18-off-{i}"))
            .collect();
        let mut entries: Vec<(&str, bool)> = tenants.iter().map(|t| (t.as_str(), false)).collect();
        entries.push(("ko-m18-on", true));
        let rig = Rig::new("m18", &entries);

        for (tenant, live) in tenants.iter().zip(kinds) {
            assert!(!rig.agent_cfg(tenant).overlay_enabled, "the overlay is off");
            let ctx = rig.ctx(tenant, active());
            let (tx, mut rx) = connection();
            let id = format!("{tenant}-order");

            let step = rig.order(&ctx, tenant, &id, live, &tx).await;
            assert_eq!(reports(&mut rx), Vec::new(), "{live}: nothing is sent");
            assert_eq!(rotated(&step), None, "{live}: the connection stays");
            assert_eq!(
                rig.saved(tenant),
                (Some(old_secret(tenant)), EPOCH),
                "{live}: nothing is saved"
            );
            assert_eq!(
                ctx.key_orders.kept().as_deref(),
                Some(id.as_str()),
                "{live}: the order is kept"
            );

            // The connection's look, once that work has ended.
            let step = rig.order(&ctx, tenant, &id, Busy::IDLE, &tx).await;
            assert_eq!(
                rotated(&step),
                Some((secret_for(&id), EPOCH + 1)),
                "{live}: carried out when the work ends"
            );
            assert_eq!(rig.saved(tenant), (Some(secret_for(&id)), EPOCH + 1));
            assert_eq!(reports(&mut rx), vec![rotated_report(tenant, &id)]);
            assert_eq!(
                ctx.key_orders.kept(),
                None,
                "{live}: nothing is kept after it"
            );
        }

        // The overlay on: at once, under live work.
        let tenant = "ko-m18-on";
        assert!(rig.agent_cfg(tenant).overlay_enabled, "the overlay is on");
        let ctx = rig.ctx(tenant, active());
        let (tx, mut rx) = connection();
        let id = "ko-m18-on-order";
        let live = Busy {
            rc_sessions: 1,
            ..Busy::IDLE
        };
        let step = rig.order(&ctx, tenant, id, live, &tx).await;
        assert_eq!(rotated(&step), Some((secret_for(id), EPOCH + 1)), "at once");
        assert_eq!(reports(&mut rx), vec![rotated_report(tenant, id)]);
        assert_eq!(ctx.key_orders.kept(), None);
    }

    /// M43 — with `ROOMLERD_CREDENTIAL_ROTATION=0`, and on every loop whose
    /// handle is inert (the primary, every other daemon), a key order runs at
    /// once, as FR-40 runs it; the same order on an active handle waits.
    #[tokio::test]
    async fn a_key_order_runs_at_once_with_the_switch_off() {
        let live = Busy {
            ssh_connections: 1,
            ..Busy::IDLE
        };
        let rig = Rig::new(
            "m43",
            &[
                ("ko-m43-switch-off", false),
                ("ko-m43-inert", false),
                ("ko-m43-switch-on", false),
            ],
        );
        for (tenant, handle) in [
            ("ko-m43-switch-off", KeyOrders::for_orgs_entry(true, false)),
            ("ko-m43-inert", KeyOrders::inert()),
        ] {
            let ctx = rig.ctx(tenant, handle);
            let (tx, mut rx) = connection();
            let id = format!("{tenant}-order");
            let step = rig.order(&ctx, tenant, &id, live, &tx).await;
            assert_eq!(
                rotated(&step),
                Some((secret_for(&id), EPOCH + 1)),
                "{tenant}: at once"
            );
            assert_eq!(reports(&mut rx), vec![rotated_report(tenant, &id)]);
            assert_eq!(rig.saved(tenant), (Some(secret_for(&id)), EPOCH + 1));
            assert_eq!(ctx.key_orders.kept(), None);
        }

        let tenant = "ko-m43-switch-on";
        let ctx = rig.ctx(tenant, active());
        let (tx, mut rx) = connection();
        let step = rig
            .order(&ctx, tenant, "ko-m43-switch-on-order", live, &tx)
            .await;
        assert_eq!(rotated(&step), None, "the switch on: it waits");
        assert_eq!(reports(&mut rx), Vec::new());
    }

    /// M44 — a kept key order keeps FR-40's order when it is carried out: its
    /// key and epoch are on disk when its report is read. A kept order whose
    /// save fails reports `failed` with no key, saves nothing, and is neither
    /// kept nor answered again.
    #[tokio::test]
    async fn a_kept_key_order_is_saved_before_it_is_reported() {
        let rig = Rig::new("m44", &[("ko-m44", false)]);
        let tenant = "ko-m44";
        let live = Busy {
            tunnel_flows: 1,
            ..Busy::IDLE
        };
        let ctx = rig.ctx(tenant, active());
        let (tx, mut rx) = connection();
        let id = "ko-m44-order";
        rig.order(&ctx, tenant, id, live, &tx).await;
        assert_eq!(reports(&mut rx), Vec::new());
        assert_eq!(ctx.key_orders.kept().as_deref(), Some(id), "kept");

        // Carried out. The server reads the file the moment the report reaches
        // it; the test runs on one thread, so that read runs at the step's
        // first await after the report is sent.
        let (spy_tx, mut spy_rx) = mpsc::channel::<ClientMsg>(16);
        let path = rig.path.clone();
        let reader = tokio::spawn(async move {
            let msg = spy_rx.recv().await;
            let back = crate::config::load(&path).unwrap();
            let on_disk = (
                back.orgs[0].overlay_wg_secret_key.clone(),
                back.orgs[0].overlay_wg_key_epoch,
            );
            (msg, on_disk)
        });
        let step = rig.order(&ctx, tenant, id, Busy::IDLE, &spy_tx).await;
        assert_eq!(rotated(&step), Some((secret_for(id), EPOCH + 1)));
        let (msg, on_disk) = reader.await.unwrap();
        assert!(
            matches!(
                msg,
                Some(ClientMsg::KeyRotated {
                    outcome: KeyRotationOutcome::Rotated,
                    key_epoch,
                    ..
                }) if key_epoch == EPOCH + 1
            ),
            "the Rotated report"
        );
        assert_eq!(
            on_disk,
            (Some(secret_for(id)), EPOCH + 1),
            "saved when its report was read"
        );

        // A kept order whose save fails: the file holds no entry for the
        // tenant this loop is given.
        let missing = "ko-m44-missing";
        let mut cfg = rig.agent_cfg(tenant);
        cfg.tenant_id = missing.to_string();
        let ctx = rig.ctx(tenant, active());
        let (tx, mut rx) = connection();
        let id = "ko-m44-fails";
        let mint = || Some((secret_for(id), public_for(id)));
        let step = key_order(
            &ctx,
            missing,
            id,
            &cfg,
            &rig.remote_cfg,
            &tx,
            0,
            || live,
            mint,
        )
        .await;
        assert_eq!(rotated(&step), None);
        assert_eq!(ctx.key_orders.kept().as_deref(), Some(id), "kept");
        let step = key_order(
            &ctx,
            missing,
            id,
            &cfg,
            &rig.remote_cfg,
            &tx,
            0,
            || Busy::IDLE,
            mint,
        )
        .await;
        assert_eq!(rotated(&step), None, "the connection stays");
        let sent = reports(&mut rx);
        assert_eq!(sent.len(), 1, "one report: {sent:?}");
        assert_eq!(sent[0].request_id, id);
        assert_eq!(sent[0].outcome, KeyRotationOutcome::Failed);
        assert_eq!(sent[0].new_public_key, None, "no key it has not saved");
        assert_eq!(sent[0].key_epoch, EPOCH, "the epoch it holds");
        assert_eq!(
            rig.saved(tenant),
            (Some(secret_for("ko-m44-order")), EPOCH + 1),
            "the file is as the first order left it"
        );
        assert_eq!(ctx.key_orders.kept(), None, "not kept");
        assert_eq!(ctx.key_orders.carried(id), None, "nothing to answer again");
    }

    /// M45 — a second key order during the wait replaces the kept one, and
    /// only the newest is carried out. One that arrives once the work has
    /// ended runs at once, and nothing stays kept.
    #[tokio::test]
    async fn a_second_key_order_replaces_the_kept_one() {
        let rig = Rig::new("m45", &[("ko-m45", false), ("ko-m45-b", false)]);
        let live = Busy {
            exec_runs: 1,
            ..Busy::IDLE
        };

        let tenant = "ko-m45";
        let ctx = rig.ctx(tenant, active());
        let (tx, mut rx) = connection();
        rig.order(&ctx, tenant, "ko-m45-x", live, &tx).await;
        rig.order(&ctx, tenant, "ko-m45-y", live, &tx).await;
        assert_eq!(
            ctx.key_orders.kept().as_deref(),
            Some("ko-m45-y"),
            "the newest is kept"
        );
        assert_eq!(reports(&mut rx), Vec::new(), "nothing is sent for either");
        assert_eq!(rig.saved(tenant), (Some(old_secret(tenant)), EPOCH));
        // The look, once the work has ended: the kept one alone.
        let kept = ctx.key_orders.kept().unwrap();
        let step = rig.order(&ctx, tenant, &kept, Busy::IDLE, &tx).await;
        assert_eq!(rotated(&step), Some((secret_for("ko-m45-y"), EPOCH + 1)));
        assert_eq!(reports(&mut rx), vec![rotated_report(tenant, "ko-m45-y")]);
        assert_eq!(ctx.key_orders.kept(), None);

        // X kept, then Y once the work has ended: Y at once, X no longer kept.
        let tenant = "ko-m45-b";
        let ctx = rig.ctx(tenant, active());
        let (tx, mut rx) = connection();
        rig.order(&ctx, tenant, "ko-m45-b-x", live, &tx).await;
        assert_eq!(ctx.key_orders.kept().as_deref(), Some("ko-m45-b-x"));
        let step = rig.order(&ctx, tenant, "ko-m45-b-y", Busy::IDLE, &tx).await;
        assert_eq!(rotated(&step), Some((secret_for("ko-m45-b-y"), EPOCH + 1)));
        assert_eq!(reports(&mut rx), vec![rotated_report(tenant, "ko-m45-b-y")]);
        assert_eq!(ctx.key_orders.kept(), None, "X is not kept");
    }

    /// M46 — a kept key order is kept through a disconnect: the loop's next
    /// connection holds it, a delivery of it there while the work lasts keeps
    /// it, and the look carries it out on that connection when the work ends.
    /// A re-spawned loop starts with nothing kept.
    #[tokio::test]
    async fn a_kept_key_order_is_carried_out_on_a_later_connection() {
        let rig = Rig::new("m46", &[("ko-m46", false)]);
        let tenant = "ko-m46";
        let live = Busy {
            work: 1,
            ..Busy::IDLE
        };
        let id = "ko-m46-order";
        let ctx = rig.ctx(tenant, active());
        {
            let (tx, mut rx) = connection();
            rig.order(&ctx, tenant, id, live, &tx).await;
            assert_eq!(reports(&mut rx), Vec::new());
        }
        // The first connection has ended; `run()` keeps the loop's context.
        let ctx = ctx.clone();
        assert_eq!(
            ctx.key_orders.kept().as_deref(),
            Some(id),
            "kept through the disconnect"
        );
        let (tx, mut rx) = connection();
        // The reconcile delivers it again at connect, while the work lasts.
        let step = rig.order(&ctx, tenant, id, live, &tx).await;
        assert_eq!(rotated(&step), None);
        assert_eq!(ctx.key_orders.kept().as_deref(), Some(id));
        assert_eq!(reports(&mut rx), Vec::new());
        // The look on this connection, once the work has ended.
        let step = rig.order(&ctx, tenant, id, Busy::IDLE, &tx).await;
        assert_eq!(rotated(&step), Some((secret_for(id), EPOCH + 1)));
        assert_eq!(
            reports(&mut rx),
            vec![rotated_report(tenant, id)],
            "reported on the later connection"
        );

        assert_eq!(
            rig.ctx(tenant, active()).key_orders.kept(),
            None,
            "a re-spawned loop's handle"
        );
    }

    /// M47 — while kept, the device sends no report: the order stays on the
    /// server's row unanswered, and the reconcile at connect delivers it again
    /// from 120 s after its last delivery (FR-40 P1b). A stop of the daemon
    /// during the wait leaves the device's file as it was and the order to
    /// that delivery.
    #[tokio::test]
    async fn a_kept_key_order_stays_on_the_row() {
        use roomler_ai_remote_control::models::{
            KEY_ROTATION_TRIGGER_CREDENTIAL_ROTATION, KeyRotationReport, KeyRotationRequest,
            REDELIVER_AFTER_SECS, order_in_flight, should_redeliver,
        };

        let rig = Rig::new("m47", &[("ko-m47", false)]);
        let tenant = "ko-m47";
        let ctx = rig.ctx(tenant, active());
        let (tx, mut rx) = connection();
        let id = "ko-m47-order";
        let live = Busy {
            rc_sessions: 1,
            ..Busy::IDLE
        };
        rig.order(&ctx, tenant, id, live, &tx).await;

        let now = bson::DateTime::now();
        // The report the server's row holds from the device, if any.
        let report: Option<KeyRotationReport> = reports(&mut rx).pop().map(|s| KeyRotationReport {
            request_id: s.request_id,
            outcome: s.outcome,
            old_public_key: s.old_public_key,
            new_public_key: s.new_public_key,
            key_epoch: s.key_epoch,
            detail: None,
            reported_at: now,
        });
        assert_eq!(report, None, "no report while kept");
        let delivered = |secs_ago: i64| KeyRotationRequest {
            request_id: id.to_string(),
            requested_by: bson::oid::ObjectId::from_bytes([0; 12]),
            requested_at: bson::DateTime::from_millis(now.timestamp_millis() - 3_600_000),
            trigger: Some(KEY_ROTATION_TRIGGER_CREDENTIAL_ROTATION.to_string()),
            delivered_at: Some(bson::DateTime::from_millis(
                now.timestamp_millis() - secs_ago * 1000,
            )),
            public_key_before: None,
        };
        assert!(
            !should_redeliver(&delivered(REDELIVER_AFTER_SECS - 1), report.as_ref(), now),
            "inside 120 s the delivery is trusted"
        );
        assert!(
            should_redeliver(&delivered(REDELIVER_AFTER_SECS), report.as_ref(), now),
            "delivered again from 120 s"
        );
        assert!(!order_in_flight(
            &delivered(REDELIVER_AFTER_SECS),
            report.as_ref(),
            None,
            now
        ));
        assert_eq!(
            rig.saved(tenant),
            (Some(old_secret(tenant)), EPOCH),
            "nothing on disk"
        );
    }

    /// M48 — an order this loop carried out, delivered again (its report not
    /// yet written when the reconnect's reconcile ran), is answered with the
    /// same report, and is not carried out a second time, live work or not.
    #[tokio::test]
    async fn a_carried_out_key_order_delivered_again_is_answered_again() {
        let rig = Rig::new("m48", &[("ko-m48", false)]);
        let tenant = "ko-m48";
        let ctx = rig.ctx(tenant, active());
        let id = "ko-m48-order";
        let (tx, mut rx) = connection();
        let step = rig.order(&ctx, tenant, id, Busy::IDLE, &tx).await;
        assert_eq!(rotated(&step), Some((secret_for(id), EPOCH + 1)));
        let first = reports(&mut rx);
        assert_eq!(first, vec![rotated_report(tenant, id)]);

        // The reconnect: the same order delivered again, with live work on
        // the host.
        let (tx, mut rx) = connection();
        let live = Busy {
            ssh_connections: 1,
            ..Busy::IDLE
        };
        let step = rig.order(&ctx, tenant, id, live, &tx).await;
        assert_eq!(rotated(&step), None, "no second rotation");
        assert_eq!(reports(&mut rx), first, "the same report again");
        assert_eq!(
            rig.saved(tenant),
            (Some(secret_for(id)), EPOCH + 1),
            "no second save"
        );
        assert_eq!(ctx.key_orders.kept(), None, "nothing kept");
        assert_eq!(ctx.key_orders.carried("ko-m48-another"), None);
    }

    /// M62 — a key order while another run holds the one-row lock: nothing
    /// is minted, saved or reported, the device's ceiling is not spent, and
    /// the order is kept on the loop, whatever its key-order handle. Once the
    /// lock is free, the loop's retry carries it out once: one key change and
    /// one `rotated`, and nothing kept after it.
    #[tokio::test]
    async fn a_key_order_waits_for_the_lock() {
        use crate::one_row::write::testing::{FakeLock, gate};
        let mut rig = Rig::new("m62", &[("ko-m62-a", true), ("ko-m62-b", true)]);
        let lock = FakeLock::new();
        rig.remote_cfg = rig.remote_cfg.clone().with_write_gate(gate(&lock));
        for (tenant, handle) in [("ko-m62-a", active()), ("ko-m62-b", KeyOrders::inert())] {
            let ctx = rig.ctx(tenant, handle);
            let (tx, mut rx) = connection();
            let id = format!("{tenant}-order");
            lock.hold_elsewhere(true);
            let step = rig.order(&ctx, tenant, &id, Busy::IDLE, &tx).await;
            assert_eq!(
                reports(&mut rx),
                Vec::new(),
                "{tenant}: nothing is sent while held"
            );
            assert_eq!(rotated(&step), None, "{tenant}: the connection stays");
            assert_eq!(
                rig.saved(tenant),
                (Some(old_secret(tenant)), EPOCH),
                "{tenant}: nothing saved"
            );
            assert_eq!(
                ctx.write_kept.kept().as_deref(),
                Some(id.as_str()),
                "{tenant}: kept"
            );
            // The retry while still held keeps it, and sends nothing.
            let step = rig.order(&ctx, tenant, &id, Busy::IDLE, &tx).await;
            assert_eq!(rotated(&step), None);
            assert_eq!(reports(&mut rx), Vec::new());

            lock.hold_elsewhere(false);
            let kept = ctx.write_kept.kept().unwrap();
            let step = rig.order(&ctx, tenant, &kept, Busy::IDLE, &tx).await;
            assert_eq!(
                rotated(&step),
                Some((secret_for(&id), EPOCH + 1)),
                "{tenant}: carried out once free, the ceiling unspent"
            );
            assert_eq!(rig.saved(tenant), (Some(secret_for(&id)), EPOCH + 1));
            assert_eq!(reports(&mut rx), vec![rotated_report(tenant, &id)]);
            assert_eq!(
                ctx.write_kept.kept(),
                None,
                "{tenant}: nothing kept after it"
            );
            assert_eq!(
                lock.alive.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "let go"
            );
        }
    }
}

#[cfg(test)]
mod one_row_write_tests {
    //! FR-155 P3b (D2) — the pushed config on root's daemon on a Mac while
    //! another run holds the one-row lock. On fakes: a config in a temp
    //! folder, the lock as a stand-in, the server as a channel.
    use super::*;
    use crate::one_row::write::RETRY_EVERY;
    use crate::one_row::write::testing::{FakeLock, gate};
    use roomler_ai_remote_control::models::{ConfigOutcome, DesiredConfig};

    /// Every config report sent so far: its revision and outcome.
    fn statuses(rx: &mut mpsc::Receiver<ClientMsg>) -> Vec<(u64, ConfigOutcome)> {
        let mut sent = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let ClientMsg::ConfigStatus {
                revision, outcome, ..
            } = msg
            {
                sent.push((revision, outcome));
            }
        }
        sent
    }

    fn exec(on: bool) -> DesiredConfig {
        DesiredConfig {
            exec_enabled: Some(on),
            ..DesiredConfig::default()
        }
    }

    /// M63 — a push while another run holds the one-row lock: one that
    /// matches the file is answered `noop` at once; one that differs is not
    /// answered and writes nothing, and the newest such push is written and
    /// answered `applied` once the lock is free, the older one never.
    #[tokio::test(start_paused = true)]
    async fn a_push_that_matches_is_answered_while_the_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.exec_enabled = false;
        cfg.ssh_enabled = false;
        crate::config::save(&path, &cfg).unwrap();
        let lock = FakeLock::new();
        let svc = crate::remote_config::RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            true,
        )
        .with_write_gate(gate(&lock));
        let (tx, mut rx) = mpsc::channel(16);
        lock.hold_elsewhere(true);
        let before = std::fs::read(&path).unwrap();

        answer_config_push(&svc, 1, &exec(false), &tx).await;
        assert_eq!(
            statuses(&mut rx),
            [(1, ConfigOutcome::Noop)],
            "a match is answered at once"
        );

        answer_config_push(&svc, 2, &exec(true), &tx).await;
        let newest = DesiredConfig {
            exec_enabled: Some(true),
            ssh_enabled: Some(true),
            ..DesiredConfig::default()
        };
        answer_config_push(&svc, 3, &newest, &tx).await;
        tokio::time::sleep(RETRY_EVERY * 3).await;
        assert_eq!(
            statuses(&mut rx),
            [],
            "a difference is not answered while held"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before, "nothing written");

        lock.hold_elsewhere(false);
        tokio::time::sleep(RETRY_EVERY * 2).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        let back = crate::config::load(&path).unwrap();
        assert!(
            back.exec_enabled && back.ssh_enabled,
            "the newest push is written"
        );
        assert_eq!(
            statuses(&mut rx),
            [(3, ConfigOutcome::Applied)],
            "and answered, once"
        );
        assert_eq!(
            lock.alive.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "let go"
        );
    }
}

/// #4774 — a connection that the server's `rc:goodbye` ended closes its socket
/// with a close frame before the loop leaves, whatever the reason, and the loop
/// leaves with the error it always did.
#[cfg(test)]
mod goodbye_close_tests {
    use super::{
        AgentCloseReason, ConnectError, Duration, Message, WS_SEND_TIMEOUT, Ws, end_on_goodbye,
    };
    use futures::StreamExt;
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    /// Every reason a goodbye carries.
    const REASONS: [AgentCloseReason; 3] = [
        AgentCloseReason::AgentDeleted,
        AgentCloseReason::PolicyRejected,
        AgentCloseReason::ReplacedByNewerConnection,
    ];

    /// The goodbye's text, as the server sent it.
    const WORDS: &str = "the server's words";

    /// A connected pair on loopback: the daemon's end, then the far end.
    pub(super) async fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (near, far) = tokio::join!(TcpStream::connect(addr), listener.accept());
        (near.unwrap(), far.unwrap().0)
    }

    /// The daemon's control socket over `near`.
    pub(super) async fn control(near: TcpStream) -> Ws {
        WebSocketStream::from_raw_socket(MaybeTlsStream::Plain(near), Role::Client, None).await
    }

    /// Writes to `near` until the kernel takes no more, for good: a write
    /// right after 250 ms of quiet takes nothing. The far end never reads, so
    /// both buffers fill and its window closes. What was still in flight is
    /// acked in the quiet, and the room an ack freed is taken by the next
    /// write; a socket can free room too small to say it is writable. A set
    /// send buffer is not autotuned, so it stays where it was set. The writes
    /// are the socket's own, each a system call: a `try_write` after a
    /// refusal is refused by tokio without one.
    pub(super) async fn fill(near: &TcpStream) {
        let sock = socket2::SockRef::from(near);
        sock.set_send_buffer_size(64 * 1024).unwrap();
        let chunk = vec![0u8; 64 * 1024];
        let mut sent = 0usize;
        loop {
            let before = sent;
            loop {
                match sock.send(&chunk) {
                    Ok(n) => sent += n,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("write failed after {sent} bytes: {e}"),
                }
                assert!(sent < 1 << 30, "the socket never filled");
            }
            if sent == before && sent > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Whether the loop left with the error a goodbye of `reason` always gave.
    fn left_as_before(reason: AgentCloseReason, ended: &ConnectError) -> bool {
        match reason {
            AgentCloseReason::AgentDeleted | AgentCloseReason::PolicyRejected => matches!(
                ended,
                ConnectError::FatalGoodbye { reason: said, message }
                    if *said == reason && message == WORDS
            ),
            AgentCloseReason::ReplacedByNewerConnection => {
                matches!(ended, ConnectError::ReplacedByNewer { message } if message == WORDS)
            }
        }
    }

    /// Whatever the reason, the far end reads a close frame and then the
    /// socket's end, and the loop leaves with the error it always did. Before
    /// #4774 the far end read the end alone, which a pod logs as `kind=eof`.
    #[tokio::test]
    async fn a_goodbye_closes_the_socket_with_a_close_frame_for_every_reason() {
        for reason in REASONS {
            let (near, far) = tcp_pair().await;
            let mut far = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
            let mut ws = control(near).await;
            let ended = end_on_goodbye(&mut ws, reason, WORDS.to_string()).await;
            // The loop's return drops the socket.
            drop(ws);
            let heard = tokio::time::timeout(Duration::from_secs(10), far.next())
                .await
                .unwrap_or_else(|_| panic!("{reason:?}: the far end heard nothing"));
            assert!(
                matches!(heard, Some(Ok(Message::Close(None)))),
                "{reason:?}: the far end read {heard:?}, not a close frame"
            );
            assert!(left_as_before(reason, &ended), "{reason:?}: {ended:?}");
        }
    }

    /// A link that takes no write holds a goodbye's end for `WS_SEND_TIMEOUT`
    /// at most, as it holds a shutdown's, and the loop leaves with the same
    /// error. The far end never reads, so the buffers are full before the
    /// goodbye and the close cannot go out.
    #[tokio::test]
    async fn a_goodbye_on_a_socket_that_takes_no_write_ends_within_the_send_bound() {
        for reason in REASONS {
            let (near, far) = tcp_pair().await;
            fill(&near).await;
            let mut ws = control(near).await;
            // The clock moves only while the send waits, so what it reads
            // is the send's hold, to the bound.
            tokio::time::pause();
            let start = tokio::time::Instant::now();
            let ended = end_on_goodbye(&mut ws, reason, WORDS.to_string()).await;
            let held = start.elapsed();
            tokio::time::resume();
            assert!(
                held >= WS_SEND_TIMEOUT,
                "{reason:?}: the end took {held:?}, so no close waited on the full socket"
            );
            assert!(
                held < WS_SEND_TIMEOUT + Duration::from_secs(1),
                "{reason:?}: held for {held:?}, past the bound"
            );
            assert!(left_as_before(reason, &ended), "{reason:?}: {ended:?}");
            drop(far);
        }
    }

    /// The goodbye arm (`handle_server_msg`) ends the session peers, the
    /// tunnel peers and, for a removal, the setups, in the order it always
    /// did, and then leaves through `end_on_goodbye`.
    #[test]
    fn the_goodbye_arm_ends_its_peers_then_leaves_through_end_on_goodbye() {
        let code: String = include_str!("signaling.rs")
            .split("\nmod tests {")
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        let start = "ServerMsg::Goodbye{reason,message}=>{";
        assert_eq!(code.matches(start).count(), 1, "one goodbye arm");
        let (_, arm) = code.split_once(start).unwrap();
        let (arm, _) = arm
            .split_once("returnErr(end_on_goodbye(ws,reason,message).await);")
            .expect("the arm leaves through end_on_goodbye");
        let mut at = 0;
        for step in [
            "peers.end_connection(ConnExit::Goodbye).await;",
            "close_all_tunnel_peers(tunnel_peers,ConnExit::Goodbye).await;",
            "kept_quic_peers.end_all(tunnel_quic_peers,ConnExit::Goodbye);",
            "close_all_tunnel_quic_peers(tunnel_quic_peers).await;",
            "if!matches!(reason,AgentCloseReason::ReplacedByNewerConnection){setups.clear();}",
        ] {
            let found = arm[at..]
                .find(step)
                .unwrap_or_else(|| panic!("{step} is not after the step before it"));
            at += found + step.len();
        }
    }
}

/// #4780 — every end the daemon chooses closes the control socket through
/// `close_control_socket`, a key rotation's among them. The close reaches the
/// far end ahead of the socket's end, behind bytes the far end has not
/// acknowledged and with input the daemon has not read, and the loop leaves
/// with the error it always did.
#[cfg(test)]
mod control_close_tests {
    use super::goodbye_close_tests::{control, fill, tcp_pair};
    use super::{
        AgentCloseReason, CLOSE_ANSWER_WITHIN, ConnectError, Duration, Message, WS_SEND_TIMEOUT,
        Ws, close_control_socket, end_on_goodbye, end_on_key_rotation, send_frame,
    };
    use futures::{SinkExt, StreamExt};
    use std::task::Poll;
    use tokio::net::TcpStream;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::Role;

    /// The new key and its epoch, as the rotation's arm hands them on.
    const SECRET: &str = "the new key";
    const EPOCH: u32 = 7;

    /// The goodbye's text, as the server sent it.
    const WORDS: &str = "the server's words";

    /// The data frames the daemon writes before its end, and the size of
    /// each: many times what the far end's window takes, and far less than
    /// what the daemon's send buffer holds.
    const FRAMES: usize = 4;
    const FRAME: usize = 16 * 1024;

    /// An end that sends a close.
    #[derive(Clone, Copy, Debug)]
    enum End {
        /// A shutdown, a sleep and the polled re-key: the close, as their arms
        /// write it.
        Close,
        /// A goodbye, for this reason.
        Goodbye(AgentCloseReason),
        /// A key rotation.
        KeyRotation,
    }

    /// Every end that sends a close, each goodbye's reason among them.
    const ENDS: [End; 5] = [
        End::Close,
        End::Goodbye(AgentCloseReason::AgentDeleted),
        End::Goodbye(AgentCloseReason::PolicyRejected),
        End::Goodbye(AgentCloseReason::ReplacedByNewerConnection),
        End::KeyRotation,
    ];

    impl End {
        /// The end, as the loop runs it, and the error it leaves with.
        async fn run(self, ws: &mut Ws) -> Option<ConnectError> {
            match self {
                End::Close => {
                    close_control_socket(ws).await;
                    None
                }
                End::Goodbye(reason) => Some(end_on_goodbye(ws, reason, WORDS.to_string()).await),
                End::KeyRotation => Some(end_on_key_rotation(ws, SECRET.to_string(), EPOCH).await),
            }
        }

        /// Whether the loop left with the error this end always gave.
        fn left_as_before(self, ended: &Option<ConnectError>) -> bool {
            match (self, ended) {
                (End::Close, None) => true,
                (End::Goodbye(reason), Some(ended)) => match reason {
                    AgentCloseReason::AgentDeleted | AgentCloseReason::PolicyRejected => matches!(
                        ended,
                        ConnectError::FatalGoodbye { reason: said, message }
                            if *said == reason && message == WORDS
                    ),
                    AgentCloseReason::ReplacedByNewerConnection => {
                        matches!(ended, ConnectError::ReplacedByNewer { message } if message == WORDS)
                    }
                },
                (End::KeyRotation, Some(ended)) => rotated(ended),
                _ => false,
            }
        }
    }

    /// Whether the loop left with the error that carries the new key.
    fn rotated(ended: &ConnectError) -> bool {
        matches!(
            ended,
            ConnectError::KeyRotated { secret_base64, key_epoch }
                if secret_base64 == SECRET && *key_epoch == EPOCH
        )
    }

    /// The far end as a server that reads: every frame it reads, in order,
    /// to the socket's end, and the error that ended it, if one did.
    async fn read_to_the_end(mut far: WebSocketStream<TcpStream>) -> Vec<Result<Message, String>> {
        let mut heard = Vec::new();
        while let Some(frame) = far.next().await {
            let failed = frame.is_err();
            heard.push(frame.map_err(|e| e.to_string()));
            if failed {
                break;
            }
        }
        heard
    }

    /// A connected pair on loopback whose far end takes a few KiB before its
    /// window closes, and whose daemon's end holds every frame a cell writes:
    /// the daemon's end, then the far end. An accepted socket takes its
    /// receive buffer from the listener, set before the handshake, so its
    /// window is small from the first segment; a set buffer is not autotuned.
    async fn a_pair_with_a_small_window() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        socket2::SockRef::from(&listener)
            .set_recv_buffer_size(4 * 1024)
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (near, far) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let near = near.unwrap();
        socket2::SockRef::from(&near)
            .set_send_buffer_size(256 * 1024)
            .unwrap();
        (near, far.unwrap().0)
    }

    /// A key rotation's end: the far end, a server that reads, reads a close
    /// frame and then the socket's end, and the loop leaves with the error
    /// that carries the new key. Without the close the far end reads the end
    /// alone, which a pod logs as `kind=eof`.
    #[tokio::test]
    async fn a_key_rotation_closes_the_socket_with_a_close_frame() {
        let (near, far) = tcp_pair().await;
        let far = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
        let reader = tokio::spawn(read_to_the_end(far));
        let mut ws = control(near).await;
        let ended = end_on_key_rotation(&mut ws, SECRET.to_string(), EPOCH).await;
        // The loop's return drops the socket.
        drop(ws);
        let heard = tokio::time::timeout(Duration::from_secs(10), reader)
            .await
            .expect("the far end reached the socket's end")
            .unwrap();
        assert!(
            matches!(heard.as_slice(), [Ok(Message::Close(None))]),
            "the far end read {heard:?}, not a close frame and then the socket's end"
        );
        assert!(rotated(&ended), "{ended:?}");
    }

    /// A link that takes no write holds a key rotation's end for
    /// `WS_SEND_TIMEOUT` at most, as it holds every other end, and the loop
    /// leaves with the same error. The far end never reads, so the buffers are
    /// full before the end and the close cannot go out.
    #[tokio::test]
    async fn a_key_rotation_on_a_socket_that_takes_no_write_ends_within_the_send_bound() {
        let (near, far) = tcp_pair().await;
        fill(&near).await;
        let mut ws = control(near).await;
        // The clock moves only while the end waits, so what it reads is the
        // end's hold, to the bound.
        tokio::time::pause();
        let start = tokio::time::Instant::now();
        let ended = end_on_key_rotation(&mut ws, SECRET.to_string(), EPOCH).await;
        let held = start.elapsed();
        tokio::time::resume();
        assert!(
            held >= WS_SEND_TIMEOUT,
            "the end took {held:?}, so no close waited on the full socket"
        );
        assert!(
            held < WS_SEND_TIMEOUT + Duration::from_secs(1),
            "held for {held:?}, past the bound"
        );
        assert!(rotated(&ended), "{ended:?}");
        drop(far);
    }

    /// The issue's second criterion, for every end that sends a close. The far
    /// end reads nothing until the daemon's end has written its close: its
    /// window closes on the first few KiB, so the close waits in the daemon's
    /// kernel behind bytes the far end has not acknowledged, and a frame of
    /// the far end's waits unread in the daemon's. A socket dropped so is
    /// reset (on Linux and on Windows), and the reset discards the close with
    /// the bytes ahead of it. Read to the server's answer, the far end reads
    /// every byte ahead of the close, then the close, and the loop leaves with
    /// the error it always did. A Mac's kernel closes such a socket without a
    /// reset, so there the close arrives either way.
    #[tokio::test]
    async fn a_close_behind_unacknowledged_bytes_reaches_the_far_end_with_input_unread() {
        for end in ENDS {
            let (near, far) = a_pair_with_a_small_window().await;
            let mut far = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
            // What the daemon has not read when its end comes, in its kernel
            // before the end.
            far.send(Message::text("unread")).await.unwrap();
            near.readable().await.unwrap();
            let mut ws = control(near).await;
            for _ in 0..FRAMES {
                send_frame(&mut ws, Message::binary(vec![7u8; FRAME]))
                    .await
                    .unwrap();
            }
            let (go, told) = tokio::sync::oneshot::channel::<()>();
            let reader = tokio::spawn(async move {
                let _ = told.await;
                read_to_the_end(far).await
            });
            let mut go = Some(go);
            let ended = {
                let mut ending = std::pin::pin!(end.run(&mut ws));
                match futures::poll!(ending.as_mut()) {
                    Poll::Ready(ended) => ended,
                    // The close is written and the end waits: the far end
                    // reads now.
                    Poll::Pending => {
                        if let Some(go) = go.take() {
                            let _ = go.send(());
                        }
                        ending.await
                    }
                }
            };
            // The loop's return drops the socket; an end that did not wait
            // has the far end read after it.
            drop(ws);
            if let Some(go) = go.take() {
                let _ = go.send(());
            }
            let heard = tokio::time::timeout(Duration::from_secs(10), reader)
                .await
                .unwrap_or_else(|_| panic!("{end:?}: the far end never reached the socket's end"))
                .unwrap();
            let ahead = heard
                .iter()
                .take_while(|frame| matches!(frame, Ok(Message::Binary(_))))
                .count();
            assert_eq!(
                ahead,
                FRAMES,
                "{end:?}: the far end read {ahead} of the {FRAMES} frames ahead of the close, then {:?}",
                heard.get(ahead)
            );
            assert!(
                matches!(heard.get(FRAMES), Some(Ok(Message::Close(None)))),
                "{end:?}: after the frames ahead of it, the far end read {:?}, not the close",
                heard.get(FRAMES)
            );
            assert!(end.left_as_before(&ended), "{end:?}: {ended:?}");
        }
    }

    /// A server that never answers holds an end for `CLOSE_ANSWER_WITHIN`
    /// once its close is written, and not past it, and the close is still the
    /// far end's to read once the socket is dropped: nothing was left unread,
    /// so the drop ends the socket after it.
    #[tokio::test]
    async fn an_end_the_server_never_answers_waits_for_the_answer_bound_at_most() {
        for end in ENDS {
            let (near, far) = tcp_pair().await;
            let mut far = WebSocketStream::from_raw_socket(far, Role::Server, None).await;
            let mut ws = control(near).await;
            // The clock moves only while the end waits.
            tokio::time::pause();
            let start = tokio::time::Instant::now();
            let ended = end.run(&mut ws).await;
            let held = start.elapsed();
            tokio::time::resume();
            assert!(
                held >= CLOSE_ANSWER_WITHIN,
                "{end:?}: the end took {held:?}, so it did not wait for an answer"
            );
            assert!(
                held < CLOSE_ANSWER_WITHIN + Duration::from_secs(1),
                "{end:?}: held for {held:?}, past the answer's bound"
            );
            assert!(end.left_as_before(&ended), "{end:?}: {ended:?}");
            // The loop's return drops the socket.
            drop(ws);
            let heard = tokio::time::timeout(Duration::from_secs(10), far.next())
                .await
                .unwrap_or_else(|_| panic!("{end:?}: the far end heard nothing"));
            assert!(
                matches!(heard, Some(Ok(Message::Close(None)))),
                "{end:?}: the far end read {heard:?}, not a close frame"
            );
        }
    }

    /// The rotation's arm (`handle_server_msg`) gives its report 300 ms, ends
    /// the session peers, the tunnel peers, the kept QUIC sessions and the
    /// QUIC map, in the order it always did, and then leaves through
    /// `end_on_key_rotation`. There is one such arm.
    #[test]
    fn the_key_rotation_arm_ends_its_peers_then_leaves_through_end_on_key_rotation() {
        let code = code();
        let start = "ServerMsg::KeyRotate{request_id}=>{";
        assert_eq!(code.matches(start).count(), 1, "one key-rotation arm");
        let (_, arm) = code.split_once(start).unwrap();
        let (arm, _) = arm
            .split_once("returnErr(end_on_key_rotation(ws,secret_base64,key_epoch).await);")
            .expect("the arm leaves through end_on_key_rotation");
        let mut at = 0;
        for step in [
            "tokio::time::sleep(Duration::from_millis(300)).await;",
            "peers.end_connection(ConnExit::KeyRotated).await;",
            "close_all_tunnel_peers(tunnel_peers,ConnExit::KeyRotated).await;",
            "kept_quic_peers.end_all(tunnel_quic_peers,ConnExit::KeyRotated);",
            "close_all_tunnel_quic_peers(tunnel_quic_peers).await;",
        ] {
            let found = arm[at..]
                .find(step)
                .unwrap_or_else(|| panic!("{step} is not after the step before it"));
            at += found + step.len();
        }
    }

    /// Every end that sends a close sends it through `close_control_socket`:
    /// the shutdown, sleep and polled re-key arms as their last step before
    /// they return, and `end_on_goodbye` and `end_on_key_rotation` as their
    /// first. The file's code writes no other close frame, and the helper
    /// writes it before it reads.
    #[test]
    fn every_end_that_sends_a_close_sends_it_through_close_control_socket() {
        let code = code();
        assert_eq!(
            code.matches("Message::Close(None)").count(),
            1,
            "one close frame is written, by close_control_socket"
        );
        assert!(
            code.contains(
                "asyncfnclose_control_socket(ws:&mutWs){letstart=tokio::time::Instant::now();\
                 ifsend_frame(ws,Message::Close(None)).await.is_err(){return;}"
            ),
            "close_control_socket writes the close first"
        );
        for (end, teardown, until) in [
            (
                "a shutdown",
                "peers.end_connection(ConnExit::Shutdown).await;",
                "returnOk(());",
            ),
            (
                "a sleep",
                "peers.end_connection(ConnExit::Sleep).await;",
                "returnOk(());",
            ),
            (
                "the polled re-key",
                "peers.end_connection(ConnExit::Rekey).await;",
                "returnErr(ConnectError::Rekey);",
            ),
        ] {
            let arm = code
                .split(teardown)
                .nth(1)
                .unwrap_or_else(|| panic!("{end}: its teardown"))
                .split(until)
                .next()
                .unwrap();
            assert!(
                arm.ends_with("close_control_socket(&mutws).await;"),
                "{end}: the close is its last step before it returns"
            );
        }
        for end in [
            "asyncfnend_on_goodbye(ws:&mutWs,reason:AgentCloseReason,message:String)\
             ->ConnectError{close_control_socket(ws).await;",
            "asyncfnend_on_key_rotation(ws:&mutWs,secret_base64:String,key_epoch:u32)\
             ->ConnectError{close_control_socket(ws).await;",
        ] {
            assert_eq!(code.matches(end).count(), 1, "{end}");
        }
    }

    /// The file's code without its tests, with every blank taken out, so a
    /// check reads the same however rustfmt wraps a line.
    fn code() -> String {
        include_str!("signaling.rs")
            .split("\nmod tests {")
            .next()
            .unwrap()
            .split_whitespace()
            .collect()
    }
}
