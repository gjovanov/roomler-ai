// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Agent-side `/derp` WebSocket owner (NAT-traversal Phase D, DERP).
//!
//! When DERP is enabled (`ROOMLERD_OVERLAY_DERP=1`) the agent opens ONE
//! persistent WSS to the server's `/derp` relay, registers its WG pubkey, and
//! bridges it to the node's [`DerpMux`]: outbound carrier frames drain to the
//! socket, inbound frames are demuxed by source pubkey to the right peer's
//! [`DerpConn`](tunnel_core::transport::derp::DerpConn). This is the transport
//! the [`RelayCoordinator`](tunnel_core::overlay::relay_link) uses to carry WG
//! between two BOTH-UDP-blocked peers — both dial OUT over TCP/TLS-443, so no
//! UDP is needed anywhere.
//!
//! The mux + this task are created per overlay connection (in
//! [`crate::overlay::maybe_start`]); the task holds only a `Weak<DerpMux>` and
//! owns the outbound receiver, so when the runtime tears down (its strong
//! `Arc<DerpMux>` + all `DerpConn`s drop) the outbound channel closes and this
//! task exits — no leak across the agent's WS reconnects.

use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

use crate::relay_probe::DerpTicketSlot;
use crate::ws_connect::{Credential, Dial};
use tunnel_core::transport::derp::{DerpDrops, DerpMux};

/// Hard upper bound on a single `/derp` connect attempt (mirrors the control
/// WS's `WS_CONNECT_TIMEOUT`): a hung TLS handshake must not stall the backoff.
const DERP_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// FR-18 — ceiling for the `/derp` TCP socket's send buffer. Sized well above
/// the bandwidth-delay product of the paths this carrier actually serves
/// (3 Mbps × 200 ms ≈ 75 KB) so throughput is untouched, and far below the
/// megabytes autotuning would otherwise allow to accumulate as latency.
const DERP_SNDBUF_BYTES: usize = 256 * 1024;

/// Reconnect backoff ceiling. Deliberately LOW: the `/derp` WS is the relay
/// FLOOR — with a force-DERP pin active the pinned pair has no other tier, and
/// (post-#497) its build is withheld for exactly as long as this mux is down.
/// At the old 60 s ceiling a VPN capture pushed attempts to ~90 s spacing
/// (30 s connect timeout + 60 s backoff), so the floor could lag the network's
/// recovery by minutes (field 2026-08-16: multi-minute dark windows on pinned
/// pairs through a Check Point cycle). One TLS dial per 10 s while the path is
/// actually broken is noise; a fast floor restoration is the whole point.
const DERP_BACKOFF_MAX: Duration = Duration::from_secs(10);
/// Keepalive Ping cadence on the established `/derp` WS. An idle DERP socket
/// is legitimately silent (frames only flow while a both-UDP-blocked pair is
/// relaying), so WITHOUT our own pings the RX deadline below would false-fire
/// on healthy idle links. The server auto-pongs, giving a healthy link an
/// inbound frame at least this often.
const DERP_KEEPALIVE: Duration = Duration::from_secs(25);
/// Receive-liveness deadline (3 keepalive periods + margin). Same rationale
/// as `signaling::WS_RX_DEADLINE`: a TLS-inspecting corp middlebox keeps
/// ACKing our pings after its upstream leg died, so send-success proves
/// nothing — reconnect must key on frames RECEIVED.
const DERP_RX_DEADLINE: Duration = Duration::from_secs(80);
/// #3530 — how quiet the `/derp` WS gets while the loop runs: a keepalive whose
/// pong was not read yet, and the period before it. A silence past the RX
/// deadline that a late keepalive tick covers but for this slack is the
/// agent's own pause ([`tunnel_core::frozen::did_not_run_for`]).
const DERP_QUIET_WHILE_RUNNING: Duration = Duration::from_secs(2 * DERP_KEEPALIVE.as_secs());

/// FR-18 — request the [`DERP_SNDBUF_BYTES`] ceiling on the socket under the
/// (possibly TLS-wrapped) WebSocket. Best-effort by design: an OS may clamp or
/// ignore the request, and a carrier that works with a big buffer must not fail
/// to start because we could not shrink it.
///
/// AC4 — so the size is read back, and one line says what the kernel holds. A
/// set that returns `Ok` proves only that the OS took the call: Linux clamps at
/// `net.core.wmem_max` without an error, and before Linux 6.18 that defaults to
/// 212992, below the request.
fn cap_send_buffer(
    ws: &tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    relay: &str,
) -> SndbufCap {
    use tokio_tungstenite::MaybeTlsStream;
    let cap = match ws.get_ref() {
        MaybeTlsStream::Plain(s) => cap_tcp(s, DERP_SNDBUF_BYTES),
        MaybeTlsStream::Rustls(s) => cap_tcp(s.get_ref().0, DERP_SNDBUF_BYTES),
        // `MaybeTlsStream` is `#[non_exhaustive]`; an unknown wrapper just
        // keeps the OS default rather than blocking the connection.
        _ => SndbufCap::NoSocket,
    };
    cap.log(relay, DERP_SNDBUF_BYTES);
    cap
}

/// Ask for `requested` on `tcp`, then read back what the kernel holds.
fn cap_tcp(tcp: &tokio::net::TcpStream, requested: usize) -> SndbufCap {
    let sock = socket2::SockRef::from(tcp);
    let set = sock.set_send_buffer_size(requested);
    SndbufCap::read_back(
        requested,
        set,
        sock.send_buffer_size(),
        KERNEL_DOUBLES_SNDBUF,
    )
}

/// FR-18 AC4 — Linux doubles a `SO_SNDBUF` request for its own bookkeeping,
/// and `getsockopt` returns the doubled figure (socket(7); `sk_setsockopt` in
/// `net/core/sock.c`). Windows and macOS return the size in force.
const KERNEL_DOUBLES_SNDBUF: bool = cfg!(target_os = "linux");

/// FR-18 AC4 — how the cap on one `/derp` socket ended, as
/// `getsockopt(SO_SNDBUF)` reads it back after the set, in the request's units.
///
/// One read, straight after the set, is the size the connection keeps: on all
/// three OSes the set turns that socket's send-buffer autotuning off (Linux
/// sets `SOCK_SNDBUF_LOCK`; on Windows, dynamic send buffering "is enabled
/// unless an application sets the SO_SNDBUF socket option"; XNU clears
/// `SB_AUTOSIZE`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum SndbufCap {
    /// The kernel holds the size asked for.
    Applied(usize),
    /// It holds less, and the set still returned `Ok`: Linux clamps at
    /// `net.core.wmem_max`, and Winsock "can succeed even if the implementation
    /// did not provide the whole amount requested". A tighter cap is still a cap.
    Clamped(usize),
    /// It holds more than asked: the cap did not take.
    Exceeded(usize),
    /// The OS refused the request. It keeps its own size, when that reads back.
    Refused { kept: Option<usize>, error: String },
    /// The set took, but the size could not be read back.
    Unread { error: String },
    /// No TCP socket under the WebSocket to cap (an unknown TLS wrapper).
    NoSocket,
}

impl SndbufCap {
    /// Judge a set by what `getsockopt` `reported` after it. `doubles`: this
    /// kernel reports twice the size in force ([`KERNEL_DOUBLES_SNDBUF`]).
    fn read_back(
        requested: usize,
        set: std::io::Result<()>,
        reported: std::io::Result<usize>,
        doubles: bool,
    ) -> Self {
        use std::cmp::Ordering;
        let in_force = |r: usize| if doubles { r / 2 } else { r };
        match (set, reported) {
            (Err(e), reported) => Self::Refused {
                kept: reported.ok().map(in_force),
                error: e.to_string(),
            },
            (Ok(()), Err(e)) => Self::Unread {
                error: e.to_string(),
            },
            (Ok(()), Ok(r)) => {
                let applied = in_force(r);
                match applied.cmp(&requested) {
                    Ordering::Equal => Self::Applied(applied),
                    Ordering::Less => Self::Clamped(applied),
                    Ordering::Greater => Self::Exceeded(applied),
                }
            }
        }
    }

    /// The connect's line: INFO while the kernel holds the cap or a tighter
    /// one, WARN when it does not. Every message opens "overlay derp: send
    /// buffer", so one grep reads a host's log.
    fn log(&self, relay: &str, requested: usize) {
        match self {
            Self::Applied(applied) => info!(
                %relay,
                requested,
                applied,
                clamped = false,
                "overlay derp: send buffer capped — the kernel holds the requested size (FR-18)"
            ),
            Self::Clamped(applied) => info!(
                %relay,
                requested,
                applied,
                clamped = true,
                "overlay derp: send buffer capped below the request — the OS clamped it \
                 (FR-18; on Linux, net.core.wmem_max)"
            ),
            Self::Exceeded(applied) => warn!(
                %relay,
                requested,
                applied,
                clamped = false,
                "overlay derp: send buffer not capped — the kernel holds more than requested (FR-18)"
            ),
            Self::Refused { kept, error } => warn!(
                %relay,
                requested,
                applied = *kept,
                %error,
                "overlay derp: send buffer cap refused — the OS keeps its own size (FR-18)"
            ),
            Self::Unread { error } => warn!(
                %relay,
                requested,
                %error,
                "overlay derp: send buffer cap set but not read back — the size in force is unknown \
                 (FR-18)"
            ),
            Self::NoSocket => warn!(
                %relay,
                requested,
                "overlay derp: send buffer left at the OS default — unrecognised TLS wrapper (FR-18)"
            ),
        }
    }
}

/// FR-148 D52 — the keepalive tick's drop line for one `/derp` socket: every
/// drop its mux counts ([`DerpDrops`]), as lifetime counts and as the moves
/// since the line before. [`DropLine::due`] is the change gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DropLine {
    now: DerpDrops,
    last: DerpDrops,
}

impl DropLine {
    /// The line to write when ANY of the four counts moved since the `last`
    /// one reported, and `None` while none did: a carrier that drops nothing
    /// stays silent. The counts only rise (the mux's, for its life), so a
    /// difference is a move.
    fn due(now: DerpDrops, last: DerpDrops) -> Option<Self> {
        (now != last).then_some(Self { now, last })
    }

    /// The line, at INFO, at most once a tick. It replaces FR-18's shed line
    /// (`shed stale carrier frames`) and keeps that line's two fields with
    /// their meaning: `dropped_stale` is the stale count, and `since_last`
    /// is its move. Each other cause writes its count and its move as
    /// `dropped_<cause>` and `<cause>_since_last`, so one line tells which
    /// drop moved: the writer's stale shed or the full queue on the way out,
    /// a full consumer or a missing route on the way in.
    fn log(&self, relay: &str) {
        let (now, last) = (self.now, self.last);
        info!(
            %relay,
            dropped_stale = now.stale,
            since_last = now.stale.saturating_sub(last.stale),
            dropped_full = now.full,
            full_since_last = now.full.saturating_sub(last.full),
            dropped_backpressure = now.backpressure,
            backpressure_since_last = now.backpressure.saturating_sub(last.backpressure),
            dropped_unrouted = now.unrouted,
            unrouted_since_last = now.unrouted.saturating_sub(last.unrouted),
            "overlay derp: carrier frames dropped (stale, full, backpressure, unrouted)"
        );
    }
}

/// Derive the `/derp` WSS URL from the control `ws_url` (`wss://host/ws`).
fn derp_url_from_ws(ws_url: &str) -> String {
    match ws_url.strip_suffix("/ws") {
        Some(base) => format!("{base}/derp"),
        // An operator override that isn't `/ws`-suffixed: swap the last segment.
        None => match ws_url.rsplit_once('/') {
            Some((base, _)) => format!("{base}/derp"),
            None => format!("{ws_url}/derp"),
        },
    }
}

/// The central `/derp` URL for one dial. S6 — `tid` = tenant-affinity key for
/// the front LB. DERP relays are pod-local, so both mesh peers must land on
/// the SAME pod; hashing every /derp socket by tenant guarantees it. Pre-S6
/// servers ignore the param. #3656 — the token is not in it: it rides the
/// dial's `Authorization` header (`ws_connect::dial`).
fn central_url(derp_base: &str, tenant_id: &str) -> String {
    format!(
        "{derp_base}?role=agent&tid={}",
        crate::signaling::urlencode(tenant_id)
    )
}

/// FR-103 — the central dial, built per ATTEMPT from the live token: the WS
/// owner outlives the connection that spawned it, and a dial fixed at spawn
/// would keep presenting a token renewed since.
///
/// #2512 — and NO dial while the control socket's verdict on that token is
/// "refused" (`TokenSlot::is_refused`): a dial then is a request the server
/// will only 401, and a device whose row was gone re-dialled every 10 s,
/// forever. `run` backs off (≤ `DERP_BACKOFF_MAX`) and asks again, so a new
/// token or the socket's next accepted upgrade brings the carrier back within
/// one step. ⚠️ Never this dialer's own 401: `/derp` answers 401 for ANY
/// lookup error, so a dialer that believed it would drop every device's DERP
/// floor on one database wobble.
fn central_url_per_attempt(
    ws_url: &str,
    token: crate::token_slot::TokenSlot,
    tenant_id: &str,
) -> Box<dyn Fn() -> Option<Dial> + Send> {
    let url = central_url(&derp_url_from_ws(ws_url), tenant_id);
    Box::new(move || {
        if token.is_refused() {
            return None;
        }
        Some(Dial {
            url: url.clone(),
            credential: Credential::token(token.get()),
        })
    })
}

/// Spawn the persistent `/derp` WS owner for this overlay connection. `ws_url`
/// is the control WS URL (`cfg.ws_url()`); the enrollment's agent token
/// authenticates exactly like the control WS (`role=agent`). Holds a `Weak` to
/// `mux` and owns `outbound_rx`, so it exits when the runtime tears the mux
/// down.
pub fn spawn(
    ws_url: &str,
    token: crate::token_slot::TokenSlot,
    tenant_id: &str,
    mux: &Arc<DerpMux>,
    outbound_rx: mpsc::Receiver<tunnel_core::transport::derp::OutboundFrame>,
) {
    let reg_frame = mux.registration_frame();
    let weak = Arc::downgrade(mux);
    tokio::spawn(run(
        "central".to_string(),
        central_url_per_attempt(ws_url, token, tenant_id),
        reg_frame,
        weak,
        outbound_rx,
        crate::ws_connect::FlatRedial::from_config(),
        DERP_LADDER_PROVEN_AFTER,
    ));
}

/// Multi-region DERP: like [`spawn`] but for a REGIONAL relay authenticated by
/// an admission ticket. The dial is rebuilt per connect attempt from the ticket
/// slot, so a refreshed ticket takes effect on the next reconnect; while the
/// slot is empty the owner just backs off (ticket still in flight). #3656 —
/// the ticket rides the dial's `Authorization` header, never the URL.
pub fn spawn_regional(
    derp_url: &str,
    ticket_slot: DerpTicketSlot,
    tenant_id: &str,
    mux: &Arc<DerpMux>,
    outbound_rx: mpsc::Receiver<tunnel_core::transport::derp::OutboundFrame>,
) {
    let sep = if derp_url.contains('?') { '&' } else { '?' };
    let url = format!(
        "{derp_url}{sep}tid={}",
        crate::signaling::urlencode(tenant_id)
    );
    // Host part only, as it always was.
    let label = derp_url
        .trim_start_matches("wss://")
        .trim_start_matches("ws://")
        .split(['/', '?'])
        .next()
        .unwrap_or(derp_url)
        .to_string();
    let reg_frame = mux.registration_frame();
    let weak = Arc::downgrade(mux);
    tokio::spawn(run(
        label,
        Box::new(move || {
            let ticket = ticket_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|(t, _)| t.clone())?;
            Some(Dial {
                url: url.clone(),
                credential: Credential::ticket(ticket),
            })
        }),
        reg_frame,
        weak,
        outbound_rx,
        // FR-28 — no pod rolls under a regional relay: its ladder stays as it is.
        crate::ws_connect::FlatRedial::off(),
        DERP_LADDER_PROVEN_AFTER,
    ));
}

async fn run(
    relay: String,
    dial_for_attempt: Box<dyn Fn() -> Option<Dial> + Send>,
    reg_frame: Vec<u8>,
    mux: Weak<DerpMux>,
    mut outbound_rx: mpsc::Receiver<tunnel_core::transport::derp::OutboundFrame>,
    mut flat_redial: crate::ws_connect::FlatRedial,
    proven_after: Duration,
) {
    // FR-18 — resolved once: the queue-age bound is a deployment knob, not a
    // per-frame decision, and re-reading the env per frame would be the hot
    // path of the whole carrier.
    let max_queue_age = tunnel_core::transport::derp::queue_max_age();
    // FR-18, FR-148 D52 — the counts last reported, so the keepalive line is
    // change-gated rather than a line every 25 s on a carrier that dropped
    // nothing. Held across reconnects, as the mux's counts are.
    let mut last_reported = DerpDrops::default();
    let mut backoff = Duration::from_secs(1);
    loop {
        // The mux is gone (runtime torn down) ⇒ stop reconnecting.
        if mux.upgrade().is_none() {
            debug!(%relay, "overlay derp: mux dropped; stopping /derp WS owner");
            return;
        }
        // Regional relays: no admission ticket cached yet — back off and
        // retry (the signaling loop fills the slot within seconds). #2512 —
        // the central relay: the server refuses this enrollment's token, as
        // the control socket heard it (`central_url_per_attempt`).
        let Some(dial) = dial_for_attempt() else {
            debug!(
                %relay,
                "overlay derp: no usable credential (no admission ticket yet, or the server \
                 refuses this enrollment's token); delaying connect"
            );
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(DERP_BACKOFF_MAX);
            continue;
        };
        // #2187 — the relay's address comes from `ctl_dns`, as the control WS's does.
        // #3656 — the credential in a header, with the one-time query fallback.
        match crate::ws_connect::dial(&dial, DERP_CONNECT_TIMEOUT).await {
            Ok(Ok((ws, _))) => 'session: {
                // #4802 — the accept leaves the ladder where it stood; the end decides.
                let connected_at = std::time::Instant::now();
                // FR-18 — bound the KERNEL's send buffer too. Shedding stale
                // frames above is pointless if a frame we did choose to send
                // then sits for seconds in a socket buffer the age check can no
                // longer reach: Windows autotuning happily grows this into the
                // megabytes, which at a 3 Mbps relay is multiple seconds of
                // committed latency. The BDP of these paths is tens of KB
                // (3 Mbps × 200 ms ≈ 75 KB), so this cap costs no throughput.
                cap_send_buffer(&ws, &relay);
                let (mut tx, mut rx) = ws.split();
                // Register our pubkey as the first frame.
                if tx
                    .send(Message::Binary(reg_frame.clone().into()))
                    .await
                    .is_err()
                {
                    warn!(%relay, "overlay derp: registration send failed; reconnecting");
                    if let Some(m) = mux.upgrade() {
                        m.mark_down();
                    }
                    // #4802 — it never registered: the ladder climbs, below.
                    backoff =
                        ladder_after_session(backoff, false, connected_at.elapsed(), proven_after);
                    break 'session;
                }
                if let Some(m) = mux.upgrade() {
                    m.mark_up();
                } else {
                    return;
                }
                info!(%relay, "overlay derp: /derp WS connected + registered");

                let mut keepalive = tokio::time::interval(DERP_KEEPALIVE);
                keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                keepalive.tick().await; // swallow the immediate first tick
                let mut last_rx = std::time::Instant::now();
                // A5 — resume detection (see signaling.rs RESUME_SKEW_MIN):
                // monotonic timers exclude suspend on Linux and macOS, so a nap
                // leaves a dead socket trusted for up to another RX-deadline
                // window. On Windows QPC counts the sleep, so the RX deadline
                // trips at once instead, as after a freeze (#3530).
                let mut skew_wall = std::time::SystemTime::now();
                let mut skew_mono = std::time::Instant::now();

                // Pump until either half dies (or the mux is torn down).
                loop {
                    tokio::select! {
                        due = keepalive.tick() => {
                            // #3530 — how late this tick came: for at least that
                            // long the loop read nothing, whatever the relay did.
                            let late = due.elapsed();
                            let wall_gap = skew_wall.elapsed().unwrap_or_default();
                            let mono_gap = skew_mono.elapsed();
                            skew_wall = std::time::SystemTime::now();
                            skew_mono = std::time::Instant::now();
                            if wall_gap > mono_gap + std::time::Duration::from_secs(120) {
                                warn!(
                                    %relay,
                                    napped_s = (wall_gap - mono_gap).as_secs(),
                                    "overlay derp: suspend/resume detected — cycling the /derp WS"
                                );
                                break;
                            }
                            if last_rx.elapsed() > DERP_RX_DEADLINE {
                                let silent = last_rx.elapsed();
                                match tunnel_core::frozen::did_not_run_for(
                                    silent,
                                    late,
                                    DERP_QUIET_WHILE_RUNNING,
                                ) {
                                    Some(paused) => warn!(
                                        %relay,
                                        silent_s = silent.as_secs(),
                                        paused_s = paused.as_secs(),
                                        "overlay derp: no inbound frames within the RX deadline, but this \
                                         agent did not run for ~{} s of it (frozen or suspended): the \
                                         silence is its own, not the relay's; reconnecting",
                                        paused.as_secs()
                                    ),
                                    None => warn!(
                                        %relay,
                                        silent_s = silent.as_secs(),
                                        "overlay derp: no inbound frames within the RX deadline — half-open /derp WS; reconnecting"
                                    ),
                                }
                                break;
                            }
                            // FR-18, FR-148 D52 — report the mux's drops on
                            // the keepalive tick, change-gated so a healthy
                            // carrier stays silent. Without a reader a counter
                            // proves nothing in the field: "the carrier shed
                            // stale load" has to be told from "the carrier
                            // stalled" (they look identical from the pump's
                            // side and want opposite responses), and a T3 on
                            // the mesh relay from a drop here, or from none.
                            if let Some(m) = mux.upgrade() {
                                let now = m.drops();
                                if let Some(line) = DropLine::due(now, last_reported) {
                                    line.log(&relay);
                                    last_reported = now;
                                }
                            }
                            if tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                                warn!(%relay, "overlay derp: keepalive ping failed; reconnecting");
                                break;
                            }
                        }
                        out = outbound_rx.recv() => match out {
                            // A carrier frame to relay: [peer_pubkey||payload].
                            Some((queued_at, frame)) => {
                                // FR-18 — shed stale load. A frame that has
                                // already waited longer than its useful life is
                                // worse than nothing: it occupies the wire the
                                // CURRENT frame needs, and by the time it lands
                                // the receiver has moved on. Dropping here is
                                // also what turns the bounded-but-deep queue
                                // into drop-OLDEST semantics — under overload
                                // the writer discards the stale head quickly and
                                // reaches fresh frames, instead of faithfully
                                // delivering 1.8 s of history.
                                //
                                // WG is loss-tolerant by construction, so this
                                // costs a retransmit at worst; the alternative
                                // costs seconds of latency (measured: a single
                                // frame blocked 10.2 s inside the DC send).
                                if let Some(max_age) = max_queue_age
                                    && queued_at.elapsed() > max_age
                                {
                                    if let Some(m) = mux.upgrade() {
                                        m.note_stale_drop();
                                    }
                                    continue;
                                }
                                if tx.send(Message::Binary(frame.into())).await.is_err() {
                                    break;
                                }
                            }
                            // All senders gone ⇒ the mux + every DerpConn dropped
                            // (runtime torn down): we're done for good.
                            None => {
                                debug!(%relay, "overlay derp: outbound closed; /derp WS owner exiting");
                                return;
                            }
                        },
                        inb = rx.next() => match inb {
                            Some(Ok(Message::Binary(data))) => {
                                last_rx = std::time::Instant::now();
                                match mux.upgrade() {
                                    Some(m) => m.deliver(&data[..]),
                                    None => return,
                                }
                            }
                            // Keep the corp middlebox happy; ignore text.
                            Some(Ok(Message::Ping(p))) => {
                                last_rx = std::time::Instant::now();
                                let _ = tx.send(Message::Pong(p)).await;
                            }
                            // Pong (auto-reply to our keepalive) et al. — any
                            // inbound frame proves the link is alive.
                            Some(Ok(_)) => {
                                last_rx = std::time::Instant::now();
                            }
                            Some(Err(_)) | None => break,
                        },
                    }
                }
                if let Some(m) = mux.upgrade() {
                    m.mark_down();
                }
                // #4802 — only a session that lived the bar restarts the
                // ladder. The line names its life and the wait it leaves.
                let lived = connected_at.elapsed();
                backoff = ladder_after_session(backoff, true, lived, proven_after);
                warn!(
                    %relay,
                    lived_ms = lived.as_millis() as u64,
                    wait_ms = backoff.as_millis() as u64,
                    "overlay derp: /derp WS closed; reconnecting"
                );
                // FR-28 — only a socket that lived earns the next outage its
                // flat redials, on #2221's 30 s bar; the ladder's own bar is
                // the relay's shorter one, above.
                flat_redial.connection_ended(lived);
            }
            Ok(Err(e)) => {
                warn!(%relay, %e, "overlay derp: /derp connect failed");
                // FR-28 — the load balancer answered 502: this tenant's pod is
                // rolling. A flat wait, and the ladder stays where it is.
                if let Some(wait) = flat_redial.step(crate::ws_connect::is_lb_502(&e)) {
                    info!(
                        %relay,
                        wait_ms = wait.as_millis() as u64,
                        left = flat_redial.left(),
                        "overlay derp: the load balancer has no pod for this org yet; redialling flat (FR-28)"
                    );
                    tokio::time::sleep(wait).await;
                    continue;
                }
            }
            Err(_) => warn!(%relay, "overlay derp: /derp connect timed out"),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(DERP_BACKOFF_MAX);
    }
}

/// #4802 — how long a `/derp` session has to live, counted from its accepted
/// upgrade, for its end to restart the reconnect ladder: the ladder's own
/// ceiling, [`DERP_BACKOFF_MAX`]. A session that reached it buys back one 1 s
/// wait for 10 s or more of session, about the dial rate the climbed ladder
/// allows anyway. The control socket's 30 s
/// ([`crate::signaling::LADDER_PROVEN_AFTER`]) would climb on a path whose
/// middlebox ends sockets between 10 and 30 s old, and this socket is the
/// floor of exactly the hosts with no other carrier (FR-28).
const DERP_LADDER_PROVEN_AFTER: Duration = DERP_BACKOFF_MAX;

/// #4802 — the step the wait after an accepted `/derp` session takes; the
/// loop then doubles it, as after a failed dial. A session that registered
/// and then lived `proven_after`, counted from its accepted upgrade, proves
/// the path, so the next dial comes 1 s after it. One that ended sooner, or
/// whose registration frame could not be sent however long the send took,
/// keeps the step the ladder stood on: over a run of such sessions the loop
/// dials about once per [`DERP_BACKOFF_MAX`]. #2221's rule for the control
/// socket (`signaling::ladder_after_drop`), with this socket's own bar.
fn ladder_after_session(
    backoff: Duration,
    registered: bool,
    lived: Duration,
    proven_after: Duration,
) -> Duration {
    if registered && lived >= proven_after {
        Duration::from_secs(1)
    } else {
        backoff
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derp_url_swaps_ws_for_derp() {
        assert_eq!(
            derp_url_from_ws("wss://roomler.ai/ws"),
            "wss://roomler.ai/derp"
        );
        assert_eq!(
            derp_url_from_ws("ws://localhost:3000/ws"),
            "ws://localhost:3000/derp"
        );
        // Non-/ws override: swap the last path segment.
        assert_eq!(derp_url_from_ws("wss://host/control"), "wss://host/derp");
    }

    /// FR-103 — a token renewed after the owner was spawned is the one its
    /// next dial carries.
    #[test]
    fn each_dial_carries_the_token_in_use_now() {
        let slot = crate::token_slot::TokenSlot::new("first");
        let dial = central_url_per_attempt("wss://host/ws", slot.clone(), "t1");
        assert_eq!(dial(), Some(central_dial("first")));
        slot.set("renewed".into());
        assert_eq!(dial(), Some(central_dial("renewed")));
    }

    /// The central dial `central_url_per_attempt("wss://host/ws", …, "t1")`
    /// makes with `token`.
    fn central_dial(token: &str) -> Dial {
        Dial {
            url: "wss://host/derp?role=agent&tid=t1".into(),
            credential: Credential::token(token),
        }
    }

    /// #3656 — the central dial's URL names the role and the tenant, never the
    /// token: a request line is what access logs and inspecting proxies record.
    #[test]
    fn the_central_url_carries_no_credential() {
        let slot = crate::token_slot::TokenSlot::new("first");
        let url = central_url_per_attempt("wss://host/ws", slot, "t1")()
            .unwrap()
            .url;
        assert!(!url.contains("token="), "{url}");
        assert!(!url.contains("first"), "{url}");
    }

    /// #3656 — the dialer itself, central and regional: the credential rides
    /// `Authorization: Bearer`, and the URL the front sees holds none. The front
    /// is a newer server that refuses with a verdict, so no dial goes again.
    #[tokio::test]
    async fn every_derp_dial_presents_its_credential_in_a_header() {
        use crate::ws_connect::test_front::{self, Verdict};
        let refused = Verdict::Refuse(
            401,
            Some(roomler_ai_remote_control::upgrade_auth::CHALLENGE_REFUSED),
        );

        let (base, log) = test_front::start(move |_| refused).await;
        let (mux, outbound_rx) = DerpMux::new([5u8; 32]);
        spawn(
            &format!("{base}/ws"),
            crate::token_slot::TokenSlot::new("live-token"),
            "t1",
            &mux,
            outbound_rx,
        );
        let central = test_front::until_seen(&log, 1).await.remove(0);
        assert!(central.uri.starts_with("/derp?"), "{central:?}");
        assert!(!central.uri.contains("token="), "{central:?}");
        assert!(!central.uri.contains("live-token"), "{central:?}");
        assert!(central.uri.contains("role=agent"), "{central:?}");
        assert!(central.uri.contains("tid=t1"), "{central:?}");
        assert_eq!(central.authorization.as_deref(), Some("Bearer live-token"));

        let (base, log) = test_front::start(move |_| refused).await;
        let (mux, outbound_rx) = DerpMux::new([6u8; 32]);
        let ticket: DerpTicketSlot = Arc::new(std::sync::Mutex::new(Some((
            "the-ticket".to_string(),
            u64::MAX,
        ))));
        spawn_regional(&format!("{base}/derp"), ticket, "t1", &mux, outbound_rx);
        let regional = test_front::until_seen(&log, 1).await.remove(0);
        assert!(regional.uri.starts_with("/derp?"), "{regional:?}");
        assert!(!regional.uri.contains("ticket="), "{regional:?}");
        assert!(!regional.uri.contains("the-ticket"), "{regional:?}");
        assert!(regional.uri.contains("tid=t1"), "{regional:?}");
        assert_eq!(regional.authorization.as_deref(), Some("Bearer the-ticket"));
    }

    /// #2512 — while the control socket's verdict on the token is "refused",
    /// the central relay is not dialled at all; the socket's next accepted
    /// upgrade, or a renewed token, brings the dial back.
    #[test]
    fn a_refused_token_is_never_dialled() {
        let slot = crate::token_slot::TokenSlot::new("dead");
        let dial = central_url_per_attempt("wss://host/ws", slot.clone(), "t1");
        assert!(slot.mark_refused("dead"));
        assert_eq!(dial(), None);
        assert!(slot.mark_accepted("dead"));
        assert_eq!(dial(), Some(central_dial("dead")));
        assert!(slot.mark_refused("dead"));
        assert_eq!(dial(), None);
        assert!(slot.set("renewed".into()));
        assert_eq!(dial(), Some(central_dial("renewed")));
    }

    /// The status line and challenge `/derp` refuses a presented token with,
    /// for a gone row and for any lookup error alike. #3656 — the challenge
    /// names an error, so no dialer redials it in the query form; the bare
    /// 401 of a server older than that is `ws_connect`'s to test.
    const REFUSED_TOKEN: &str =
        "401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"roomler\", error=\"invalid_token\"";

    /// A loopback server that refuses every upgrade as `/derp` refuses a token
    /// ([`REFUSED_TOKEN`]). Returns its `ws://…/ws` base and a count of the
    /// dials it has seen.
    async fn refusing_server() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("ws://{}/ws", listener.local_addr().unwrap());
        let dials = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = dials.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let reply = format!(
                        "HTTP/1.1 {REFUSED_TOKEN}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(reply.as_bytes()).await;
                });
            }
        });
        (base, dials)
    }

    fn dialer(
        base: &str,
        slot: &crate::token_slot::TokenSlot,
        mux: &Arc<DerpMux>,
        outbound_rx: mpsc::Receiver<tunnel_core::transport::derp::OutboundFrame>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(run(
            "central".to_string(),
            central_url_per_attempt(base, slot.clone(), "t1"),
            mux.registration_frame(),
            Arc::downgrade(mux),
            outbound_rx,
            crate::ws_connect::FlatRedial::off(),
            DERP_LADDER_PROVEN_AFTER,
        ))
    }

    /// #2512 ⚠️ — the dialer's OWN 401 never parks it. `/derp` answers 401
    /// for ANY lookup error (a Mongo blip included), so a 401 here keeps the
    /// ordinary backoff and the dialer keeps trying: only the control
    /// socket's verdict holds it.
    #[tokio::test]
    async fn a_derp_401_alone_never_parks_the_dialer() {
        let (base, dials) = refusing_server().await;
        let slot = crate::token_slot::TokenSlot::new("live");
        let (mux, outbound_rx) = DerpMux::new([7u8; 32]);
        let task = dialer(&base, &slot, &mux, outbound_rx);
        tokio::time::sleep(Duration::from_millis(3500)).await;
        task.abort();
        let n = dials.load(std::sync::atomic::Ordering::SeqCst);
        // Dials at ~0 s, ~1 s and ~3 s on the 1 s → 2 s backoff.
        assert!(n >= 2, "a 401 must not stop the dialer: {n} dial(s)");
        assert!(!slot.is_refused(), "and it never marks the slot");
    }

    /// #2512 — a refused enrollment's dialer sends nothing, and a renewed
    /// token brings it back on its next step.
    #[tokio::test]
    async fn a_refused_enrollment_dials_nothing_until_its_token_changes() {
        let (base, dials) = refusing_server().await;
        let slot = crate::token_slot::TokenSlot::new("gone");
        assert!(slot.mark_refused("gone"));
        let (mux, outbound_rx) = DerpMux::new([8u8; 32]);
        let task = dialer(&base, &slot, &mux, outbound_rx);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(
            dials.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a refused token is never dialled"
        );
        assert!(slot.set("renewed".into()));
        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        while dials.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "a renewed token is dialled within one backoff step"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        task.abort();
    }

    /// FR-28 — what a scripted front does with one dial.
    #[derive(Clone, Copy)]
    enum Answer {
        /// Refuse the upgrade with this HTTP status line.
        Status(&'static str),
        /// Upgrade, keep the socket this long, then drop it with no close.
        Accept(Duration),
    }

    const LB_502: Answer = Answer::Status("502 Bad Gateway");

    /// FR-28 — the front load balancer in one process: `answer` picks the reply
    /// from the dial's index. Hands back the `ws://…/ws` base and when each dial
    /// arrived, in order.
    async fn scripted_front(
        answer: impl Fn(usize) -> Answer + Send + 'static,
    ) -> (String, Arc<std::sync::Mutex<Vec<std::time::Instant>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("ws://{}/ws", listener.local_addr().unwrap());
        let dials = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = dials.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let n = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(std::time::Instant::now());
                    seen.len() - 1
                };
                let this = answer(n);
                tokio::spawn(async move {
                    match this {
                        Answer::Status(line) => {
                            let mut buf = [0u8; 4096];
                            let _ = s.read(&mut buf).await;
                            let reply = format!(
                                "HTTP/1.1 {line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = s.write_all(reply.as_bytes()).await;
                        }
                        Answer::Accept(keep) => {
                            let ws = tokio_tungstenite::accept_async(s).await;
                            tokio::time::sleep(keep).await;
                            drop(ws);
                        }
                    }
                });
            }
        });
        (base, dials)
    }

    /// FR-28 — the real dialer against `base`, with `flat`. Hold the mux for as
    /// long as it should run: a dropped one stops it.
    fn dialing_with(
        base: &str,
        flat: crate::ws_connect::FlatRedial,
    ) -> (tokio::task::JoinHandle<()>, Arc<DerpMux>) {
        let (mux, outbound_rx) = DerpMux::new([9u8; 32]);
        let slot = crate::token_slot::TokenSlot::new("live");
        let task = tokio::spawn(run(
            "central".to_string(),
            central_url_per_attempt(base, slot, "t1"),
            mux.registration_frame(),
            Arc::downgrade(&mux),
            outbound_rx,
            flat,
            DERP_LADDER_PROVEN_AFTER,
        ));
        (task, mux)
    }

    fn dial_count(dials: &std::sync::Mutex<Vec<std::time::Instant>>) -> usize {
        dials.lock().unwrap().len()
    }

    /// The wait between dial `n` and the one after it.
    fn gap_after(dials: &std::sync::Mutex<Vec<std::time::Instant>>, n: usize) -> Duration {
        let dials = dials.lock().unwrap();
        dials[n + 1] - dials[n]
    }

    /// Hold until `n` dials have arrived; a dialer that stops fails here.
    async fn until_dialled(dials: &std::sync::Mutex<Vec<std::time::Instant>>, n: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while dial_count(dials) < n {
            assert!(
                std::time::Instant::now() < deadline,
                "{} of {n} dials",
                dial_count(dials)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// FR-28 — the roll in one process: the front answers 502 until the
    /// replacement listens, which it does just past the ladder's +3 s dial. That
    /// is the case that costs a socket a whole step in the field, and flat lands
    /// within a second of it. The ladder's own landing is pinned by the next test.
    #[tokio::test]
    async fn flat_lands_within_a_second_of_the_replacement_listening() {
        let listens_at = Duration::from_millis(3200);
        let started = std::time::Instant::now();
        let (base, dials) = scripted_front(move |_| {
            if started.elapsed() < listens_at {
                LB_502
            } else {
                Answer::Accept(Duration::from_secs(60))
            }
        })
        .await;
        let (task, _mux) = dialing_with(&base, crate::ws_connect::FlatRedial::on());
        // Dials at about 0.75 s apart: the replacement has been up for at most
        // 1 s by the landing, with 500 ms of slack for a loaded runner.
        let deadline = started + listens_at + Duration::from_millis(1500);
        let mut landed = None;
        while std::time::Instant::now() < deadline && landed.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let last = dials.lock().unwrap().last().copied();
            landed = last.filter(|t| t.duration_since(started) >= listens_at);
        }
        task.abort();
        assert!(
            landed.is_some(),
            "no dial within 1.5 s of the pod listening: {} dial(s)",
            dial_count(&dials)
        );
    }

    /// FR-28 — off is today: the same front, and the socket waits out the step.
    #[tokio::test]
    async fn off_the_same_roll_waits_out_the_ladder() {
        let listens_at = Duration::from_millis(3200);
        let started = std::time::Instant::now();
        let (base, dials) = scripted_front(move |_| {
            if started.elapsed() < listens_at {
                LB_502
            } else {
                Answer::Accept(Duration::from_secs(60))
            }
        })
        .await;
        let (task, _mux) = dialing_with(&base, crate::ws_connect::FlatRedial::off());
        until_dialled(&dials, 4).await;
        task.abort();
        let dials = dials.lock().unwrap();
        // 0, 1 and 3 s, then the 4 s step: 3.8 s past the pod listening.
        assert_eq!(dials.len(), 4);
        for (i, want) in [0u64, 1000, 3000, 7000].into_iter().enumerate() {
            let at = dials[i].duration_since(started).as_millis() as u64;
            assert!(
                at + 300 >= want && at <= want + 1500,
                "dial {i} at {at} ms, the ladder says {want} ms"
            );
        }
    }

    /// FR-28 — only the load balancer's 502 is flat. A Mongo blip (500), an
    /// unmounted module (503), a node that cannot be reached (504) and a refused
    /// token (401) all keep the ladder, with the switch on.
    #[tokio::test]
    async fn only_a_502_is_redialled_flat() {
        let mut runs = Vec::new();
        for line in [
            REFUSED_TOKEN,
            "500 Internal Server Error",
            "503 Service Unavailable",
            "504 Gateway Time-out",
        ] {
            let (base, dials) = scripted_front(move |_| Answer::Status(line)).await;
            let dialer = dialing_with(&base, crate::ws_connect::FlatRedial::on());
            runs.push((line, dials, dialer));
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        for (line, dials, (task, _mux)) in runs {
            task.abort();
            assert_eq!(
                dial_count(&dials),
                3,
                "{line} must climb: dials at 0, 1 and 3 s, the next at 7 s"
            );
        }
    }

    /// FR-28 — the allowance is real on the real loop: two flat redials, and then
    /// the ladder from the step it stood on, not a stop and not more flat.
    #[tokio::test]
    async fn a_502_that_outlasts_the_allowance_climbs_the_ladder() {
        let (base, dials) = scripted_front(|_| LB_502).await;
        let flat = crate::ws_connect::FlatRedial::with_limits(2, Duration::from_secs(30));
        let (task, _mux) = dialing_with(&base, flat);
        tokio::time::sleep(Duration::from_millis(6500)).await;
        task.abort();
        // Two flat waits of 0.5 to 1 s, then 1, 2 and 4 s: the fifth dial by 5 s at
        // the latest, the sixth at 8 s at the earliest. Still flat would be 7 or
        // more dials by now, and never flat would be 3.
        assert_eq!(dial_count(&dials), 5);
    }

    /// FR-28 and #2221 — a server that accepts and drops earns no more flat
    /// redials. The one allowed goes on the first 502; the accepted socket that
    /// follows does not last, so the 502 after it takes the ladder's step.
    #[tokio::test]
    async fn a_socket_that_does_not_last_refills_nothing() {
        let (base, dials) = scripted_front(|n| match n {
            1 => Answer::Accept(Duration::ZERO),
            _ => LB_502,
        })
        .await;
        let flat = crate::ws_connect::FlatRedial::with_limits(1, Duration::from_secs(30));
        let (task, _mux) = dialing_with(&base, flat);
        until_dialled(&dials, 4).await;
        task.abort();
        // The accept restarted the ladder at 1 s, and its close doubled it, so
        // the 502 after it waits 2 s. Refilled, it would have waited at most 1 s.
        assert!(
            gap_after(&dials, 2) >= Duration::from_millis(1800),
            "{:?}",
            gap_after(&dials, 2)
        );
    }

    /// FR-28 — a socket that lived past the bar gives the next outage its
    /// redials back. The bar is the real one's job in production; here it is
    /// 300 ms, so this does not wait out 30 s.
    #[tokio::test]
    async fn a_socket_that_lived_refills_the_allowance() {
        let (base, dials) = scripted_front(|n| match n {
            1 => Answer::Accept(Duration::from_millis(600)),
            _ => LB_502,
        })
        .await;
        let flat = crate::ws_connect::FlatRedial::with_limits(1, Duration::from_millis(300));
        let (task, _mux) = dialing_with(&base, flat);
        until_dialled(&dials, 4).await;
        task.abort();
        // Unrefilled, this 502 would have waited the ladder's 2 s.
        assert!(
            gap_after(&dials, 2) <= Duration::from_millis(1500),
            "{:?}",
            gap_after(&dials, 2)
        );
    }

    /// #4802 — [`dialing_with`] with FR-28's switch off, at the cell's own
    /// `bar`, and what the loop logs captured as the daemon's log file writes it.
    fn dialing_logged(
        base: &str,
        bar: Duration,
    ) -> (
        tokio::task::JoinHandle<()>,
        Arc<DerpMux>,
        roomler_log_capture::Captured,
    ) {
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone())
            .with_target(false)
            .without_time()
            .finish();
        let (mux, outbound_rx) = DerpMux::new([10u8; 32]);
        let slot = crate::token_slot::TokenSlot::new("live");
        let task = tokio::spawn(roomler_log_capture::with_default_async(
            subscriber,
            run(
                "central".to_string(),
                central_url_per_attempt(base, slot, "t1"),
                mux.registration_frame(),
                Arc::downgrade(&mux),
                outbound_rx,
                crate::ws_connect::FlatRedial::off(),
                bar,
            ),
        ));
        (task, mux, log)
    }

    /// The number a logged line writes as `name=N`.
    fn number_in(line: &str, name: &str) -> u64 {
        fields_of(line)
            .into_iter()
            .find_map(|f| f.strip_prefix(name)?.strip_prefix('=')?.parse().ok())
            .unwrap_or_else(|| panic!("no {name} in {line:?}"))
    }

    /// #4802 — a front that accepts every upgrade and ends the session at once.
    /// Each such session keeps the step the ladder stood on, so the waits climb
    /// as after failed dials: 1, 2 and 4 s here, toward the 10 s ceiling. The
    /// bar is the real one, and these sessions live milliseconds.
    #[tokio::test]
    async fn sessions_that_end_at_once_climb_the_relay_ladder() {
        let (base, dials) = scripted_front(|_| Answer::Accept(Duration::ZERO)).await;
        let (task, _mux) = dialing_with(&base, crate::ws_connect::FlatRedial::off());
        until_dialled(&dials, 4).await;
        task.abort();
        // A gap holds the wait and the dial after it, so it is never shorter
        // than the wait. Each is the step, far from the 1 s a restart gives.
        for (n, want) in (0..).zip([1000u64, 2000, 4000]) {
            let gap = gap_after(&dials, n).as_millis() as u64;
            assert!(
                gap + 150 >= want && gap <= want + 1500,
                "the wait after session {n} took {gap} ms; the ladder says {want} ms"
            );
        }
    }

    /// #4802 — a session that lived the bar is followed by a 1 s wait, however
    /// far the ladder had climbed, and the ladder climbs again from there. The
    /// closed line names each session's life and the wait the loop then took.
    /// The bar is the cell's own, 1.5 s, so this does not wait out 10 s.
    #[tokio::test]
    async fn a_session_that_lived_the_bar_restarts_the_relay_ladder() {
        let quick = Duration::from_millis(100);
        let lived = Duration::from_millis(2500);
        let bar = Duration::from_millis(1500);
        let (base, dials) =
            scripted_front(move |n| Answer::Accept(if n == 2 { lived } else { quick })).await;
        let (task, _mux, log) = dialing_logged(&base, bar);
        until_dialled(&dials, 5).await;
        task.abort();
        // Two quick sessions climb the ladder (1 s, then 2 s), the one that
        // lived restarts it (1 s, not 4), and the quick one after it climbs
        // again (2 s, not 8). A gap holds the session and the wait after it.
        let ms = |d: Duration| d.as_millis() as u64;
        let sessions = [quick, quick, lived, quick];
        let waits = [1000u64, 2000, 1000, 2000];
        for (n, (session, wait)) in (0..).zip(sessions.into_iter().zip(waits)) {
            let least = ms(session) + wait;
            let gap = ms(gap_after(&dials, n));
            assert!(
                gap + 150 >= least && gap <= least + 1500,
                "session {n} and the wait after it took {gap} ms; the ladder says {least} ms"
            );
        }
        let text = log.text();
        let closed: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("overlay derp: /derp WS closed; reconnecting"))
            .collect();
        assert!(closed.len() >= 4, "{text}");
        let lived_the_bar = [false, false, true, false];
        for ((line, wait), long) in closed.iter().zip(waits).zip(lived_the_bar) {
            assert_eq!(number_in(line, "wait_ms"), wait, "{line}");
            assert_eq!(number_in(line, "lived_ms") >= ms(bar), long, "{line}");
        }
    }

    /// #4802 — the decision the loop takes when an accepted session ends, as
    /// `signaling`'s #2221 cell reads the control socket's: a session that
    /// registered and lived the bar restarts the ladder at 1 s, and one that
    /// ended sooner keeps the step it stood on, at the ceiling too.
    #[test]
    fn only_a_session_that_lived_the_bar_restarts_the_relay_ladder() {
        let bar = DERP_LADDER_PROVEN_AFTER;
        let climbed = Duration::from_secs(8);
        assert_eq!(
            ladder_after_session(climbed, true, bar, bar),
            Duration::from_secs(1),
            "a session that lived the bar restarts the ladder at 1 s"
        );
        assert_eq!(
            ladder_after_session(climbed, true, bar - Duration::from_millis(1), bar),
            climbed,
            "one that ended sooner keeps the step it stood on"
        );
        assert_eq!(
            ladder_after_session(DERP_BACKOFF_MAX, true, Duration::ZERO, bar),
            DERP_BACKOFF_MAX,
            "and the ceiling holds"
        );
    }

    /// #4802 — a registration frame that could not be sent ends a session that
    /// never reached the bar, however long the send took: the ladder keeps its
    /// step, and the loop doubles it as after a failed dial. This is the
    /// decision the loop takes on that arm. No loopback front makes the send
    /// fail on every OS CI runs: the reset would have to land after the
    /// upgrade's answer is read and before the frame is written, a race.
    #[test]
    fn a_registration_that_could_not_be_sent_climbs_the_relay_ladder() {
        let bar = DERP_LADDER_PROVEN_AFTER;
        let climbed = Duration::from_secs(4);
        for took in [Duration::ZERO, bar, bar + Duration::from_secs(1)] {
            assert_eq!(
                ladder_after_session(climbed, false, took, bar),
                climbed,
                "a send that failed after {took:?}"
            );
        }
    }

    /// FR-18 AC4 — a cap is judged by what the kernel reports after the set,
    /// in the request's units. Linux reports twice the size in force, and
    /// clamps at `net.core.wmem_max` with no error (212992 before Linux 6.18).
    #[test]
    fn a_cap_is_judged_by_what_the_kernel_reports_after_the_set() {
        let req = DERP_SNDBUF_BYTES;
        let judge = |reported: usize, doubles: bool| {
            SndbufCap::read_back(req, Ok(()), Ok(reported), doubles)
        };
        // Windows and macOS report the size in force.
        assert_eq!(judge(req, false), SndbufCap::Applied(req));
        // Linux: the doubled figure is the request, applied...
        assert_eq!(judge(2 * req, true), SndbufCap::Applied(req));
        // ...or the clamp, which the set never mentions.
        assert_eq!(judge(2 * 212_992, true), SndbufCap::Clamped(212_992));
        // Winsock may provide less than asked and still return success.
        assert_eq!(judge(64 * 1024, false), SndbufCap::Clamped(64 * 1024));
        // On an OS that reports the size in force, Linux's doubled figure would
        // be a buffer twice the cap.
        assert_eq!(judge(2 * req, false), SndbufCap::Exceeded(2 * req));
    }

    /// A refused set and an unreadable size are outcomes of their own, never
    /// a cap.
    #[test]
    fn a_refused_or_unread_cap_is_never_read_as_applied() {
        let req = DERP_SNDBUF_BYTES;
        let err = |m: &str| std::io::Error::other(m.to_string());
        assert_eq!(
            SndbufCap::read_back(req, Err(err("no buffer space")), Ok(4 << 20), false),
            SndbufCap::Refused {
                kept: Some(4 << 20),
                error: "no buffer space".into()
            }
        );
        assert_eq!(
            SndbufCap::read_back(req, Err(err("refused")), Err(err("bad fd")), true),
            SndbufCap::Refused {
                kept: None,
                error: "refused".into()
            }
        );
        assert_eq!(
            SndbufCap::read_back(req, Ok(()), Err(err("bad fd")), true),
            SndbufCap::Unread {
                error: "bad fd".into()
            }
        );
    }

    /// A loopback TCP connection: the dialled end and the accepted one.
    async fn loopback_pair() -> (tokio::net::TcpStream, tokio::net::TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (dialled, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        (dialled.unwrap(), accepted.unwrap().0)
    }

    /// What the kernel under this test should hold after a `requested` cap:
    /// the request, or on Linux `net.core.wmem_max` where that is lower. `None`
    /// when the clamp cannot be read: the sysctl lives in the initial network
    /// namespace only, so a container may not see it.
    fn this_kernel_holds(requested: usize) -> Option<SndbufCap> {
        if !cfg!(target_os = "linux") {
            return Some(SndbufCap::Applied(requested));
        }
        let max: usize = std::fs::read_to_string("/proc/sys/net/core/wmem_max")
            .ok()?
            .trim()
            .parse()
            .ok()?;
        Some(if max < requested {
            SndbufCap::Clamped(max)
        } else {
            SndbufCap::Applied(requested)
        })
    }

    /// FR-18 AC4 — through a WebSocket like the dialler's, the cap reaches the
    /// socket under it and reads back as this kernel applies it.
    #[tokio::test]
    async fn a_derp_socket_reads_its_cap_back_as_this_kernel_applies_it() {
        let (dialled, _accepted) = loopback_pair().await;
        let ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            tokio_tungstenite::MaybeTlsStream::Plain(dialled),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let cap = cap_send_buffer(&ws, "test");
        // The kernel's answer, for a run with `--nocapture` (a container
        // cannot read its clamp, so this is all it can show).
        eprintln!("requested {DERP_SNDBUF_BYTES}: {cap:?}");
        match this_kernel_holds(DERP_SNDBUF_BYTES) {
            Some(want) => assert_eq!(cap, want),
            None => assert!(
                matches!(
                    cap,
                    SndbufCap::Applied(DERP_SNDBUF_BYTES) | SndbufCap::Clamped(_)
                ),
                "{cap:?}"
            ),
        }
    }

    /// The set turns the socket's send-buffer autotuning off, so the size read
    /// back at connect is the one the carrier keeps: filling the socket until
    /// the kernel takes no more leaves it where the cap put it.
    #[tokio::test]
    async fn a_full_socket_keeps_the_size_its_cap_read_back() {
        // The accepted end never reads, so both buffers fill.
        let (dialled, _accepted) = loopback_pair().await;
        let capped = cap_tcp(&dialled, DERP_SNDBUF_BYTES);
        let chunk = vec![0u8; 64 * 1024];
        let mut sent = 0usize;
        // Full = not writable for 250 ms.
        while let Ok(ready) =
            tokio::time::timeout(Duration::from_millis(250), dialled.writable()).await
        {
            ready.unwrap();
            match dialled.try_write(&chunk) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("write failed after {sent} bytes: {e}"),
            }
            assert!(sent < 1 << 30, "the socket never filled");
        }
        let after = SndbufCap::read_back(
            DERP_SNDBUF_BYTES,
            Ok(()),
            socket2::SockRef::from(&dialled).send_buffer_size(),
            KERNEL_DOUBLES_SNDBUF,
        );
        assert!(sent > 0, "nothing was written");
        assert_eq!(after, capped, "the cap moved after {sent} bytes");
    }

    /// What `f` logs, as the daemon's log file writes it.
    fn logged(f: impl FnOnce()) -> String {
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone())
            .with_target(false)
            .without_time()
            .finish();
        roomler_log_capture::with_default(subscriber, f);
        log.text()
    }

    /// FR-18 AC4 — the line a field read greps for names the request, what the
    /// kernel applied and whether it clamped, at INFO. A cap that did not take
    /// is a WARN.
    #[test]
    fn the_cap_line_names_requested_applied_and_clamped() {
        let line = logged(|| SndbufCap::Clamped(212_992).log("central", DERP_SNDBUF_BYTES));
        for want in [
            "INFO",
            "overlay derp: send buffer capped below the request",
            "relay=central",
            "requested=262144",
            "applied=212992",
            "clamped=true",
        ] {
            assert!(line.contains(want), "{want:?} is not in {line:?}");
        }
        let line =
            logged(|| SndbufCap::Applied(DERP_SNDBUF_BYTES).log("central", DERP_SNDBUF_BYTES));
        for want in ["INFO", "applied=262144", "clamped=false"] {
            assert!(line.contains(want), "{want:?} is not in {line:?}");
        }
        let line = logged(|| SndbufCap::Exceeded(1 << 20).log("central", DERP_SNDBUF_BYTES));
        for want in [
            "WARN",
            "overlay derp: send buffer not capped",
            "applied=1048576",
        ] {
            assert!(line.contains(want), "{want:?} is not in {line:?}");
        }
    }

    /// The `k=v` fields of a logged line, in the order it wrote them.
    fn fields_of(line: &str) -> Vec<&str> {
        line.split_whitespace()
            .filter(|t| t.contains('='))
            .collect()
    }

    /// Counts a socket's mux held when its line before was written.
    const HELD: DerpDrops = DerpDrops {
        stale: 40,
        full: 7,
        backpressure: 3,
        unrouted: 2,
    };

    /// FR-148 D52 — no line while no count moved: a carrier that drops
    /// nothing stays silent, tick after tick, at zero or at any count.
    #[test]
    fn no_drop_line_while_no_count_moved() {
        assert_eq!(
            DropLine::due(DerpDrops::default(), DerpDrops::default()),
            None
        );
        assert_eq!(DropLine::due(HELD, HELD), None);
    }

    /// FR-148 D52 — one line when ANY of the four counts moved, carrying all
    /// four lifetime counts and each one's move since the line before.
    #[test]
    fn a_drop_line_when_any_count_moved_carries_all_four() {
        let moved = [
            DerpDrops { stale: 41, ..HELD },
            DerpDrops { full: 9, ..HELD },
            DerpDrops {
                backpressure: 4,
                ..HELD
            },
            DerpDrops {
                unrouted: 5,
                ..HELD
            },
        ];
        for now in moved {
            let line = DropLine::due(now, HELD)
                .unwrap_or_else(|| panic!("{now:?} moved from {HELD:?}, and no line is due"));
            let text = logged(|| line.log("central"));
            assert!(
                text.contains("INFO")
                    && text.contains(
                        "overlay derp: carrier frames dropped (stale, full, backpressure, unrouted)"
                    ),
                "{text:?}"
            );
            let want = [
                "relay=central".to_string(),
                format!("dropped_stale={}", now.stale),
                format!("since_last={}", now.stale - HELD.stale),
                format!("dropped_full={}", now.full),
                format!("full_since_last={}", now.full - HELD.full),
                format!("dropped_backpressure={}", now.backpressure),
                format!(
                    "backpressure_since_last={}",
                    now.backpressure - HELD.backpressure
                ),
                format!("dropped_unrouted={}", now.unrouted),
                format!("unrouted_since_last={}", now.unrouted - HELD.unrouted),
            ];
            assert_eq!(fields_of(&text), want, "{text:?}");
        }
    }

    /// FR-148 D52 — the line replaces FR-18's shed line and keeps its two
    /// fields: `dropped_stale` is the stale count and `since_last` that
    /// count's move, whatever else moved with it.
    #[test]
    fn the_drop_line_keeps_the_shed_lines_dropped_stale_and_since_last() {
        let now = DerpDrops {
            stale: 41,
            full: 19,
            ..HELD
        };
        let line = DropLine::due(now, HELD).expect("the stale count moved");
        let text = logged(|| line.log("central"));
        let fields = fields_of(&text);
        assert!(
            fields.contains(&"dropped_stale=41") && fields.contains(&"since_last=1"),
            "{fields:?}"
        );
    }
}
