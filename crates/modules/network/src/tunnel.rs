// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! WebSocket handler for `roomler` clients (`role=tunnel-client`).
//!
//! T2.5 wires the server-side ACL gate. Lifecycle:
//!
//! 1. Verify the TunnelClient JWT at WS upgrade ([`ws_upgrade_tunnel_client`])
//!    and ask the admission rule (`tunnel_admission`) about the client's row;
//!    the client's HTTP routes ask it too (`routes::tunnel`).
//! 2. Drive the WS read loop: parse each text frame as
//!    `signaling::ClientMsg`, dispatch on the `rc:tunnel.*` variants:
//!    - `TunnelHello`: cap-negotiation handshake.
//!    - `TunnelOpen`: the admission rule again, on the row read for the open
//!      (`open_refusal`); then the cross-tenant gate (defence-in-depth) +
//!      audit the session start. T2.6+ will add the actual WebRTC offer/
//!      answer + DC-pool negotiation; for now we reply with a `TunnelOpened`
//!      stub so downstream tests can drive the dispatch surface.
//!    - `TcpForwardRequest`: invoke
//!      `tunnel_core::policy::check_forward_request` against the
//!      live `tunnel_policies` for the agent's tenant. Audit either
//!      `TcpAccept` or `TcpReject`. T2.6+ relays accepts to the
//!      agent's WS; today we reply with a stub `TcpForwardAccept`
//!      that downstream tests assert on.
//!    - Other variants land in T2.6+ (data-plane relays).
//! 3. Periodic revocation re-check (60 s) — re-reads the row, sends
//!    `TunnelRevoked` when the upgrade's rule (`tunnel_admission`) refuses it.
//! 4. Keepalive (#4571) — a Ping every 30 s from the write side; a socket
//!    that delivers no frame for 90 s ends as a lost link does.
//!
//! Audit context: every `tunnel forward` invocation gets one
//! `tunnel_session_id` (assigned by the server on `TunnelOpen`).
//! Every flow + peer event references it for correlation in the
//! audit log (see `crates/services/src/dao/tunnel_audit.rs`).

use axum::extract::ws::{Message, WebSocket};
use bson::{DateTime, oid::ObjectId};
use futures::{Sink, SinkExt, StreamExt};
use roomler_ai_remote_control::{
    models::{Agent, AgentStatus, OsKind, RelayMode, TunnelAuditEvent, TunnelAuditKind},
    signaling::{
        ClientMsg, CloseReason, NET_GRANT_REFUSED, REJECT_REASON_NO_SESSION,
        REJECT_REASON_SESSION_MISMATCH, RejectKind, ServerMsg,
    },
};
use roomler_ai_services::dao::base::{DaoError, DaoResult};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};
use tunnel_core::policy::{
    GateResult, PolicySubject, Principal, ProtocolKind, ResolvedSubject, TunnelPolicy,
    check_forward_request,
};
use tunnel_core::transport::{TRANSPORT_QUIC_V1, TRANSPORT_WEBRTC_DC_V1};

use crate::NetworkState;
use crate::tunnel_admission::{self, NotAdmitted, Refusal};
use axum::{extract::WebSocketUpgrade, response::Response};
use roomler_ai_mod_fleet::agent::{TunnelClientSeat, TunnelClientSockets};
use roomler_core::cluster::directory::{
    OwnershipDirectory, TUNNEL_CLIENT_CHECK_SECS, TUNNEL_CLIENT_TTL_SECS, tunnel_client_key,
};
use roomler_core::ws::upgrade::{MAX_WS_MESSAGE_BYTES, send_goodbye_and_close, tid_matches_claim};
use roomler_core::ws::writer::SendDeadline;

/// #4662 — a tunnel client's queue, as the server's other parts reach it.
mod budget;
mod queue;
pub use queue::OriginQueue;
pub(crate) use queue::{Pushed, QueuedBytes};

/// Cadence of the revocation re-check. 60 s is the v1 default —
/// cheap (one Mongo find_by_id per minute per active connection)
/// and matches the existing agent heartbeat rhythm. #4553: the same check
/// refreshes the client's presence record and its `last_seen_at` trail, so
/// the period is the directory's, which sets the record's TTL from it.
const REVOCATION_CHECK_INTERVAL: Duration = Duration::from_secs(TUNNEL_CLIENT_CHECK_SECS);

/// #4571 — the server's keepalive on a tunnel client's socket: a Ping every
/// period, sent from the write side ([`write_side`]). 30 s is the
/// client's own keepalive (`roomler`'s `WS_KEEPALIVE`) and the DERP socket's
/// (`DERP_KEEPALIVE`, whose note records the 300 s idle timeout of the proxy
/// in front of the pods): ten periods inside it.
const TUNNEL_PING_EVERY: Duration = Duration::from_secs(30);

/// #4571 — how many keepalive periods with no frame from the client end its
/// socket: 90 s, the client's own receive deadline (`roomler`'s
/// `WS_RX_DEADLINE`), so each side gives a dead link up in the same window.
/// A healthy client delivers a frame every period (it answers each Ping while
/// it reads, and pings on its own since tunnel-v0.3.0-rc.148), so a late or
/// lost frame never ends it, and one that vanished reads offline 90 s after
/// its last frame.
const TUNNEL_SILENT_PERIODS: u32 = 3;

/// The keepalive period and the receive deadline a tunnel client's socket
/// runs: [`TUNNEL_PING_EVERY`] and [`TUNNEL_SILENT_PERIODS`] of it, or a
/// test's period (`rc.tunnel_ping_every`, which no deployment can set).
fn keepalive(rc: &roomler_ai_config::RcSettings) -> (Duration, Duration) {
    let every = rc.tunnel_ping_every.unwrap_or(TUNNEL_PING_EVERY);
    (every, every * TUNNEL_SILENT_PERIODS)
}

/// How long the check's end waits for the connection loop to have told the
/// session's exit that the connection ends ([`signal_end`]). Past it, the end
/// tells the exit itself; [`exit_end`] tells it once, whoever gets there
/// first ([`end_socket`]).
const END_TOLD_WITHIN: Duration = Duration::from_secs(5);

/// #4649 — the base of how long one write to a tunnel client's socket may
/// take: 30 s. #4680 — each write also gets the time its bytes take at
/// [`TUNNEL_SEND_FLOOR`]. A write that has not completed by then ends the
/// socket as a lost link, through the teardown the receive deadline's end
/// takes ([`write_side`]).
///
/// A write waits only once the client has read nothing for as long as the
/// buffers between the two sides take to fill, so a client that reads never
/// meets the deadline. Most of what the server writes here is small: its
/// replies, what the session's exit relays, overlay deltas, a Ping each
/// keepalive period. One frame is not: the overlay netmap a tunnel-client
/// node gets at each join grows with its organisation, and its write completes
/// only as fast as the link carries it, so each write's deadline grows with
/// its size. The one client of this socket, `roomler`, reads it for the
/// socket's whole life (`agents/roomler-cli/src/forward.rs`); the daemon
/// drives its own tunnel sessions over its agent socket. 30 s is the
/// keepalive's period ([`TUNNEL_PING_EVERY`]) and a third of the receive
/// deadline, where a client that reads takes each small frame in milliseconds.
const TUNNEL_SEND_DEADLINE: Duration = Duration::from_secs(30);

/// #4680 — the rate each write to a tunnel client's socket is given for its
/// bytes, on top of [`TUNNEL_SEND_DEADLINE`]: 32 KiB/s, about 256 kbit/s, as
/// on a device's control socket (fleet's `AGENT_SOCKET_SEND_FLOOR`). Most
/// frames here are a few hundred bytes, which adds milliseconds. The largest
/// is the overlay netmap, at about 0.3 to 0.75 KB a peer: 7.5 MB for 10,000
/// peers, which gets 30 s + 229 s. A frame the session's exit relays comes
/// from one message on the exit's own socket, at most the 8 MiB a socket
/// takes in one message ([`MAX_WS_MESSAGE_BYTES`]), which gets 30 s + 256 s.
/// A link that carries 256 kbit/s completes each.
const TUNNEL_SEND_FLOOR: NonZeroU32 = NonZeroU32::new(32 * 1024).unwrap();

/// The send deadline a tunnel client's socket runs: [`TUNNEL_SEND_DEADLINE`],
/// or a test's (`rc.tunnel_send_deadline`, which no deployment can set), plus
/// each write's bytes at [`TUNNEL_SEND_FLOOR`]. The test's replaces the base
/// only.
fn send_deadline(rc: &roomler_ai_config::RcSettings) -> SendDeadline {
    SendDeadline::scaled(
        rc.tunnel_send_deadline.unwrap_or(TUNNEL_SEND_DEADLINE),
        TUNNEL_SEND_FLOOR,
    )
}

/// How long the server's end gives a tunnel client's write side ([`WriteSide::end`]) to
/// write the queue until it reads empty (`rc:tunnel.revoked` behind what was queued
/// before it, not always last) and then the close. Both are best-effort; it is then ended.
const END_CLOSE_WITHIN: Duration = Duration::from_secs(5);

/// Drive a tunnel-client WS until either the client closes, the
/// signalling layer errors, the receive deadline or the send deadline
/// ends it ([`TUNNEL_SEND_DEADLINE`]), or the revocation re-check kills
/// the connection. Replaces the T1 stub message loop with real
/// `rc:tunnel.*` dispatch.
///
/// `admitted_gen` is the generation of the token the upgrade admitted the
/// socket with: the 60 s check and each `rc:tunnel.open` apply the upgrade's
/// rule with it ([`tunnel_admission::admission`]).
///
/// FR-162 P3 — `waits` holds the socket's place in the socket budget. The
/// socket waits until its session is in the pod's table or the overlay admits
/// its client's join over it, and the loop drops it with nothing written when
/// the budget ends it first ([`budget`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_tunnel_client_socket(
    state: NetworkState,
    socket: WebSocket,
    tunnel_client_id: ObjectId,
    tenant_id: ObjectId,
    owner_user_id: ObjectId,
    dialed_tid: Option<String>,
    admitted_gen: u32,
    mut waits: crate::socket_wait::SocketWait,
) {
    info!(%tunnel_client_id, %tenant_id, %owner_user_id, "tunnel-client WS connected");
    let conn_established_ms = bson::DateTime::now().timestamp_millis();

    // #4553 — presence. The trail first: `last_seen_at` is otherwise written
    // only by the 60 s check, whose first run is a full period away, and a
    // pod that cannot reach the directory reads the trail alone. Then this
    // socket's seat on this pod and the cross-pod record, both before the
    // check that refreshes the record starts.
    //
    // FR-162 P3 — a socket the budget ended does none of the waits below.
    // Ahead of each its task asks, and stops there with nothing written to
    // the socket, giving back what it took by then: ahead of this write the
    // upgrade asks, ahead of the presence the permit goes back, and ahead of
    // the client's row the presence seat too. A wait already begun runs to
    // its end.
    if let Err(e) = state.tunnel_clients.touch_heartbeat(tunnel_client_id).await {
        debug!(%tunnel_client_id, %e, "tunnel-client connect: last_seen_at write failed");
    }
    if waits.is_ended() {
        budget::say_ended(tunnel_client_id, "presence");
        return;
    }
    let (presence_seat, presence) = PresenceRecord::open(&state, tunnel_client_id).await;
    if waits.is_ended() {
        budget::say_ended(tunnel_client_id, "client_row");
        drop(socket);
        presence.close(presence_seat).await;
        return;
    }

    let (socket_tx, mut socket_rx) = socket.split();

    // Outbound channel pattern — mirrors the agent WS handler's
    // Hub-owned mpsc. All `ServerMsg` writes go through `outbound_tx`;
    // the socket's write side drains the receiver onto the socket. Once
    // the tunnel-session is established we register the connection's
    // queue in `NetworkState::tunnel_clients_by_session` so the
    // agent's WS handler can push relayed `TcpForwardAccept` etc.
    // back to this client.
    let (outbound_tx, outbound_rx, queued) = queue::channel();
    // #4649 — the write side is the socket's one writer: the queue's frames,
    // #4571's keepalive Ping and the server's end, each write within the send
    // deadline. The read loop below ends the socket once the client has been
    // silent for `rx_deadline`, and once the write side has ended.
    let (ping_every, rx_deadline) = keepalive(&state.settings.rc);
    let deadline = send_deadline(&state.settings.rc);
    let (end_write_tx, end_write_rx) = mpsc::channel(1);
    let mut writer = tokio::spawn(write_side(
        socket_tx,
        outbound_rx,
        queued.clone(),
        end_write_rx,
        ping_every,
        deadline,
    ));
    let write = WriteSide {
        end: end_write_tx,
        abort: writer.abort_handle(),
    };
    // #4662 — the queue as the server's other parts reach it: the overlay's
    // pushes, and what the session's exit relays. Each puts its frame on it
    // and returns at once, and a full queue ends this socket as a lost link,
    // once, through the write side's end.
    let queue = OriginQueue::tunnel_client(
        tunnel_client_id,
        outbound_tx.clone(),
        queued,
        write.abort.clone(),
    );

    // FR-162 P3 — the overlay registry's entry for this client, which the
    // broker fans netmaps and deltas through, is taken by this socket's join
    // (`budget::overlay_step`), given back by a join the overlay refuses
    // (`budget::after_join`), and given back at the socket's end only while
    // it is this socket's (`budget::release_entry`).

    // Look up tunnel-client metadata once for audit-row enrichment
    // (client_version + client_os). Best-effort — audit rows still
    // get written if this fails, just with empty version/os.
    //
    // LIVE (#1829): the connect-time check already refused a tombstone; a
    // removal in the gap between it and here means there is nothing to
    // enrich with, the WARN below names the client, and the 60 s poll's
    // kick is on its way.
    let (client_version, client_os) = match state
        .tunnel_clients
        .find_live_in_tenant(tenant_id, tunnel_client_id)
        .await
    {
        Ok(c) => (c.client_version, c.os),
        Err(e) => {
            warn!(%tunnel_client_id, %e, "tunnel-client lookup failed; audit rows will be sparse");
            (
                String::new(),
                roomler_ai_remote_control::models::OsKind::Linux,
            )
        }
    };

    // Per-connection session state. Set on `TunnelOpen` and carried
    // by every audit row + outbound message. #4649 — shared with the 60 s
    // check, whose end tells the session's exit when this loop has not.
    let held = HeldSession::default();

    // Transports the client advertised in `rc:tunnel.hello`. Captured
    // here so `TunnelOpen` can intersect them with the requested
    // transport (Phase 1c). Empty until hello arrives → quic-v1 is
    // never negotiated, which is the safe default.
    let mut client_supported_transports: Vec<String> = Vec::new();

    // Bundle the originator identity + reply channel once. Every tunnel
    // handler is subject-agnostic (P3b-2) and takes this by ref, so the
    // very same open/forward/relay/audit code serves an agent driving the
    // tunnel-client role over its own WS (see
    // `relay_tunnel_client_msg_from_agent`). `client_version` is moved in
    // here; `client_os` + the ids are Copy, so the locals remain for the
    // logs / revocation task / overlay teardown below.
    let orig = Originator {
        principal: Principal::TunnelClient(tunnel_client_id),
        tenant_id,
        owner_user_id,
        client_version,
        client_os,
        outbound_tx: outbound_tx.clone(),
        queue,
        dialed_tid,
        conn_established_ms,
        server_ended: roomler_core::ServerEnded::default(),
        // #4680 — a reply's wait for room is not a write: it keeps the base.
        reply_deadline: Some(ReplyDeadline {
            within: deadline.for_len(0),
            write_side: write.abort.clone(),
        }),
        // FR-158 P2 keeps no tunnel client's session.
        tunnel_window: roomler_core::TunnelWindow::default(),
        conn_id: String::new(),
        admitted_gen,
    };

    // Periodic revocation re-check task — same as T1 stub, but now
    // sends a typed `TunnelRevoked` `ServerMsg` instead of an
    // ad-hoc JSON frame. When it ends the connection it signals this
    // loop on `end_tx` first, and waits, at most `END_TOLD_WITHIN`, for
    // the loop to have told the session's exit ([`end_socket`]).
    let (end_tx, mut end_rx) = mpsc::channel::<oneshot::Sender<()>>(1);
    let revocation_handle = spawn_revocation_check(
        state.clone(),
        orig.clone(),
        held.clone(),
        write.clone(),
        end_tx,
        tunnel_client_id,
        tenant_id,
        admitted_gen,
        presence.clone(),
    );

    // Main read loop. #4571 — it ends a socket that has delivered no frame
    // for `rx_deadline` as it ends one whose read failed: a client that went
    // without closing (a laptop that slept, a NAT that dropped its mapping)
    // otherwise kept its seat and its presence record until a write failed.
    let silence = tokio::time::sleep(rx_deadline);
    tokio::pin!(silence);
    loop {
        let msg = tokio::select! {
            // The end signal first, which comes once; then the write side's
            // end; the deadline last, as a frame that has arrived proves the
            // client however late the loop reads it.
            biased;
            Some(told) = end_rx.recv() => {
                if let Some((agent_id, msg)) = exit_end(&orig, &held) {
                    info!(%tunnel_client_id, exit = %agent_id, "tunnel-client connection ends; the session's exit closes its connection");
                    let _ = state.fleet.rc_hub.send_to_agent(agent_id, msg);
                }
                let _ = told.send(());
                continue;
            }
            // #4649 — the write side has ended: a write failed or missed the
            // send deadline, a reply found no room within it, or the server's
            // end closed the socket. Each ends the socket through the teardown
            // below, as a lost link does.
            ended = &mut writer => {
                match ended {
                    Ok(WriteEnd::Lost { timed_out }) => info!(
                        %tunnel_client_id, timed_out, base_s = deadline.for_len(0).as_secs(),
                        "a write to the tunnel-client WS failed or missed its send deadline; ending it as a lost link"
                    ),
                    ended => debug!(%tunnel_client_id, ?ended, "tunnel-client WS write side ended"),
                }
                break;
            }
            msg = socket_rx.next() => {
                // Every frame resets the deadline before it is matched: a
                // message, the client's own Ping, its Pong to ours.
                silence
                    .as_mut()
                    .reset(tokio::time::Instant::now() + rx_deadline);
                msg
            }
            // FR-162 P3 — the budget ended this socket while it waited for
            // its work, or at the end of its wait. A frame already read comes
            // first, so that work which reached an ended socket is counted.
            () = waits.ended() => {
                budget::say_ended(tunnel_client_id, "waiting");
                break;
            }
            () = &mut silence => {
                info!(
                    %tunnel_client_id, silent_s = rx_deadline.as_secs(),
                    "tunnel-client WS delivered no frame within its receive deadline; ending it as a lost link"
                );
                // A lost link: the read error's path below, and its teardown.
                Some(Err(axum::Error::new(std::io::Error::from(
                    std::io::ErrorKind::TimedOut,
                ))))
            }
        };
        let Some(msg) = msg else { break };
        let text = match msg {
            Ok(Message::Text(t)) => t,
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => continue,
        };

        let read = serde_json::from_str::<ClientMsg>(&text);
        // FR-162 P3 — a socket the budget has ended is dropped here with
        // nothing written to it, a reply to this frame included.
        if budget::ended_at_read(&mut waits, read.as_ref().ok()) {
            budget::say_ended(tunnel_client_id, "frame");
            break;
        }
        let parsed: ClientMsg = match read {
            Ok(m) => m,
            Err(e) => {
                warn!(%tunnel_client_id, %e, "tunnel-client sent malformed JSON; dropping");
                send_error(&orig, None, "bad_request", &format!("malformed JSON: {e}")).await;
                continue;
            }
        };

        // FR-162 P3 — an overlay join takes the client's overlay entry for
        // this socket, since the join's answers reach it through the entry.
        // A leave acts only from the socket that holds the entry.
        let step = budget::overlay_step(
            &state.overlay_nodes_by_id,
            tunnel_client_id,
            (&orig.queue, &outbound_tx),
            &parsed,
        );
        if let budget::Step::Skip = step {
            debug!(%tunnel_client_id, "rc:overlay.leave from a socket that does not hold the client's overlay entry; ignored");
            continue;
        }

        // Overlay `rc:overlay.*` variants are brokered separately (this
        // tunnel-client is an overlay node). Consumed messages return
        // None; everything else falls through to the tunnel match below.
        let ident = crate::overlay::NodeIdentity::TunnelClient(tunnel_client_id);
        let (parsed, admitted) =
            crate::overlay::relay_overlay_msg_from_node_judged(&state, ident, parsed).await;
        // FR-162 P3 — the join the overlay admitted is the step that turns
        // this socket to carrying work. A refused one leaves the socket as it
        // was and gives the entry back.
        if let budget::Step::Join(held) = step {
            match budget::after_join(
                &state.overlay_nodes_by_id,
                &mut waits,
                tunnel_client_id,
                &outbound_tx,
                held,
                admitted == Some(true),
            ) {
                budget::Joined::Go => {}
                budget::Joined::Ended => {
                    budget::say_ended(tunnel_client_id, "overlay_join");
                    break;
                }
                budget::Joined::LeaveNode => {
                    info!(
                        %tunnel_client_id,
                        "the socket whose overlay entry a refused join took has ended; leaving its node"
                    );
                    crate::overlay::handle_overlay_leave(&state, ident).await;
                }
            }
        }
        let Some(parsed) = parsed else {
            continue;
        };

        // The session the socket holds, as the handlers below read it.
        let session = held.current();
        match parsed {
            ClientMsg::TunnelHello {
                role: _,
                version,
                supported_transports,
            } => {
                debug!(%tunnel_client_id, %version, ?supported_transports, "rc:tunnel.hello");
                // Stash the advertised transports; `TunnelOpen`
                // intersects them with the requested transport to pick
                // the data plane (quic-v1 when both name it, else the
                // webrtc-dc-v1 default).
                client_supported_transports = supported_transports;
            }

            ClientMsg::TunnelOpen {
                agent_id,
                transport,
                open_nonce,
                derp_pubkey,
                net_grant,
            } => {
                // The dedicated CLI is single-open, so `open_nonce` is
                // normally None; the server echoes back whatever it sent.
                // A grant here is refused, as everywhere since FR-137 parked
                // FR-90 (S-B3). #4574 — each open asks the admission rule
                // first (`open_refusal`); an open it refuses is answered with
                // an `rc:error` and starts nothing.
                if let Some((code, message)) =
                    open_refusal(&state, tenant_id, tunnel_client_id, admitted_gen).await
                {
                    orig.reply(ServerMsg::Error {
                        session_id: None,
                        code: code.into(),
                        message,
                        open_nonce,
                    })
                    .await;
                } else {
                    // #4649 — a new open ends the session the socket holds,
                    // as a close does, before it opens its own.
                    if let Some(ended) = held.take() {
                        end_session(&state, &orig, ended, Some(CloseReason::ClientShutdown)).await;
                    }
                    held.hold(
                        handle_tunnel_open(
                            &state,
                            &orig,
                            agent_id,
                            transport,
                            open_nonce,
                            derp_pubkey,
                            net_grant,
                            &client_supported_transports,
                            Some(&mut waits),
                        )
                        .await,
                    );
                }
            }

            ClientMsg::TcpForwardRequest {
                session_id,
                flow_id,
                dst_host,
                dst_port,
            } => {
                handle_forward_request(
                    ProtocolKind::Tcp,
                    &state,
                    &orig,
                    session.as_ref(),
                    session_id,
                    flow_id,
                    &dst_host,
                    dst_port,
                )
                .await;
            }

            ClientMsg::UdpForwardRequest {
                session_id,
                flow_id,
                dst_host,
                dst_port,
            } => {
                handle_forward_request(
                    ProtocolKind::Udp,
                    &state,
                    &orig,
                    session.as_ref(),
                    session_id,
                    flow_id,
                    &dst_host,
                    dst_port,
                )
                .await;
            }

            ClientMsg::TunnelTerminate { session_id, reason } => {
                info!(%tunnel_client_id, %session_id, ?reason, "rc:tunnel.terminate");
                // The socket's session ends. Its exit is told when the
                // terminate names it, so it tears down its peer state too.
                // Best-effort — agent may be offline.
                if let Some(ended) = held.take() {
                    let named = ended.session.tunnel_session_id == session_id;
                    end_session(&state, &orig, ended, named.then_some(reason)).await;
                }
            }

            ClientMsg::TcpHalfClose {
                session_id,
                flow_id,
                direction,
            } => {
                // Tunnel-client → server → agent: relay the half-close
                // for the agent's audit + write-half teardown. The
                // data-plane FIN itself rides the in-band SCTP
                // sentinel; this WS message is audit-only.
                relay_half_close_to_agent(
                    &state,
                    session.as_ref(),
                    tunnel_client_id,
                    session_id,
                    flow_id,
                    direction,
                )
                .await;
            }

            ClientMsg::TcpClosed {
                session_id,
                flow_id,
                reason,
                bytes_in,
                bytes_out,
            } => {
                // Relay flow-close to agent + append audit row. The byte
                // counts come from the endpoint because the payload never
                // passes through here.
                relay_tcp_closed_to_agent(
                    &state,
                    &orig,
                    session.as_ref(),
                    session_id,
                    flow_id,
                    reason,
                    (bytes_in, bytes_out),
                )
                .await;
            }

            ClientMsg::UdpClosed {
                session_id,
                flow_id,
                reason,
            } => {
                // Relay UDP flow-close to agent + append audit row.
                relay_udp_closed_to_agent(
                    &state,
                    &orig,
                    session.as_ref(),
                    session_id,
                    flow_id,
                    reason,
                )
                .await;
            }

            ClientMsg::TunnelSdpOffer { session_id, sdp } => {
                // Relay SDP offer to the agent so it can build its
                // answerer-side TunnelPeer. Server-side route is
                // session-id-gated; cross-tenant + agent-online
                // checks already happened on TunnelOpen.
                relay_sdp_offer_to_agent(&state, &orig, session.as_ref(), session_id, sdp).await;
            }

            ClientMsg::TunnelIce {
                session_id,
                candidate,
            } => {
                relay_ice_to_agent(&state, &orig, session.as_ref(), session_id, candidate).await;
            }

            ClientMsg::TunnelQuicCandidate { session_id, addrs } => {
                // QUIC-over-TURN (Phase 3c): the client's relay
                // address(es). Relay to the agent so it can install a
                // TURN permission for the client BEFORE the handshake.
                relay_quic_candidate_to_agent(&state, &orig, session.as_ref(), session_id, addrs)
                    .await;
            }

            ClientMsg::TunnelSdpAnswer { .. } => {
                // Clients only emit offers, agents only emit answers.
                // A client SDP answer means the wire is being abused.
                debug!(%tunnel_client_id, "client emitted TunnelSdpAnswer — ignoring");
            }

            ClientMsg::TcpForwardAccept { .. }
            | ClientMsg::TcpForwardReject { .. }
            | ClientMsg::UdpForwardAccept { .. }
            | ClientMsg::UdpForwardReject { .. } => {
                // Client → server: clients never originate these
                // (server-side ACL + agent are the deciders). Tests
                // exercise the wire; just log so we notice if a
                // misbehaving client emits one.
                debug!(%tunnel_client_id, ?parsed, "client emitted server-only tunnel msg — ignoring");
            }

            // Non-tunnel rc:* — explicitly ignored on this WS role.
            other => {
                debug!(%tunnel_client_id, ?other, "non-tunnel rc:* on tunnel-client WS — ignored");
            }
        }
    }

    // The socket has ended: its write side goes, the keepalive with it, and
    // with the read half the connection closes. Nothing below touches the
    // socket.
    write.abort.abort();
    // FR-162 P3 — said here, ahead of the entry's release below: a refused
    // join on another socket of this client that reads this queue under the
    // entry's guard finds it ended from this line on, and not from whenever
    // the write side lets its receiver go (`budget::after_join`).
    orig.queue.close();
    drop(socket_rx);
    revocation_handle.abort();
    // #4553 — waited out before the seat leaves: a refresh still in flight
    // would set the record again after the release deleted it
    // (`refresh_if_mine` writes a missing key), and the client would read
    // online for the record's whole TTL.
    let _ = revocation_handle.await;
    presence.close(presence_seat).await;

    // Overlay teardown: drop this node from the registry + mark it
    // offline so peers' netmaps lose it. FR-162 P3 — only while the entry is
    // this socket's: the socket that joined. The end of another socket of the
    // client, one that never joined or whose join a newer one replaced,
    // leaves the node and its entry as they are.
    if budget::release_entry(&state.overlay_nodes_by_id, tunnel_client_id, &outbound_tx) {
        crate::overlay::handle_overlay_leave(
            &state,
            crate::overlay::NodeIdentity::TunnelClient(tunnel_client_id),
        )
        .await;
    }

    if let Some(ended) = held.take() {
        // Best-effort: tell the agent the peer is gone so it tears
        // down its side.
        end_session(&state, &orig, ended, Some(CloseReason::ClientShutdown)).await;
    }
    info!(%tunnel_client_id, "tunnel-client WS disconnected");
}

/// [`Originator::exit_terminate`], from the originating connection's own end
/// flag (`server_ended`): FR-158 P2b's claim holds the flag without the
/// originator when its connection closed before the session reached that
/// connection's map.
pub(crate) fn exit_terminate_for(
    session_id: ObjectId,
    reason: CloseReason,
    server_ended: bool,
) -> ServerMsg {
    ServerMsg::TunnelTerminate {
        session_id,
        reason,
        close_connection: server_ended,
    }
}

/// Per-connection state created on `TunnelOpen` and consumed by every
/// subsequent flow event for audit correlation.
#[derive(Debug, Clone)]
pub struct TunnelSession {
    pub tunnel_session_id: ObjectId,
    agent_id: ObjectId,
    agent_tenant_id: ObjectId,
    #[allow(dead_code)] // T2.6 will plumb this into the agent-WS relay
    transport: String,
}

impl TunnelSession {
    /// FR-158 P2b — the session a claimed client half holds again on its new
    /// connection, made from the kept session's record: its exit, the exit's
    /// org, and its transport.
    pub(crate) fn kept(
        tunnel_session_id: ObjectId,
        agent_id: ObjectId,
        agent_tenant_id: ObjectId,
        transport: String,
    ) -> Self {
        Self {
            tunnel_session_id,
            agent_id,
            agent_tenant_id,
            transport,
        }
    }
}

/// #4649 — the session a tunnel client's socket holds, shared by the socket's
/// loop, which opens and ends it, and the socket's 60 s check, whose end tells
/// the session's exit when the loop has not ([`end_socket`]).
#[derive(Clone, Default)]
struct HeldSession(Arc<std::sync::Mutex<Option<Held>>>);

/// The session a socket holds, and whether the server's end has told its exit
/// ([`exit_end`]), which nothing then tells again.
struct Held {
    session: TunnelSession,
    told: bool,
}

impl HeldSession {
    /// Never held across an await. A panic while it is held leaves a value
    /// both sides can still read, so a poisoned lock is read as it is.
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Held>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The held session, as the handlers read it.
    fn current(&self) -> Option<TunnelSession> {
        self.lock().as_ref().map(|held| held.session.clone())
    }

    /// Hold the session an open returned; an open that failed holds none.
    fn hold(&self, session: Option<TunnelSession>) {
        *self.lock() = session.map(|session| Held {
            session,
            told: false,
        });
    }

    /// The held session, taken out to be ended ([`end_session`]).
    fn take(&self) -> Option<Held> {
        self.lock().take()
    }
}

impl Held {
    /// Where the terminate goes that tells the session's exit the session
    /// ended with `reason`, and the frame. `None` without a reason, and once
    /// the server's end has told the exit.
    fn terminate(
        &self,
        orig: &Originator,
        reason: Option<CloseReason>,
    ) -> Option<(ObjectId, ServerMsg)> {
        let reason = reason.filter(|_| !self.told)?;
        Some((
            self.session.agent_id,
            orig.exit_terminate(self.session.tunnel_session_id, reason),
        ))
    }
}

/// Identity + reply channel of whoever originated a tunnel-CLIENT session
/// on this server. Two principals drive the identical handlers:
///   * `Principal::TunnelClient` — a dedicated `roomler` WS
///     (`handle_tunnel_client_socket`).
///   * `Principal::Agent` — an enrolled agent driving the tunnel-client
///     role over its own agent WS (P3b-2,
///     `relay_tunnel_client_msg_from_agent`).
///
/// Bundling the per-originator values here lets ONE subject-agnostic set
/// of handlers serve both WS roles instead of duplicating the open /
/// forward / relay / audit logic per role.
#[derive(Clone)]
pub struct Originator {
    pub principal: Principal,
    /// The originator's own tenant. For an agent origin this is the
    /// agent's tenant — the value the cross-tenant gate compares against
    /// the TARGET agent's tenant.
    pub tenant_id: ObjectId,
    pub owner_user_id: ObjectId,
    pub client_version: String,
    pub client_os: OsKind,
    /// The originator's outbound `ServerMsg` channel, which its own replies
    /// go on ([`Self::reply`]). For a tunnel-client WS this is its
    /// per-connection `outbound_tx`; for an agent it is a clone of the
    /// agent's Hub-owned `registered_tx`.
    pub outbound_tx: mpsc::Sender<ServerMsg>,
    /// #4662 — the same channel as the server's other parts reach it
    /// ([`OriginQueue`]): `tunnel_clients_by_session[session_id]` holds it for
    /// each session the originator opens, so a target's answers reach an
    /// agent origin's socket through its EXISTING pump — no target-side
    /// change. Built by the constructor of the originator's kind, which sets
    /// what a full queue does.
    pub queue: OriginQueue,
    /// PR-1 rehome — the affinity key this conn DIALED with (`None` =
    /// key-less legacy dial that hashed on client IP) and when it
    /// established. Direction inputs for the cross-pod open-reject: only
    /// a correctly-keyed, provably-newer conn justifies nudging the
    /// target agent's WS.
    pub dialed_tid: Option<String>,
    pub conn_established_ms: i64,
    /// Set when the server ends this originator itself: the connection
    /// loop's end signal for a tunnel-client WS, the agent connection's
    /// [`roomler_core::AgentCtx::server_ended`] for an agent. Every
    /// terminate an exit gets for this originator's sessions from then on
    /// asks it to close the session's connection ([`Self::exit_terminate`]).
    pub server_ended: roomler_core::ServerEnded,
    /// #4649 — `Some` for a tunnel-client WS: how long a reply waits for room
    /// in its queue ([`Self::reply`]). `None` for an agent, whose replies wait
    /// for room in its agent socket's queue.
    pub reply_deadline: Option<ReplyDeadline>,
    /// FR-158 P2 — the tunnel window the originating connection holds
    /// ([`roomler_core::AgentCtx::tunnel`]); 0 for a tunnel client.
    pub tunnel_window: roomler_core::TunnelWindow,
    /// FR-158 P2 — the originating connection ([`roomler_core::AgentCtx::conn_id`]),
    /// the one that holds a kept session's client half; empty for a tunnel
    /// client.
    pub conn_id: String,
    /// #4749 — the token generation the originating tunnel-client socket was
    /// admitted at, which the forward gate's origin check hands the admission
    /// rule ([`tunnel_admission::admission`]), as the socket's opens and its 60 s
    /// check do. 0 for an agent, whose row fleet's rule judges without one.
    pub admitted_gen: u32,
}

/// #4649 — the bound on a tunnel-client WS's replies: a reply that cannot be
/// queued `within` the send deadline's base (#4680) ends the socket's write
/// side, and the socket ends as a lost link.
#[derive(Clone)]
pub struct ReplyDeadline {
    within: Duration,
    write_side: tokio::task::AbortHandle,
}

impl Originator {
    /// Queue `msg` for the originator's socket. On a tunnel-client WS the
    /// wait for room is bounded ([`ReplyDeadline`]), so a handler of its
    /// connection loop always returns to the loop: a reply that finds no room
    /// within the send deadline's base ends the socket's write side, and the
    /// loop then ends the socket as a lost link.
    async fn reply(&self, msg: ServerMsg) {
        let Some(bound) = &self.reply_deadline else {
            return send_msg(&self.outbound_tx, msg).await;
        };
        match tokio::time::timeout(bound.within, self.outbound_tx.send(msg)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => debug!(%e, "outbound channel closed; dropping ServerMsg"),
            Err(_) => {
                info!(
                    origin = %self.log_id(), deadline_s = bound.within.as_secs(),
                    "a reply to the tunnel-client WS found no room in its queue within the send deadline; ending it as a lost link"
                );
                bound.write_side.abort();
            }
        }
    }

    /// The `rc:tunnel.terminate` an exit gets for one of this originator's
    /// sessions. It asks the exit to close the session's connection once the
    /// server ended this originator itself, and not before.
    pub fn exit_terminate(&self, session_id: ObjectId, reason: CloseReason) -> ServerMsg {
        exit_terminate_for(session_id, reason, self.server_ended.get())
    }

    /// The originating tunnel-client row id, or `None` for an agent origin.
    fn tunnel_client_id(&self) -> Option<ObjectId> {
        match self.principal {
            Principal::TunnelClient(id) => Some(id),
            Principal::Agent(_) => None,
        }
    }
    /// The originating agent id, or `None` for a dedicated-client origin.
    fn origin_agent_id(&self) -> Option<ObjectId> {
        match self.principal {
            Principal::Agent(id) => Some(id),
            Principal::TunnelClient(_) => None,
        }
    }
    /// Stable id for log lines, regardless of principal kind.
    fn log_id(&self) -> ObjectId {
        match self.principal {
            Principal::TunnelClient(id) | Principal::Agent(id) => id,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_tunnel_open(
    state: &NetworkState,
    orig: &Originator,
    agent_id: ObjectId,
    transport: String,
    open_nonce: Option<String>,
    // R4 - the client's DERP identity from TunnelOpen (quic-derp-v1 only).
    derp_pubkey: Option<String>,
    // FR-137 S-B3 - an agent session's grant (FR-90, parked), which an older
    // agent may still send. Refused, never verified.
    net_grant: Option<String>,
    client_supported: &[String],
    // FR-162 P3 — a tunnel client's socket's place in the socket budget;
    // `None` for an agent origin, whose socket carries work from its hello.
    waits: Option<&mut crate::socket_wait::SocketWait>,
) -> Option<TunnelSession> {
    // 1. Fetch the agent (any tenant — we need the row to enforce
    // the cross-tenant gate ourselves). `find_in_tenant` is wrong
    // here because it scopes by tenant — we need the agent's actual
    // tenant_id to compare. Use a direct lookup via the base DAO.
    let agent = match state.fleet.agents.base.find_by_id(agent_id).await {
        Ok(a) => a,
        Err(_) => {
            orig.reply(ServerMsg::Error {
                session_id: None,
                code: "agent_not_found".into(),
                message: format!("device {agent_id} does not exist"),
                open_nonce: open_nonce.clone(),
            })
            .await;
            return None;
        }
    };

    // 2. Cross-tenant gate (Sev0 — see plan §"Multi-tenancy gotcha").
    // The originator's tenant is the client tenant; for an agent origin
    // it is the agent's own tenant.
    if agent.tenant_id != orig.tenant_id {
        warn!(
            origin = %orig.log_id(), %agent_id, client_tenant_id = %orig.tenant_id,
            agent_tenant_id = %agent.tenant_id,
            "tunnel originator tried to open a peer to a cross-tenant agent"
        );
        orig.reply(ServerMsg::Error {
            session_id: None,
            code: "cross_tenant".into(),
            message: "device belongs to a different tenant".into(),
            open_nonce: open_nonce.clone(),
        })
        .await;
        return None;
    }

    // 3. Refuse if the TARGET agent is soft-deleted or quarantined —
    // early signal beats waiting for the relay step to fail.
    if agent.deleted_at.is_some() || matches!(agent.status, AgentStatus::Quarantined) {
        orig.reply(ServerMsg::Error {
            session_id: None,
            code: "agent_unavailable".into(),
            message: "device is quarantined or deleted".into(),
            open_nonce: open_nonce.clone(),
        })
        .await;
        return None;
    }

    // 3a½ (C-3). REHOME gate: the target agent isn't in THIS pod's hub but
    // a FOREIGN pod holds a fresh presence record — a cross-pod split, not
    // an offline agent. Without this, the open would "succeed" and every
    // forward would then bounce off `device unreachable` FOREVER (the client
    // keeps its parked WS and never re-dials). Reject the open with the
    // rehome code — the CLI driver bails on open-errors, its reconnect
    // loop dials a FRESH WS, and the LB re-hashes it onto the owner pod —
    // and nudge the owner to cycle the agent if idle so both ends
    // converge. A plain hub miss with no foreign record is answered at
    // 3d below (#4821); the P7 terminate machinery owns real agent flaps.
    if !state.fleet.rc_hub.is_agent_online(agent_id)
        && let Some(redis) = &state.redis_pubsub
        && let Ok(Ok(Some(owner))) = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            redis.agent_presence_foreign(&agent_id.to_hex()),
        )
        .await
    {
        let record = roomler_core::cluster::directory::OwnerRecord::parse(&owner);
        let owner_pod = record
            .as_ref()
            .map(|r| r.pod_id.clone())
            .unwrap_or_default();
        let agent_since_ms = record.map(|r| r.since_ms).unwrap_or(0);
        warn!(
            origin = %orig.log_id(), %agent_id, %owner_pod,
            "tunnel open rejected: agent homed on another pod (rehome)"
        );
        // PR-1 direction rule (twin of the rc path): only a correctly-
        // keyed conn that is provably NEWER than the target agent's
        // registration justifies cycling that agent's WS; a key-less /
        // wrong-keyed / older-or-ambiguous originator is itself the
        // mis-placed party and its own fresh redial converges it.
        // `agent` (the target's row) is already fetched above.
        match roomler_ai_mod_fleet::nudge::rehome_direction(
            orig.dialed_tid.as_deref(),
            &agent.tenant_id.to_hex(),
            orig.conn_established_ms,
            agent_since_ms,
            state.settings.rc.rehome_direction_guard_ms,
        ) {
            roomler_ai_mod_fleet::nudge::RehomeDirection::ControllerMove { reason } => {
                roomler_core::cluster::metrics::bump(
                    &roomler_core::cluster::metrics::RC_REHOME_CONTROLLER_TOTAL,
                );
                info!(
                    origin = %orig.log_id(), %agent_id, %owner_pod, reason,
                    "cross-pod tunnel miss: originator re-dials (nudge suppressed)"
                );
            }
            roomler_ai_mod_fleet::nudge::RehomeDirection::NudgeAgent => {
                roomler_ai_mod_fleet::nudge::spawn_agent_nudge(
                    &state.fleet,
                    owner_pod.clone(),
                    agent_id.to_hex(),
                );
            }
        }
        roomler_core::cluster::metrics::bump(&roomler_core::cluster::metrics::TUNNEL_REHOME_TOTAL);
        // Pod identity stays in server logs; the wire carries only the
        // actionable fact + the open_nonce so the CLI fails the exact
        // pending flow and its reconnect loop dials fresh.
        orig.reply(ServerMsg::Error {
            session_id: None,
            code: "agent_on_other_pod".into(),
            message: "device is homed on another pod; re-dial and retry".into(),
            open_nonce: open_nonce.clone(),
        })
        .await;
        return None;
    }

    // 3b. Defence-in-depth for an AGENT origin (P3b-2 Risk 7): refuse if
    // the ORIGINATING device's own row refuses it (`agent_origin_refusal`).
    // Its WS auth already gated it at connect, and an open it sends between
    // its row's write and its daemon's stop on `rc:goodbye` must not spawn a
    // fresh tunnel. A tunnel-client origin is asked the tunnel-client admission
    // rule by its socket's loop (`open_refusal`), which hands this function
    // only an open the rule admits.
    if let Principal::Agent(origin_id) = orig.principal
        && let Some((code, message)) = agent_origin_refusal(state, origin_id).await
    {
        orig.reply(ServerMsg::Error {
            session_id: None,
            code: code.into(),
            message,
            open_nonce: open_nonce.clone(),
        })
        .await;
        return None;
    }

    // 3c. FR-137 S-B3 — an agent SESSION's grant (FR-90, parked) refuses the
    // open whenever one is presented. The wire keeps the field, parse-only,
    // while a 0.4.199 agent may still send one, and the open must never fall
    // back to the device's own principal, which would hand the session
    // whatever its device may reach.
    if net_grant.is_some() {
        let why = "an agent session's grant, and FR-90 is parked";
        warn!(origin = %orig.log_id(), %agent_id, why, "tunnel open refused");
        orig.reply(ServerMsg::Error {
            session_id: None,
            code: NET_GRANT_REFUSED.into(),
            message: why.into(),
            open_nonce: open_nonce.clone(),
        })
        .await;
        return None;
    }

    // 3d. #4821 — an exit this pod does not hold, and no other pod holds
    // (3a½ answers that), is answered at once with `agent_offline`, which
    // every client retries on its backoff, as remote control answers the
    // same miss. Opened, its session could do nothing: the quic-v1 setup and
    // the webrtc-dc-v1 offer would reach no exit, and the client would wait
    // 30 s, then fall back to webrtc-dc-v1. Answered, its retry after the
    // exit's hello opens on the transport it asked for. Read again, not taken
    // from 3a½: the reads since may outlast the exit's absence. Before step
    // 4, so nothing is registered; an exit that is connected goes on as before.
    if !state.fleet.rc_hub.is_agent_online(agent_id) {
        roomler_core::cluster::metrics::bump(
            &roomler_core::cluster::metrics::TUNNEL_EXIT_OFFLINE_TOTAL,
        );
        info!(
            origin = %orig.log_id(), %agent_id,
            "tunnel open answered at once: the device is not connected"
        );
        orig.reply(ServerMsg::Error {
            session_id: None,
            code: "agent_offline".into(),
            message: "device is not connected; retry the open".into(),
            open_nonce: open_nonce.clone(),
        })
        .await;
        return None;
    }

    // Transport negotiation (Phase 1c + Phase 4 agent-version gate).
    // Negotiate quic-v1 only when the client requested it, advertised it
    // in rc:tunnel.hello, AND the target agent's reported version
    // actually speaks the QUIC tunnel setup. Otherwise fall back to the
    // proven webrtc-dc-v1.
    //
    // The agent-version gate is what makes `--transport auto` safe as
    // the client default: a pre-rc.104 agent silently ignores the
    // TunnelQuicSetup below and never replies, so without this gate the
    // client would burn its full QUIC_READY_TIMEOUT (30 s) before
    // falling back. `agent_version` is refreshed on every agent WS
    // connect (update_hello), so it's current for any *online* agent —
    // and only an online agent can be tunneled to (send_to_agent fails
    // otherwise). #3565: "" while the daemon has not reported one, which
    // both gates read as too old.
    let agent_version = agent.reported_version().unwrap_or("");
    let agent_speaks_quic = tunnel_core::transport::agent_supports_quic(agent_version);
    // R4 - quic-derp-v1: negotiated only when the client REQUESTED it,
    // advertised it, sent its DERP identity, and the agent's version can
    // serve it (a pre-R4 agent would ignore the setup's transport field,
    // stand up a TURN relay, and the client would burn its 30s ready-wait).
    // A derp request that cannot be honored degrades to plain quic-v1 when
    // possible (better than webrtc through a captured path), else webrtc.
    let agent_speaks_derp = tunnel_core::transport::agent_supports_derp_tunnel(agent_version);
    let derp_requested = transport == tunnel_core::transport::TRANSPORT_QUIC_DERP_V1;
    let negotiated_transport = if derp_requested {
        if client_supported
            .iter()
            .any(|t| t == tunnel_core::transport::TRANSPORT_QUIC_DERP_V1)
            && agent_speaks_derp
            && derp_pubkey.is_some()
        {
            tunnel_core::transport::TRANSPORT_QUIC_DERP_V1.to_string()
        } else if client_supported.iter().any(|t| t == TRANSPORT_QUIC_V1) && agent_speaks_quic {
            debug!(
                %agent_id, %agent_version, agent_speaks_derp,
                had_pubkey = derp_pubkey.is_some(),
                "client requested quic-derp-v1 -> negotiating quic-v1 (derp leg unavailable)"
            );
            TRANSPORT_QUIC_V1.to_string()
        } else {
            TRANSPORT_WEBRTC_DC_V1.to_string()
        }
    } else if transport == TRANSPORT_QUIC_V1 {
        if client_supported.iter().any(|t| t == TRANSPORT_QUIC_V1) && agent_speaks_quic {
            TRANSPORT_QUIC_V1.to_string()
        } else {
            debug!(
                %agent_id, %agent_version, agent_speaks_quic,
                "client requested quic-v1 → negotiating webrtc-dc-v1 (agent too old, or client didn't advertise quic)"
            );
            TRANSPORT_WEBRTC_DC_V1.to_string()
        }
    } else {
        transport.clone()
    };
    // Mint a per-session bearer token for quic-v1; the agent validates
    // the direct P2P link by string-equality (see
    // tunnel_core::transport::quic::server_authenticate). `None` for
    // webrtc-dc-v1 keeps those sessions byte-identical on the wire.
    let quic_auth_token = if negotiated_transport == TRANSPORT_QUIC_V1
        || negotiated_transport == tunnel_core::transport::TRANSPORT_QUIC_DERP_V1
    {
        Some(mint_quic_token())
    } else {
        None
    };

    // 4. Create the session id + register the originator's queue so the
    // agent WS handler can relay TcpForwardAccept/Reject/HalfClose/Closed
    // (+ TunnelQuicReady) back to the originator. For an agent origin this
    // queue IS the agent's own socket's, so the existing target->client
    // relay path serves it unchanged. The caller stores the returned
    // session (in its `Option` or its per-agent session map).
    let tunnel_session_id = ObjectId::new();
    let new_session = TunnelSession {
        tunnel_session_id,
        agent_id,
        agent_tenant_id: agent.tenant_id,
        transport: negotiated_transport.clone(),
    };
    // FR-162 P3 — the step that turns a tunnel client's socket to carrying
    // work, with nothing awaited between it and this write: a socket the
    // budget ended first enters no session and is answered nothing, and its
    // loop drops it.
    if !budget::enter_session(
        &state.tunnel_clients_by_session,
        waits,
        tunnel_session_id,
        orig.queue.for_session(tunnel_session_id),
    ) {
        if let Some(client) = orig.tunnel_client_id() {
            budget::say_ended(client, "session");
        }
        return None;
    }
    // C-3 — ownership record: which pod owns this session's WS legs
    // (observability + the C-6 metrics; refreshed by the directory
    // heartbeat while the map entry above lives, TTL-reaped after).
    if let Some(dir) = &state.cluster_directory {
        let token = dir.owner_token(&tunnel_session_id.to_hex());
        if let Err(e) = dir
            .claim_lww(
                &roomler_core::cluster::directory::tunnel_key(&tunnel_session_id.to_hex()),
                &token,
            )
            .await
        {
            // Kept anyway (#3840): the heartbeat re-sets an absent record.
            debug!(%tunnel_session_id, %e, "tunnel ownership claim failed");
        }
        state
            .tunnel_presence_tokens
            .insert(tunnel_session_id, token);
    }
    // P7 flap resilience: index the session by its TARGET agent so
    // `terminate_sessions_targeting_agent` can kill it the moment that
    // agent's WS drops (the agent's tunnel peers die with its socket).
    state
        .tunnel_sessions_by_target_agent
        .entry(agent_id)
        .or_default()
        .insert(tunnel_session_id);
    // FR-158 P2 — a session that may be kept across its sockets' drops is
    // tracked from here; it is kept once its exit says ready.
    crate::tunnel_resume::track_open(
        state,
        orig,
        tunnel_session_id,
        agent_id,
        &negotiated_transport,
    );

    // 5. Audit the open. RelayMode is "Direct" until ICE finishes —
    // T2.7 updates this after candidate selection.
    let _ = state
        .tunnel_audit
        .append(&TunnelAuditEvent {
            id: None,
            tenant_id: orig.tenant_id,
            tunnel_session_id,
            tunnel_client_id: orig.tunnel_client_id(),
            origin_agent_id: orig.origin_agent_id(),
            agent_id,
            user_id: orig.owner_user_id,
            at: DateTime::now(),
            kind: TunnelAuditKind::PeerOpen,
            flow_id: None,
            dst_host: None,
            dst_port: None,
            bytes_in: 0,
            bytes_out: 0,
            message_count: 0,
            duration_ms: None,
            relay: RelayMode::Direct,
            client_src_ip: None, // T2.6 — extract X-Forwarded-For at upgrade
            agent_src_port: None,
            client_version: orig.client_version.clone(),
            client_os: orig.client_os,
            reason: None,
        })
        .await;

    // QUIC-over-TURN (Phase 3c): mint short-lived coturn creds for THIS
    // session and hand the SAME set to both peers so each can allocate
    // its own TURN relay. Empty when no TURN `shared_secret` is
    // configured (dev / direct-only) — the QUIC path then stays on
    // host/srflx candidates. `user_id` for the HMAC is the session id so
    // both peers derive identical, session-scoped creds.
    // FR-115 P4b — charged to the tunnel's org, so coturn's statistics name it.
    let quic_ice_servers = roomler_ai_remote_control::turn_creds::ice_servers_for(
        &roomler_ai_remote_control::turn_creds::charged(
            &tunnel_session_id.to_hex(),
            &orig.tenant_id.to_hex(),
        ),
        // Region-keyed map; `None` = default region until the agent's
        // relay_home is threaded through (probe reports, PR3).
        state.turn_map.cfg_for(None),
    );

    // For quic-v1, tell the agent to stand up its endpoint + authorize
    // this token NOW. The client is already registered in
    // `tunnel_clients_by_session` (step 4), so the agent's
    // `TunnelQuicReady` can race back and be relayed to the client
    // while it's still processing the `TunnelOpened` below.
    if let Some(token) = quic_auth_token.clone()
        && let Err(e) = state.fleet.rc_hub.send_to_agent(
            agent_id,
            ServerMsg::TunnelQuicSetup {
                session_id: tunnel_session_id,
                quic_auth_token: token,
                ice_servers: quic_ice_servers.clone(),
                transport: (negotiated_transport == tunnel_core::transport::TRANSPORT_QUIC_DERP_V1)
                    .then(|| negotiated_transport.clone()),
                client_derp_pubkey: if negotiated_transport
                    == tunnel_core::transport::TRANSPORT_QUIC_DERP_V1
                {
                    derp_pubkey.clone()
                } else {
                    None
                },
            },
        )
    {
        warn!(%agent_id, %e, "TunnelQuicSetup relay failed; client will fall back to webrtc-dc-v1");
    }

    // 6. Reply with TunnelOpened carrying the NEGOTIATED transport +
    // (for quic-v1) the bearer token. ICE candidates + actual SDP come
    // in T2.7 for the webrtc path; quic carries its own handshake. The
    // SCTP rwnd value mirrors the vendored webrtc patch's target so the
    // CLI's `diagnose` subcommand can verify the patch took effect.
    orig.reply(ServerMsg::TunnelOpened {
        session_id: tunnel_session_id,
        transport: negotiated_transport,
        dc_pool_size: 8,
        sctp_rwnd_bytes: 8 * 1024 * 1024,
        ice_servers: quic_ice_servers,
        quic_auth_token,
        open_nonce,
    })
    .await;

    Some(new_session)
}

/// Mint an opaque per-session QUIC bearer token. The server hands the
/// SAME value to the client (`TunnelOpened.quic_auth_token`) and the
/// agent (`TunnelQuicSetup.quic_auth_token`); the agent authenticates
/// the direct P2P QUIC connection by string-equality. It needs no
/// shared secret or verifiable signature because both endpoints receive
/// it over their already-authenticated WS connections — it only needs
/// to be unguessable. Two v4 UUIDs = 244 bits of randomness.
fn mint_quic_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Build the transport-appropriate reject ServerMsg. TCP and UDP
/// forwards share the identical gate logic; only the wire discriminator
/// differs.
fn forward_reject_msg(
    proto: ProtocolKind,
    session_id: ObjectId,
    flow_id: u32,
    kind: RejectKind,
    reason: String,
) -> ServerMsg {
    match proto {
        ProtocolKind::Udp => ServerMsg::UdpForwardReject {
            session_id,
            flow_id,
            kind,
            reason,
        },
        _ => ServerMsg::TcpForwardReject {
            session_id,
            flow_id,
            kind,
            reason,
        },
    }
}

/// Build the transport-appropriate forward ServerMsg (server → agent).
fn forward_forward_msg(
    proto: ProtocolKind,
    session_id: ObjectId,
    flow_id: u32,
    dst_host: String,
    dst_port: u16,
    owner_user_id: ObjectId,
) -> ServerMsg {
    match proto {
        ProtocolKind::Udp => ServerMsg::UdpForwardForward {
            session_id,
            flow_id,
            dst_host,
            dst_port,
            owner_user_id,
        },
        _ => ServerMsg::TcpForwardForward {
            session_id,
            flow_id,
            dst_host,
            dst_port,
            owner_user_id,
        },
    }
}

/// The role ids a forward is matched with (#3635): what `lookup` reads, which
/// in the gate is the roles the originator's owner holds in the org whose
/// `policies` decide the forward, read on every forward request so a role
/// given or taken back counts from the next forward on.
///
/// - No live policy names a role: empty, and `lookup` is never called. A
///   role list can change no decision then, and the common case should not
///   pay a read for the rare one.
/// - `lookup` fails: empty, with a WARN naming the origin. Role subjects then
///   match nobody and every other subject kind evaluates as before; an
///   unreadable role list never turns into an allow.
async fn forward_role_ids<F, Fut, E>(
    policies: &[TunnelPolicy],
    lookup: F,
    origin: ObjectId,
) -> Vec<ObjectId>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Vec<ObjectId>, E>>,
    E: std::fmt::Display,
{
    if !names_a_role(policies) {
        return Vec::new();
    }
    match lookup().await {
        Ok(role_ids) => role_ids,
        Err(e) => {
            warn!(%origin, %e, "tunnel forward: roles unreadable; role subjects will not match this forward");
            Vec::new()
        }
    }
}

/// Does a live policy name a role in a `RoleId` subject? Only then can the
/// owner's roles change what a forward is granted, so only then are they read
/// ([`forward_role_ids`], and FR-163's access pass, [`crate::flows`]).
pub(crate) fn names_a_role(policies: &[TunnelPolicy]) -> bool {
    policies.iter().any(|p| {
        p.deleted_at.is_none()
            && p.subjects
                .iter()
                .any(|s| matches!(s, PolicySubject::RoleId { .. }))
    })
}

/// FR-163 — does a live policy name `owner` in a `UserId` subject? Only then
/// can the owner's membership change what a forward is granted, so only then
/// is it read.
pub(crate) fn names_person(policies: &[TunnelPolicy], owner: ObjectId) -> bool {
    policies.iter().filter(|p| p.deleted_at.is_none()).any(|p| {
        p.subjects
            .iter()
            .any(|s| matches!(s, PolicySubject::UserId { user_id } if *user_id == owner))
    })
}

/// FR-163 — what a forward's subject is built from: the roles the
/// originator's owner holds in the org whose policies decide, and whether the
/// owner is a member of it. The gate and FR-158's claim read them through the
/// shared handle ([`GateReads`]); FR-163's access pass reads them on the
/// primary, once a pass ([`crate::flows`]).
pub(crate) trait SubjectReader {
    /// Why a read failed.
    type Error: std::fmt::Display;

    /// The live roles `user` holds in `tenant`.
    fn roles(
        &mut self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl std::future::Future<Output = Result<Vec<ObjectId>, Self::Error>> + Send;

    /// Whether `user` is a member of `tenant`.
    fn is_member(
        &mut self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl std::future::Future<Output = Result<bool, Self::Error>> + Send;
}

/// The reads of the forward gate and of FR-158's claim, made when the forward
/// or the claim is decided, through the shared handle.
pub(crate) struct GateReads<'a>(pub &'a NetworkState);

impl SubjectReader for GateReads<'_> {
    type Error = DaoError;

    fn roles(
        &mut self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl std::future::Future<Output = DaoResult<Vec<ObjectId>>> + Send {
        self.0.tenants.member_live_role_ids(tenant, user)
    }

    fn is_member(
        &mut self,
        tenant: ObjectId,
        user: ObjectId,
    ) -> impl std::future::Future<Output = DaoResult<bool>> + Send {
        self.0.tenants.is_member(tenant, user)
    }
}

/// The subject a forward's policies are matched against, built from what
/// `reads` answers. The one builder: the gate on each forward request
/// ([`GateReads`]); FR-158 P2b's claim that resumes a kept session
/// ([`crate::tunnel_resume`]), so a claim is admitted by what admits a
/// forward; and FR-163's access pass, which decides a live flow again
/// ([`crate::flows`]). `Err` when the owner's membership, which a `UserId`
/// subject naming the owner needs, could not be read: the gate refuses that
/// forward, the claim that claim, and a pass decides nothing for that flow.
pub(crate) async fn forward_subject<R: SubjectReader>(
    reads: &mut R,
    policies: &[TunnelPolicy],
    policy_tenant: ObjectId,
    owner: ObjectId,
    principal: Principal,
) -> Result<ResolvedSubject, R::Error> {
    let origin = match principal {
        Principal::TunnelClient(id) | Principal::Agent(id) => id,
    };
    // The roles a `RoleId` subject is matched against: those the originator's
    // owner holds in `policy_tenant`, read now (#3635).
    let role_reads = &mut *reads;
    let role_ids = forward_role_ids(
        policies,
        move || role_reads.roles(policy_tenant, owner),
        origin,
    )
    .await;
    // `UserId` subjects match the originator's owner: the person who enrolled
    // the tunnel client, or the device's owner, read when the device's socket
    // connected. FR-163 — only while that owner is a member of
    // `policy_tenant`, read now, when a live policy names the owner: one
    // indexed read.
    let user_id = if names_person(policies, owner) {
        reads
            .is_member(policy_tenant, owner)
            .await?
            .then_some(owner)
    } else {
        Some(owner)
    };
    Ok(ResolvedSubject {
        user_id,
        role_ids,
        // Subject-agnostic (P3b-2): a tunnel-client WS carries
        // `Principal::TunnelClient`, an agent driving the client role over
        // its own WS carries `Principal::Agent`. The ACL evaluator
        // discriminates the id-specific subjects on the principal kind.
        principal,
    })
}

/// FR-158 P2b — a forward request a kept session held while its exit was
/// away, decided again through the whole forward path once the exit's claim
/// is in ([`crate::tunnel_resume`]): the origin check (#4749, with the held
/// request's originator, whose end flag is its connection's), the device's
/// re-read, the policies, the roles and the gate.
pub(crate) async fn replay_forward(state: &NetworkState, held: &crate::tunnel_resume::HeldForward) {
    handle_forward_request(
        held.proto,
        state,
        &held.orig,
        Some(&held.session),
        held.session.tunnel_session_id,
        held.flow_id,
        &held.dst_host,
        held.dst_port,
    )
    .await;
}

/// FR-158 P2b — a held forward request of a session that ended before its
/// exit came back: refused as a request for a missing session.
pub(crate) async fn refuse_held_forward(held: &crate::tunnel_resume::HeldForward) {
    held.orig
        .reply(forward_reject_msg(
            held.proto,
            held.session.tunnel_session_id,
            held.flow_id,
            RejectKind::AgentError,
            REJECT_REASON_NO_SESSION.into(),
        ))
        .await;
}

/// Server-side forward gate + relay, shared by TCP CONNECT
/// (`proto = Tcp`) and UDP ASSOCIATE (`proto = Udp`) forwards. The ACL
/// eval, cross-tenant gate, agent-liveness re-check, and audit trail are
/// identical; `proto` selects the wire discriminator + the policy
/// protocol axis.
#[allow(clippy::too_many_arguments)]
async fn handle_forward_request(
    proto: ProtocolKind,
    state: &NetworkState,
    orig: &Originator,
    session: Option<&TunnelSession>,
    request_session_id: ObjectId,
    flow_id: u32,
    dst_host: &str,
    dst_port: u16,
) {
    let Some(s) = session else {
        // No prior TunnelOpen — client is using the wire wrong.
        orig.reply(forward_reject_msg(
            proto,
            request_session_id,
            flow_id,
            RejectKind::AgentError,
            REJECT_REASON_NO_SESSION.into(),
        ))
        .await;
        return;
    };
    if s.tunnel_session_id != request_session_id {
        orig.reply(forward_reject_msg(
            proto,
            request_session_id,
            flow_id,
            RejectKind::AgentError,
            REJECT_REASON_SESSION_MISMATCH.into(),
        ))
        .await;
        return;
    }

    // #4749 — the forward reads its origin as it reads its exit, here, before
    // a kept session holds it, so a held forward's replay reads it again
    // (`replay_forward`): the server's end of the origin's connection first,
    // with no read, then the origin's row beside the exit's. A forward refused
    // for its origin reaches no exit.
    let exit_row = match check_origin(orig.server_ended.get(), || {
        forward_rows(state, orig, s.agent_id)
    })
    .await
    {
        Ok(exit_row) => exit_row,
        Err(why) => {
            refuse_for_its_origin(state, proto, orig, s, flow_id, dst_host, dst_port, why).await;
            return;
        }
    };

    // FR-158 P2b — a kept session whose exit is away holds the request until
    // the exit's claim, bounded by `resume_by`; the claim replays it through
    // this whole path. Past the cap, it goes on as today.
    if crate::tunnel_resume::hold_forward(state, orig, s, proto, flow_id, dst_host, dst_port) {
        return;
    }

    // The exit's row, read for each forward (above) so a quarantine that
    // lands mid-session bites the next forward.
    let agent = match exit_row {
        Ok(a) => a,
        Err(_) => {
            audit_tcp_reject(
                state,
                s,
                orig,
                flow_id,
                dst_host,
                dst_port,
                RejectKind::AgentError,
                "device row vanished",
            )
            .await;
            orig.reply(forward_reject_msg(
                proto,
                request_session_id,
                flow_id,
                RejectKind::AgentError,
                "device row vanished".into(),
            ))
            .await;
            return;
        }
    };

    // The org whose policies decide this forward: the target device's. A
    // forward between two orgs is refused below (`CrossTenant`) whatever its
    // policies say.
    let policy_tenant = s.agent_tenant_id;

    // Active policies for the agent's tenant. Server-side ACL is
    // the auth boundary; the agent runs its own minimal allowlist
    // as defence-in-depth (T2.6).
    //
    // ⚠️ No permission bit is read here, by design: the policy IS the grant,
    // and it exists to let people who hold no management bit reach what it
    // names. What keeps that sound is who may WRITE a policy: `MANAGE_AGENTS`
    // (`routes::tunnel::tunnel_policy_manager`).
    let policies = match state
        .tunnel_policies
        .list_active_for_tenant(policy_tenant)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            warn!(origin = %orig.log_id(), %e, "policy fetch failed; defaulting to deny");
            Vec::new()
        }
    };

    let subject = match forward_subject(
        &mut GateReads(state),
        &policies,
        policy_tenant,
        orig.owner_user_id,
        orig.principal,
    )
    .await
    {
        Ok(subject) => subject,
        // FR-163 — the owner's membership, which a `UserId` subject naming
        // the owner needs, could not be read: this forward is refused, and
        // nothing else.
        Err(e) => {
            warn!(origin = %orig.log_id(), %flow_id, %e, "tunnel forward: the owner's membership could not be read");
            let why = "the owner's membership could not be read";
            refuse_for_its_origin(state, proto, orig, s, flow_id, dst_host, dst_port, why).await;
            return;
        }
    };

    let result = check_forward_request(
        orig.tenant_id,
        &agent,
        &policies,
        &subject,
        dst_host,
        dst_port,
        proto,
    );

    match result {
        GateResult::Allow { policy_id, .. } => {
            debug!(origin = %orig.log_id(), %flow_id, %dst_host, %dst_port, ?proto, %policy_id, "forward allowed by policy; relaying to agent");
            // T2.10c: relay to the agent's WS. The agent dials dst,
            // then replies with `ClientMsg::TcpForwardAccept` /
            // `UdpForwardAccept` (or Reject) which the agent WS handler
            // routes back to us via `tunnel_clients_by_session`.
            let relay = state.fleet.rc_hub.send_to_agent(
                s.agent_id,
                forward_forward_msg(
                    proto,
                    request_session_id,
                    flow_id,
                    dst_host.to_string(),
                    dst_port,
                    // Under a grant, the session's owner (P3-7-2a).
                    orig.owner_user_id,
                ),
            );
            match relay {
                Ok(()) => {
                    // FR-163 P2 — the flow is this pod's to end while the
                    // gate would admit it no more ([`crate::flows`]).
                    record_flow(state, orig, s, flow_id, proto, dst_host, dst_port);
                    // Server side accepted-relayed; the actual
                    // accept (or agent-side reject) lands later
                    // via the agent's WS.
                    audit_tcp_accept(state, s, orig, flow_id, dst_host, dst_port).await;
                }
                Err(e) => {
                    // Agent not online or its channel is wedged.
                    warn!(origin = %orig.log_id(), %flow_id, agent = %s.agent_id, %e, "agent relay failed");
                    roomler_ai_mod_fleet::nudge::note_agent_offline_evidence(
                        state,
                        s.agent_id.to_hex(),
                        "tunnel_forward",
                    );
                    audit_tcp_reject(
                        state,
                        s,
                        orig,
                        flow_id,
                        dst_host,
                        dst_port,
                        RejectKind::AgentError,
                        &format!("device unreachable: {e}"),
                    )
                    .await;
                    orig.reply(forward_reject_msg(
                        proto,
                        request_session_id,
                        flow_id,
                        RejectKind::AgentError,
                        format!("device unreachable: {e}"),
                    ))
                    .await;
                }
            }
        }
        GateResult::Reject { kind, reason } => {
            info!(origin = %orig.log_id(), %flow_id, %dst_host, %dst_port, ?proto, ?kind, %reason, "forward rejected");
            audit_tcp_reject(state, s, orig, flow_id, dst_host, dst_port, kind, &reason).await;
            orig.reply(forward_reject_msg(
                proto,
                request_session_id,
                flow_id,
                kind,
                reason,
            ))
            .await;
        }
    }
}

/// FR-163 P2 — record a flow the gate admitted and relayed to its exit, with
/// what the gate decided it on, while `rc.device_access_ends` is on. A flow
/// past the table's bounds is admitted all the same and not recorded.
#[allow(clippy::too_many_arguments)]
fn record_flow(
    state: &NetworkState,
    orig: &Originator,
    s: &TunnelSession,
    flow_id: u32,
    proto: ProtocolKind,
    dst_host: &str,
    dst_port: u16,
) {
    if !state.settings.rc.device_access_ends {
        return;
    }
    let session = crate::flows::FlowSession {
        principal: orig.principal,
        origin_tenant: orig.tenant_id,
        owner: orig.owner_user_id,
        admitted_gen: orig.admitted_gen,
        exit: s.agent_id,
        policy_tenant: s.agent_tenant_id,
    };
    state.tunnel_flows.record(
        s.tunnel_session_id,
        session,
        flow_id,
        proto == ProtocolKind::Udp,
        dst_host,
        dst_port,
    );
}

/// #4749 — the reason a forward the forward gate refuses for its ORIGIN
/// carries, with [`RejectKind::AclDenied`]: the server has ended the origin's
/// connection, the origin's row fails the rule the origin's own socket
/// applies, or that row could not be read. What follows it says which
/// (`origin refused: <why>`). The server's text alone: a client reads only an
/// `AgentError` with a session-death reason as a lost session, so on this it
/// fails that one flow and keeps its session.
pub const REJECT_REASON_ORIGIN_REFUSED: &str = "origin refused";

/// #4749 — what follows `origin refused: ` once the server has ended the
/// origin's connection.
const ORIGIN_ENDED: &str = "the server ended its connection";

/// #4749 — what follows `origin refused: ` when the origin's row could not be
/// read, a row that is gone included.
const ORIGIN_UNREADABLE: &str = "its row could not be read";

/// #4749 — a forward's origin row, read for the forward and judged by the rule
/// the origin's own socket applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OriginRow {
    /// The rule admits the row.
    Admitted,
    /// The rule refuses the row, with the rule's reason.
    Refused(&'static str),
    /// The row could not be read, a row that is gone included.
    Unreadable,
}

/// #4749 — the forward gate's origin check. It reads the server's end of the
/// origin's connection first, which costs no read, and once that is set it
/// reads nothing more: the forward is refused. Otherwise `read` reads the
/// exit's row and the origin's ([`forward_rows`]), and an origin row its rule
/// refuses, or one that could not be read, refuses the forward. `Ok` carries
/// the exit's row on; `Err` is what follows `origin refused: `.
async fn check_origin<T, F, Fut>(ended: bool, read: F) -> Result<T, &'static str>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = (T, OriginRow)>,
{
    if ended {
        return Err(ORIGIN_ENDED);
    }
    let (exit, origin) = read().await;
    match origin {
        OriginRow::Admitted => Ok(exit),
        OriginRow::Refused(why) => Err(why),
        OriginRow::Unreadable => Err(ORIGIN_UNREADABLE),
    }
}

/// #4749 — the rows a forward reads: its exit's, read as the gate has always
/// read it (unscoped, a tombstone included), and its origin's, judged by the
/// rule the origin's own socket applies.
/// - A device origin's row comes from the exit row's own query ([`device_ids`],
///   [`device_rows`]), judged by fleet's rule for a device, as the device's
///   open judges it ([`agent_origin_refusal`]).
/// - A tunnel client's row is one indexed read beside the exit's, deleted or
///   not (`find_any_in_tenant`, as its socket's 60 s check reads it: a
///   tombstone is an answer), judged by the admission rule with the generation
///   its socket was admitted at, as its open is ([`open_refusal`]).
async fn forward_rows(
    state: &NetworkState,
    orig: &Originator,
    exit: ObjectId,
) -> (DaoResult<Agent>, OriginRow) {
    let agents = &state.fleet.agents.base;
    match orig.principal {
        Principal::Agent(origin) => {
            let read = agents.find_by_ids(&device_ids(exit, origin)).await;
            if let Err(e) = &read {
                warn!(%origin, %e, "tunnel forward: the device rows could not be read; the forward is refused");
            }
            device_rows(
                read,
                exit,
                origin,
                |a| a.id,
                roomler_ai_mod_fleet::auth_agent::refusal_reason,
            )
        }
        Principal::TunnelClient(client) => {
            let (exit_row, client_row) = tokio::join!(
                agents.find_by_id(exit),
                state
                    .tunnel_clients
                    .find_any_in_tenant(orig.tenant_id, client)
            );
            let origin = match client_row {
                Ok(row) => match tunnel_admission::admission(
                    &state.tenants,
                    &row,
                    orig.admitted_gen,
                    state.fleet.settings.rc.token_generation_check,
                )
                .await
                {
                    Ok(None) => OriginRow::Admitted,
                    Ok(Some(refusal)) => OriginRow::Refused(refusal.reason()),
                    Err(e) => {
                        warn!(tunnel_client_id = %client, %e, "tunnel forward: the tunnel client's owner's membership could not be read; the forward is refused");
                        OriginRow::Unreadable
                    }
                },
                Err(e) => {
                    warn!(tunnel_client_id = %client, %e, "tunnel forward: the tunnel client's row could not be read; the forward is refused");
                    OriginRow::Unreadable
                }
            };
            (exit_row, origin)
        }
    }
}

/// #4749 — the ids a device origin's forward reads in one query: its exit's
/// and its own, one id when the device is its own exit.
fn device_ids(exit: ObjectId, origin: ObjectId) -> Vec<ObjectId> {
    if origin == exit {
        vec![exit]
    } else {
        vec![exit, origin]
    }
}

/// #4749 — the exit's row and a device origin's, out of the one read that
/// fetched both (`find_by_ids`: unscoped as the exit's `find_by_id` is, a
/// tombstone included). The exit's row is the row with its id, or `NotFound`,
/// as `find_by_id` answers. The origin's is judged by `refusal`, fleet's rule
/// for a device, and a row the read did not return could not be read. A read
/// that failed fails both.
fn device_rows<R>(
    read: DaoResult<Vec<R>>,
    exit: ObjectId,
    origin: ObjectId,
    id_of: impl Fn(&R) -> Option<ObjectId>,
    refusal: impl Fn(&R) -> Option<&'static str>,
) -> (DaoResult<R>, OriginRow) {
    let rows = match read {
        Ok(rows) => rows,
        Err(e) => return (Err(e), OriginRow::Unreadable),
    };
    let origin_row = match rows.iter().find(|r| id_of(r) == Some(origin)) {
        Some(row) => refusal(row).map_or(OriginRow::Admitted, OriginRow::Refused),
        None => OriginRow::Unreadable,
    };
    let exit_row = rows
        .into_iter()
        .find(|r| id_of(r) == Some(exit))
        .ok_or(DaoError::NotFound);
    (exit_row, origin_row)
}

/// #4749 — the reject a forward refused for its origin carries: `acl_denied`,
/// which no client reads as a lost session, and `origin refused: <why>`.
fn origin_reject(why: &str) -> (RejectKind, String) {
    (
        RejectKind::AclDenied,
        format!("{REJECT_REASON_ORIGIN_REFUSED}: {why}"),
    )
}

/// #4749 — refuse a forward for its origin: audited as every refused forward
/// is, then answered with [`origin_reject`]. The exit hears nothing of it.
#[allow(clippy::too_many_arguments)]
async fn refuse_for_its_origin(
    state: &NetworkState,
    proto: ProtocolKind,
    orig: &Originator,
    s: &TunnelSession,
    flow_id: u32,
    dst_host: &str,
    dst_port: u16,
    why: &str,
) {
    let (kind, reason) = origin_reject(why);
    info!(origin = %orig.log_id(), %flow_id, %dst_host, %dst_port, ?proto, %reason, "forward refused for its origin");
    audit_tcp_reject(state, s, orig, flow_id, dst_host, dst_port, kind, &reason).await;
    orig.reply(forward_reject_msg(
        proto,
        s.tunnel_session_id,
        flow_id,
        kind,
        reason,
    ))
    .await;
}

/// #4749 — the exit an originator-side relay sends to (an SDP offer, an ICE or
/// a QUIC candidate): the exit of the session the originator holds, for a
/// frame that names that session, while the server has not ended the
/// originator's connection. `None` relays nothing.
fn relay_exit(
    orig: &Originator,
    session: Option<&TunnelSession>,
    request_session_id: ObjectId,
) -> Option<ObjectId> {
    if orig.server_ended.get() {
        return None;
    }
    let s = session?;
    (s.tunnel_session_id == request_session_id).then_some(s.agent_id)
}

// ─────────────────────────────────────────────────────────────────────────────
// Audit helpers — every interesting decision appends one row.
// ─────────────────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn audit_tcp_accept(
    state: &NetworkState,
    session: &TunnelSession,
    orig: &Originator,
    flow_id: u32,
    dst_host: &str,
    dst_port: u16,
) {
    let _ = state
        .tunnel_audit
        .append(&TunnelAuditEvent {
            id: None,
            tenant_id: session.agent_tenant_id,
            tunnel_session_id: session.tunnel_session_id,
            tunnel_client_id: orig.tunnel_client_id(),
            origin_agent_id: orig.origin_agent_id(),
            agent_id: session.agent_id,
            user_id: orig.owner_user_id,
            at: DateTime::now(),
            kind: TunnelAuditKind::TcpAccept,
            flow_id: Some(flow_id),
            dst_host: Some(dst_host.to_string()),
            dst_port: Some(dst_port),
            bytes_in: 0,
            bytes_out: 0,
            message_count: 0,
            duration_ms: None,
            relay: RelayMode::Direct,
            client_src_ip: None,
            agent_src_port: None,
            client_version: orig.client_version.clone(),
            client_os: orig.client_os,
            reason: None,
        })
        .await;
}

#[allow(clippy::too_many_arguments)]
async fn audit_tcp_reject(
    state: &NetworkState,
    session: &TunnelSession,
    orig: &Originator,
    flow_id: u32,
    dst_host: &str,
    dst_port: u16,
    kind: RejectKind,
    reason: &str,
) {
    let _ = state
        .tunnel_audit
        .append(&TunnelAuditEvent {
            id: None,
            tenant_id: session.agent_tenant_id,
            tunnel_session_id: session.tunnel_session_id,
            tunnel_client_id: orig.tunnel_client_id(),
            origin_agent_id: orig.origin_agent_id(),
            agent_id: session.agent_id,
            user_id: orig.owner_user_id,
            at: DateTime::now(),
            kind: TunnelAuditKind::TcpReject,
            flow_id: Some(flow_id),
            dst_host: Some(dst_host.to_string()),
            dst_port: Some(dst_port),
            bytes_in: 0,
            bytes_out: 0,
            message_count: 0,
            duration_ms: None,
            relay: RelayMode::Direct,
            client_src_ip: None,
            agent_src_port: None,
            client_version: orig.client_version.clone(),
            client_os: orig.client_os,
            reason: Some(format!("{kind:?}: {reason}")),
        })
        .await;
}

async fn audit_peer_close(state: &NetworkState, session: &TunnelSession, orig: &Originator) {
    let _ = state
        .tunnel_audit
        .append(&TunnelAuditEvent {
            id: None,
            tenant_id: session.agent_tenant_id,
            tunnel_session_id: session.tunnel_session_id,
            tunnel_client_id: orig.tunnel_client_id(),
            origin_agent_id: orig.origin_agent_id(),
            agent_id: session.agent_id,
            user_id: orig.owner_user_id,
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
            client_version: orig.client_version.clone(),
            client_os: orig.client_os,
            reason: None,
        })
        .await;
}

/// The end of a session a tunnel client's socket held: its exit is told the
/// session ended, with `reason` (not told without one), the session leaves the
/// session map and the by-exit index, and its close is audited. The close arm,
/// a new open (for the session it replaces) and the socket's teardown each end
/// a session through here.
async fn end_session(
    state: &NetworkState,
    orig: &Originator,
    ended: Held,
    reason: Option<CloseReason>,
) {
    if let Some((exit, msg)) = ended.terminate(orig, reason) {
        let _ = state.fleet.rc_hub.send_to_agent(exit, msg);
    }
    let s = ended.session;
    state.tunnel_clients_by_session.remove(&s.tunnel_session_id);
    unindex_session_target(
        &state.tunnel_sessions_by_target_agent,
        s.agent_id,
        s.tunnel_session_id,
    );
    state.tunnel_flows.end_session(s.tunnel_session_id);
    audit_peer_close(state, &s, orig).await;
}

// ─────────────────────────────────────────────────────────────────────────────
// Wire helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Push `msg` onto the per-connection outbound channel. The socket's
/// writer (a tunnel client's write side, an agent socket's pump)
/// serialises + writes it. A closed channel means the socket has gone
/// away or its writer exited — log + drop.
async fn send_msg(outbound: &mpsc::Sender<ServerMsg>, msg: ServerMsg) {
    if let Err(e) = outbound.send(msg).await {
        debug!(%e, "outbound channel closed; dropping ServerMsg");
    }
}

async fn send_error(orig: &Originator, session_id: Option<ObjectId>, code: &str, message: &str) {
    orig.reply(ServerMsg::Error {
        session_id,
        code: code.into(),
        message: message.into(),
        open_nonce: None,
    })
    .await;
}

// ─────────────────────────────────────────────────────────────────────────────
// Client → agent relays for `TcpHalfClose` / `TcpClosed`
// ─────────────────────────────────────────────────────────────────────────────

/// Relay a `ClientMsg::TcpHalfClose` from the tunnel-client to the
/// connected agent. Audit-only on the data plane (the in-band SCTP
/// sentinel does the actual mailbox close on the peer); this message
/// gives the agent's audit path a half-close event to record.
async fn relay_half_close_to_agent(
    state: &NetworkState,
    session: Option<&TunnelSession>,
    tunnel_client_id: ObjectId,
    request_session_id: ObjectId,
    flow_id: u32,
    direction: roomler_ai_remote_control::signaling::Direction,
) {
    let Some(s) = session else {
        debug!(%tunnel_client_id, %flow_id, "half-close on dead session — ignoring");
        return;
    };
    if s.tunnel_session_id != request_session_id {
        debug!(%tunnel_client_id, %flow_id, "half-close with mismatched session_id — ignoring");
        return;
    }
    if let Err(e) = state.fleet.rc_hub.send_to_agent(
        s.agent_id,
        ServerMsg::TcpHalfClose {
            session_id: request_session_id,
            flow_id,
            direction,
        },
    ) {
        debug!(%tunnel_client_id, %flow_id, %e, "half-close relay to agent failed");
    }
}

/// Relay a `ClientMsg::TcpClosed` from the tunnel-client to the
/// agent and append an audit row. The flow is fully closed at this
/// point; `tunnel_audit` records the close reason so admins can
/// reconstruct the lifecycle.
async fn relay_tcp_closed_to_agent(
    state: &NetworkState,
    orig: &Originator,
    session: Option<&TunnelSession>,
    request_session_id: ObjectId,
    flow_id: u32,
    reason: CloseReason,
    // `(bytes_in, bytes_out)` as the reporting endpoint counted them.
    bytes: (u64, u64),
) {
    let Some(s) = session else {
        return;
    };
    if s.tunnel_session_id != request_session_id {
        return;
    }
    state
        .tunnel_flows
        .remove(request_session_id, flow_id, false);
    if let Err(e) = state.fleet.rc_hub.send_to_agent(
        s.agent_id,
        ServerMsg::TcpClosed {
            session_id: request_session_id,
            flow_id,
            reason,
        },
    ) {
        debug!(origin = %orig.log_id(), %flow_id, %e, "tcp-closed relay to agent failed");
    }
    audit_tcp_close(state, s, orig, flow_id, reason, bytes).await;
}

/// UDP analogue of [`relay_tcp_closed_to_agent`]: relay a UDP-flow close
/// to the agent + append an audit row. Reuses [`audit_tcp_close`] — the
/// close accounting is L4-agnostic (flow_id + reason).
async fn relay_udp_closed_to_agent(
    state: &NetworkState,
    orig: &Originator,
    session: Option<&TunnelSession>,
    request_session_id: ObjectId,
    flow_id: u32,
    reason: CloseReason,
) {
    let Some(s) = session else {
        return;
    };
    if s.tunnel_session_id != request_session_id {
        return;
    }
    state.tunnel_flows.remove(request_session_id, flow_id, true);
    if let Err(e) = state.fleet.rc_hub.send_to_agent(
        s.agent_id,
        ServerMsg::UdpClosed {
            session_id: request_session_id,
            flow_id,
            reason,
        },
    ) {
        debug!(origin = %orig.log_id(), %flow_id, %e, "udp-closed relay to agent failed");
    }
    // UDP flows carry no byte counts: SOCKS5 UDP-ASSOCIATE datagrams run
    // on per-flow `FlowStats` with no session aggregate, and `UdpClosed`
    // has no counters to forward. Zero here means "not counted", same as
    // a pre-wave-3 client — not "no traffic".
    audit_tcp_close(state, s, orig, flow_id, reason, (0, 0)).await;
}

/// Relay a tunnel-client SDP offer to the agent. Cheap session_id
/// validation only — the heavy gates (cross-tenant, agent online)
/// already fired on TunnelOpen, so reaching here means the session
/// is sound. #4749 — nothing is relayed once the server has ended the
/// originator's connection ([`relay_exit`]).
async fn relay_sdp_offer_to_agent(
    state: &NetworkState,
    orig: &Originator,
    session: Option<&TunnelSession>,
    request_session_id: ObjectId,
    sdp: String,
) {
    let Some(exit) = relay_exit(orig, session, request_session_id) else {
        debug!(%request_session_id, "SDP offer relays nothing: no such session, or its origin was ended");
        return;
    };
    if let Err(e) = state.fleet.rc_hub.send_to_agent(
        exit,
        ServerMsg::TunnelSdpOffer {
            session_id: request_session_id,
            sdp,
        },
    ) {
        warn!(%request_session_id, %e, "SDP offer relay to agent failed");
    }
}

/// Relay a tunnel ICE candidate to the agent. Symmetric to
/// [`relay_sdp_offer_to_agent`].
async fn relay_ice_to_agent(
    state: &NetworkState,
    orig: &Originator,
    session: Option<&TunnelSession>,
    request_session_id: ObjectId,
    candidate: serde_json::Value,
) {
    let Some(exit) = relay_exit(orig, session, request_session_id) else {
        return;
    };
    if let Err(e) = state.fleet.rc_hub.send_to_agent(
        exit,
        ServerMsg::TunnelIce {
            session_id: request_session_id,
            candidate,
        },
    ) {
        debug!(%request_session_id, %e, "tunnel ICE relay to agent failed");
        roomler_ai_mod_fleet::nudge::note_agent_offline_evidence(
            state,
            exit.to_hex(),
            "tunnel_ice",
        );
    }
}

/// Relay the tunnel-client's QUIC relay candidate(s) to the agent so it
/// can install a TURN permission for the client's relay address before
/// the QUIC handshake (Phase 3c). Mirror of [`relay_ice_to_agent`].
async fn relay_quic_candidate_to_agent(
    state: &NetworkState,
    orig: &Originator,
    session: Option<&TunnelSession>,
    request_session_id: ObjectId,
    addrs: Vec<String>,
) {
    let Some(exit) = relay_exit(orig, session, request_session_id) else {
        return;
    };
    if let Err(e) = state.fleet.rc_hub.send_to_agent(
        exit,
        ServerMsg::TunnelQuicCandidate {
            session_id: request_session_id,
            addrs,
        },
    ) {
        debug!(%request_session_id, %e, "tunnel QUIC candidate relay to agent failed");
    }
}

/// Append the flow-close audit row.
///
/// `bytes` = `(in, out)` **as the reporting endpoint counted them**. The
/// server cannot measure this itself — tunnel payload rides the peer-to-peer
/// data channel — which is why these two columns held a literal 0 on every
/// row written before wave 3, and why the tunnel byte series was flat.
/// `(0, 0)` from a pre-wave-3 client is therefore still the honest answer:
/// nobody counted.
async fn audit_tcp_close(
    state: &NetworkState,
    session: &TunnelSession,
    orig: &Originator,
    flow_id: u32,
    reason: CloseReason,
    bytes: (u64, u64),
) {
    let _ = state
        .tunnel_audit
        .append(&TunnelAuditEvent {
            id: None,
            tenant_id: session.agent_tenant_id,
            tunnel_session_id: session.tunnel_session_id,
            tunnel_client_id: orig.tunnel_client_id(),
            origin_agent_id: orig.origin_agent_id(),
            agent_id: session.agent_id,
            user_id: orig.owner_user_id,
            at: DateTime::now(),
            kind: TunnelAuditKind::TcpClosed,
            flow_id: Some(flow_id),
            dst_host: None,
            dst_port: None,
            bytes_in: bytes.0,
            bytes_out: bytes.1,
            message_count: 0,
            duration_ms: None,
            relay: RelayMode::Direct,
            client_src_ip: None,
            agent_src_port: None,
            client_version: orig.client_version.clone(),
            client_os: orig.client_os,
            reason: Some(format!("{reason:?}")),
        })
        .await;
}

// ─────────────────────────────────────────────────────────────────────────────
// Revocation re-check (lifted from T1 stub, now sends typed ServerMsg)
// ─────────────────────────────────────────────────────────────────────────────

/// The tunnel-client connection's end signal: the server ends this connection
/// itself. Sets `orig.server_ended`, so the client's ack and the teardown also
/// ask the exit to close, and returns the terminate the held session's exit
/// gets at once: where to send it and the frame. `None` when the connection
/// holds no session, and when its exit has been told: the connection loop's
/// end-signal arm calls it, and so does the check's end ([`end_socket`]), and
/// the exit is told once, by whichever gets there first. Nothing tells it
/// again for that session ([`Held::terminate`]).
fn exit_end(orig: &Originator, held: &HeldSession) -> Option<(ObjectId, ServerMsg)> {
    orig.server_ended.set();
    let mut guard = held.lock();
    let held = guard.as_mut().filter(|held| !held.told)?;
    held.told = true;
    Some((
        held.session.agent_id,
        orig.exit_terminate(
            held.session.tunnel_session_id,
            CloseReason::ServerTerminated,
        ),
    ))
}

/// The check's half of the end signal. Sets `server_ended` first, so the
/// client's ack and the teardown ask the exit to close whenever the loop
/// gets to them, then hands the loop the signal and waits for it to have
/// told the session's exit, at most `within`. Returns whether it did.
async fn signal_end(
    server_ended: &roomler_core::ServerEnded,
    end_tx: &mpsc::Sender<oneshot::Sender<()>>,
    within: Duration,
) -> bool {
    server_ended.set();
    let told = async {
        let (told_tx, told_rx) = oneshot::channel();
        end_tx.send(told_tx).await.ok()?;
        told_rx.await.ok()
    };
    matches!(tokio::time::timeout(within, told).await, Ok(Some(())))
}

/// #4574 — the socket loop's answer to a tunnel client's `rc:tunnel.open`,
/// ahead of [`handle_tunnel_open`]: `Some((code, message))` for the `rc:error`
/// that refuses it, `None` to hand it on. Each open asks the admission rule,
/// [`tunnel_admission::admission`], on the client's row read for this open,
/// deleted or not (`find_any_in_tenant`, as the 60 s check reads it: a
/// tombstone is an answer), with the generation the socket was admitted at,
/// and on its owner's membership, read for this open (FR-163).
/// One rule answers every path that asks whether a tunnel client may act, as
/// step 3b of [`handle_tunnel_open`] does for an agent origin.
/// - the rule refuses: `origin_revoked` and the rule's reason. The clients'
///   classifier, `tunnel_core::refusal::refused_for_good`, reads that code as
///   it reads `rc:tunnel.revoked`, a refusal that cannot heal, comparing the
///   code with `==`, never an error's text.
/// - the row or the membership cannot be read: `origin_lookup_failed`, which the classifier does
///   not name, so the open is retried: a database wobble never ends a healthy client's route.
async fn open_refusal(
    state: &NetworkState,
    tenant_id: ObjectId,
    tunnel_client_id: ObjectId,
    admitted_gen: u32,
) -> Option<(&'static str, String)> {
    let admission = match state
        .tunnel_clients
        .find_any_in_tenant(tenant_id, tunnel_client_id)
        .await
    {
        Ok(client) => {
            tunnel_admission::admission(
                &state.tenants,
                &client,
                admitted_gen,
                state.fleet.settings.rc.token_generation_check,
            )
            .await
        }
        Err(e) => Err(e),
    };
    match admission {
        Ok(refusal) => {
            let refusal = refusal?;
            info!(%tunnel_client_id, reason = refusal.reason(), "tunnel open refused by the admission rule");
            Some(("origin_revoked", refusal.reason().to_string()))
        }
        Err(e) => {
            warn!(%tunnel_client_id, %e, "tunnel open refused: the tunnel client's row or its owner's membership could not be read");
            Some((
                "origin_lookup_failed",
                "originating tunnel client could not be read; retry the open".to_string(),
            ))
        }
    }
}

/// #4639 — step 3b of [`handle_tunnel_open`]: the answer to an `rc:tunnel.open`
/// that a device sends over its own agent socket, as [`open_refusal`] is to a
/// tunnel client's: `Some((code, message))` for the `rc:error` that refuses it,
/// `None` to go on. The device's row is read for this open, deleted or not
/// (`find_by_id`: a tombstone is an answer), and judged by fleet's one rule for
/// a device, [`refusal_reason`](roomler_ai_mod_fleet::auth_agent::refusal_reason),
/// which reads the deletion before the status.
/// - the rule refuses: `origin_revoked` and the rule's reason, the code a refused
///   tunnel client's open gets, which every client reads as a refusal that cannot
///   heal (`tunnel_core::refusal::refused_for_good`).
/// - the row cannot be read, a missing one included: `origin_lookup_failed`,
///   which every client retries, so a database wobble never ends a healthy
///   device's route. A row that is gone is a removed temporary device's: its
///   removal deletes the row outright.
async fn agent_origin_refusal(
    state: &NetworkState,
    origin_id: ObjectId,
) -> Option<(&'static str, String)> {
    match state.fleet.agents.base.find_by_id(origin_id).await {
        Ok(origin) => {
            let reason = roomler_ai_mod_fleet::auth_agent::refusal_reason(&origin)?;
            info!(origin = %origin_id, reason, "tunnel open refused: the originating device's row refuses it");
            Some(("origin_revoked", reason.to_string()))
        }
        Err(e) => {
            warn!(origin = %origin_id, %e, "tunnel open refused: the originating device's row could not be read");
            Some((
                "origin_lookup_failed",
                "originating device could not be read; retry the open".to_string(),
            ))
        }
    }
}

/// Why a tunnel client's write side ended.
#[derive(Debug, PartialEq, Eq)]
enum WriteEnd {
    /// A write failed, or did not complete within the send deadline
    /// (`timed_out`): a lost link.
    Lost { timed_out: bool },
    /// The server's end: what was queued and the close were written, or one of
    /// those writes failed or ran out of time, and the rest were not made.
    Closed,
    /// Nothing can be queued any more: every sender has gone.
    QueueClosed,
}

/// #4649 — the one writer of a tunnel client's socket, which owns the sink. It
/// writes the queue's frames in order; #4571's keepalive Ping every
/// `ping_every`, as the DERP socket's write task sends its own (`derp.rs`);
/// and, on the server's end ([`WriteSide::end`]), what is queued and then the
/// close. Each write completes within `deadline`'s time for its frame
/// ([`write`]; the close within the base), or the writer ends with
/// [`WriteEnd::Lost`] and the connection loop, which selects on this task,
/// ends the socket as a lost link. A client answers each Ping while it reads
/// (tungstenite does it), so every released `roomler` stays inside the
/// receive deadline. #4662 — each frame's bytes leave `bytes` as the frame
/// leaves the queue.
async fn write_side<S>(
    mut sink: S,
    mut queue: mpsc::Receiver<ServerMsg>,
    bytes: QueuedBytes,
    mut end: mpsc::Receiver<oneshot::Sender<()>>,
    ping_every: Duration,
    deadline: SendDeadline,
) -> WriteEnd
where
    S: Sink<Message> + Unpin,
{
    let mut tick = tokio::time::interval(ping_every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick is now: the first Ping goes one period in.
    tick.tick().await;
    loop {
        let frame = tokio::select! {
            biased;
            Some(done) = end.recv() => {
                // The queue in order until it reads empty, then the close: what
                // was queued before `rc:tunnel.revoked`, the revoked frame, then
                // whatever another producer queued behind it by then. A failed
                // write stops the drain, and no close follows it.
                let mut written = true;
                while written {
                    let Ok(msg) = queue.try_recv() else { break };
                    if let Some(frame) = bytes.take(&msg) {
                        written = write(&mut sink, frame, deadline).await.is_ok();
                    }
                }
                if written {
                    let _ = tokio::time::timeout(deadline.for_len(0), sink.close()).await;
                }
                let _ = done.send(());
                return WriteEnd::Closed;
            }
            _ = tick.tick() => Message::Ping(Vec::new().into()),
            msg = queue.recv() => match msg {
                Some(msg) => match bytes.take(&msg) {
                    Some(frame) => frame,
                    None => continue,
                },
                None => return WriteEnd::QueueClosed,
            },
        };
        if let Err(lost) = write(&mut sink, frame, deadline).await {
            return lost;
        }
    }
}

/// One frame onto the sink, within `deadline`'s time for it: the base, and
/// #4680, its bytes at the floor ([`SendDeadline::for_len`], counted as
/// [`weight`] counts them). [`WriteEnd::Lost`] for a write that failed or did
/// not complete in time.
async fn write<S>(sink: &mut S, frame: Message, deadline: SendDeadline) -> Result<(), WriteEnd>
where
    S: Sink<Message> + Unpin,
{
    let within = deadline.for_len(weight(&frame));
    match tokio::time::timeout(within, sink.send(frame)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(WriteEnd::Lost { timed_out: false }),
        Err(_) => Err(WriteEnd::Lost { timed_out: true }),
    }
}

/// #4680 — what a frame counts toward its write's deadline: its payload, as
/// core's writer counts it (`roomler_core::ws::writer`). A Ping's is empty, so
/// a Ping gets the base.
fn weight(frame: &Message) -> usize {
    match frame {
        Message::Text(text) => text.len(),
        Message::Binary(data) | Message::Ping(data) | Message::Pong(data) => data.len(),
        Message::Close(_) => 0,
    }
}

/// `msg` as the text frame the socket carries; `None`, logged, for one that
/// does not serialise, as the fleet pump skips it.
fn text_frame(msg: &ServerMsg) -> Option<Message> {
    match serde_json::to_string(msg) {
        Ok(json) => Some(Message::text(json)),
        Err(e) => {
            warn!(%e, "serializing ServerMsg failed");
            None
        }
    }
}

/// #4649 — what the server's end holds of a tunnel client's write side.
#[derive(Clone)]
struct WriteSide {
    /// The end request: the write side sends what is queued, then the close,
    /// and answers.
    end: mpsc::Sender<oneshot::Sender<()>>,
    abort: tokio::task::AbortHandle,
}

impl WriteSide {
    /// The server's end of the socket's write side. `revoked` is queued behind what
    /// is queued, and then the end request is sent: the write side writes the queue
    /// in order until it reads empty, and then the close. So `revoked` follows every
    /// frame queued before it, and a frame another producer queues behind it before
    /// the queue reads empty follows it. A keepalive Ping can go out until the end
    /// request is taken, never after. All of it is given `within`; the write side is
    /// then ended.
    async fn end(&self, queue: &mpsc::Sender<ServerMsg>, revoked: ServerMsg, within: Duration) {
        let (done, written) = oneshot::channel();
        let sent = async {
            if queue.send(revoked).await.is_ok() && self.end.send(done).await.is_ok() {
                let _ = written.await;
            }
        };
        if tokio::time::timeout(within, sent).await.is_err() {
            debug!(
                within_s = within.as_secs(),
                "tunnel-client WS end reached its bound; the write side is ended"
            );
        }
        self.abort.abort();
    }
}

/// #4649 — the server's end of a tunnel client's socket, as its 60 s check
/// starts it on a refusal. It completes in bounded time:
/// 1. the connection loop tells the held session's exit, if it answers within
///    `told_within` ([`signal_end`]); otherwise this tells it, through
///    `tell_exit`. [`exit_end`] tells it once, whoever gets there first;
/// 2. the write side writes `revoked` behind what was queued before it, then any
///    frame queued behind it before the queue reads empty, then the close, within
///    `close_within` ([`WriteSide::end`]), and is then ended.
///
/// The loop, which selects on the write side, then ends the socket through
/// its teardown, which drops the connection. Worst case, `told_within` +
/// `close_within` (10 s) from the refusal to the write side's end: each step
/// has its own bound.
#[allow(clippy::too_many_arguments)]
async fn end_socket(
    orig: &Originator,
    held: &HeldSession,
    end_tx: &mpsc::Sender<oneshot::Sender<()>>,
    write: &WriteSide,
    revoked: ServerMsg,
    tell_exit: impl Fn(ObjectId, ServerMsg),
    told_within: Duration,
    close_within: Duration,
) {
    // The connection loop tells the session's exit first; past
    // `told_within`, the end tells it.
    signal_end(&orig.server_ended, end_tx, told_within).await;
    if let Some((exit, msg)) = exit_end(orig, held) {
        info!(origin = %orig.log_id(), %exit, "tunnel-client connection ends; the session's exit closes its connection");
        tell_exit(exit, msg);
    }
    write.end(&orig.outbound_tx, revoked, close_within).await;
}

#[allow(clippy::too_many_arguments)]
fn spawn_revocation_check(
    state: NetworkState,
    orig: Originator,
    held: HeldSession,
    write: WriteSide,
    end_tx: mpsc::Sender<oneshot::Sender<()>>,
    tunnel_client_id: ObjectId,
    tenant_id: ObjectId,
    admitted_gen: u32,
    presence: PresenceRecord,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(REVOCATION_CHECK_INTERVAL);
        tick.tick().await;
        loop {
            tick.tick().await;
            // ANY, deliberately (#1829): this read's job IS the tombstone.
            // The upgrade's rule, `tunnel_admission::admission`, decides
            // between the heartbeat arm and the typed `rc:tunnel.revoked`
            // kick below, while the `Err` arm means "row unreadable" (or the
            // owner's membership, FR-163) and keeps the socket OPEN (a Mongo
            // blip must not revoke a healthy fleet): the next check reads
            // again. A LIVE lookup would fold a removal into that `Err` arm
            // — and a deleted client would never be kicked, for as long as
            // its session lived.
            let admission = match state
                .tunnel_clients
                .find_any_in_tenant(tenant_id, tunnel_client_id)
                .await
            {
                Ok(c) => {
                    tunnel_admission::admission(
                        &state.tenants,
                        &c,
                        admitted_gen,
                        state.fleet.settings.rc.token_generation_check,
                    )
                    .await
                }
                Err(e) => Err(e),
            };
            match admission {
                Ok(None) => {
                    let _ = state.tunnel_clients.touch_heartbeat(tunnel_client_id).await;
                    presence.refresh().await;
                }
                Ok(Some(refusal)) => {
                    info!(%tunnel_client_id, reason = refusal.reason(), "tunnel-client revoked mid-session; closing WS");
                    let revoked = ServerMsg::TunnelRevoked {
                        reason: refusal.reason().into(),
                    };
                    let tell_exit = |exit, msg| {
                        let _ = state.fleet.rc_hub.send_to_agent(exit, msg);
                    };
                    end_socket(
                        &orig,
                        &held,
                        &end_tx,
                        &write,
                        revoked,
                        tell_exit,
                        END_TOLD_WITHIN,
                        END_CLOSE_WITHIN,
                    )
                    .await;
                    return;
                }
                Err(e) => {
                    warn!(
                        %tunnel_client_id, %e,
                        "tunnel-client revocation re-check lookup failed; keeping connection open"
                    );
                    // #4553 — the socket stays open, so its presence does.
                    presence.refresh().await;
                }
            }
        }
    })
}

/// #4553 — a tunnel client's presence on this pod, as its sockets write it,
/// read by `fleet::agent::derive_tunnel_client_presence` as an agent's is
/// (Phase A-1): each socket's seat in this pod's registry and, on a pod with
/// a directory, the client's cross-pod record (`directory::tunnel_client_key`,
/// TTL `TUNNEL_CLIENT_TTL_SECS`).
///
/// The record follows the directory's rules for a connection-bound entity,
/// with the client's sockets on this pod as ONE registration: they share one
/// token ([`TunnelClientSockets`]), as an agent's hub slot holds one.
/// - claimed at connect with `claim_if_newer`: newest wins, by the time each
///   pod minted its token, so a socket made later on another pod keeps the
///   record however the two writes land;
/// - refreshed by the 60 s check with `refresh_if_mine`, the token read live:
///   ours or gone is set again (a record lost to a Redis blip heals within one
///   check), another pod's is left alone;
/// - released compare-and-delete when the client's LAST socket here closes,
///   so an old pod's late close never takes a newer socket's record with it.
///
/// `status` is never written: it is the admin's, and with two pods a
/// disconnect write could land after a reconnect on the other pod.
#[derive(Clone)]
struct PresenceRecord {
    sockets: Arc<TunnelClientSockets>,
    client: ObjectId,
    /// `None` on a pod with no directory: there the seat alone answers, and
    /// only on this pod.
    dir: Option<OwnershipDirectory>,
    key: String,
}

impl PresenceRecord {
    /// Seat one socket of `client` on this pod and claim the record with the
    /// client's token here.
    async fn open(state: &NetworkState, client: ObjectId) -> (TunnelClientSeat, Self) {
        let record = Self {
            sockets: state.fleet.tunnel_client_sockets.clone(),
            client,
            dir: state.cluster_directory.clone(),
            key: tunnel_client_key(&client.to_hex()),
        };
        let (seat, token) = record.sockets.sit(client, || {
            record
                .dir
                .as_ref()
                .map(|dir| dir.owner_token(&ObjectId::new().to_hex()))
        });
        if let (Some(dir), Some(token)) = (&record.dir, &token) {
            match dir
                .claim_if_newer(&record.key, token, TUNNEL_CLIENT_TTL_SECS)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    debug!(%client, "tunnel-client presence record already holds this token or a newer one")
                }
                Err(e) => warn!(
                    %client, %e,
                    "tunnel-client presence claim failed; the 60 s check claims it again"
                ),
            }
        }
        (seat, record)
    }

    /// The 60 s check's refresh. Nothing to write on a pod with no directory,
    /// or once the shutdown release took the token.
    async fn refresh(&self) {
        let (Some(dir), Some(token)) = (&self.dir, self.sockets.token(self.client)) else {
            return;
        };
        match dir
            .refresh_if_mine(&self.key, &token, TUNNEL_CLIENT_TTL_SECS)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                debug!(client = %self.client, "another pod holds this tunnel client's presence record")
            }
            Err(e) => debug!(client = %self.client, %e, "tunnel-client presence refresh failed"),
        }
    }

    /// The socket's end: its seat leaves. If it was the client's last socket
    /// on this pod, the record is released if it is still ours.
    async fn close(&self, seat: TunnelClientSeat) {
        let Some(token) = seat.leave() else {
            return;
        };
        if let Some(dir) = &self.dir
            && let Err(e) = dir.release(&self.key, &token).await
        {
            debug!(client = %self.client, %e, "tunnel-client presence release failed; its TTL ends the record");
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// P3b-2: an agent driving the tunnel-CLIENT role over its own agent WS
// ─────────────────────────────────────────────────────────────────────────────

/// Agent-WS interception for the tunnel-CLIENT role (P3b-2, identity model
/// (b)). An enrolled agent may ORIGINATE tunnel-client sessions over its
/// own agent WS. This runs FIRST in the agent read-loop — ahead of the
/// target-side [`crate::agent_arms::relay_tunnel_msg_from_agent`] —
/// and consumes the variants where THIS agent acts as the tunnel
/// *originator*, driving the same subject-agnostic handlers with
/// `Principal::Agent`.
///
/// Returns `None` when consumed; `Some(parsed)` to pass the message on to
/// the target-side handler (this agent is the tunnel TARGET for that
/// session, not its originator).
///
/// Demux (P3b-2 Risk 1). The client-only-by-type variants
/// (`TunnelHello` / `TunnelOpen` / `Tcp|UdpForwardRequest` /
/// `TunnelSdpOffer` / `TunnelQuicCandidate`) are always originator-side
/// here — an agent never emits them as a target. The genuinely
/// bidirectional ones (`TunnelIce` / `TunnelTerminate` / `TcpHalfClose` /
/// `TcpClosed` / `UdpClosed`) are consumed ONLY for a session THIS agent
/// originated (`session_id ∈ sessions`); otherwise they fall through so
/// the existing target-side path relays the agent's answer back to the far
/// originating client. The reply path for an originated session reuses
/// `tunnel_clients_by_session[session_id]` — registered on open with the
/// agent's OWN outbound channel — so a target's answers reach this agent's
/// socket unchanged.
pub async fn relay_tunnel_client_msg_from_agent(
    state: &NetworkState,
    orig: &Originator,
    sessions: &mut std::collections::HashMap<ObjectId, TunnelSession>,
    supported_transports: &mut Vec<String>,
    parsed: ClientMsg,
) -> Option<ClientMsg> {
    match parsed {
        ClientMsg::TunnelHello {
            role: _,
            version,
            supported_transports: advertised,
        } => {
            debug!(agent = %orig.log_id(), %version, ?advertised, "agent tunnel-client hello");
            *supported_transports = advertised;
            None
        }
        ClientMsg::TunnelOpen {
            agent_id,
            transport,
            open_nonce,
            derp_pubkey,
            net_grant,
        } => {
            if let Some(s) = handle_tunnel_open(
                state,
                orig,
                agent_id,
                transport,
                open_nonce,
                derp_pubkey,
                // FR-137 S-B3 — refused if present.
                net_grant,
                supported_transports,
                None,
            )
            .await
            {
                // PR-1 — mirror into the by-ORIGIN index (the per-conn
                // map below is invisible to the nudge busy check; without
                // this a routes-only agent read as idle and got cycled).
                if let Some(origin_agent) = orig.origin_agent_id() {
                    state
                        .tunnel_sessions_by_origin_agent
                        .entry(origin_agent)
                        .or_default()
                        .insert(s.tunnel_session_id);
                }
                sessions.insert(s.tunnel_session_id, s);
            }
            None
        }
        ClientMsg::TcpForwardRequest {
            session_id,
            flow_id,
            dst_host,
            dst_port,
        } => {
            handle_forward_request(
                ProtocolKind::Tcp,
                state,
                orig,
                sessions.get(&session_id),
                session_id,
                flow_id,
                &dst_host,
                dst_port,
            )
            .await;
            None
        }
        ClientMsg::UdpForwardRequest {
            session_id,
            flow_id,
            dst_host,
            dst_port,
        } => {
            handle_forward_request(
                ProtocolKind::Udp,
                state,
                orig,
                sessions.get(&session_id),
                session_id,
                flow_id,
                &dst_host,
                dst_port,
            )
            .await;
            None
        }
        ClientMsg::TunnelSdpOffer { session_id, sdp } => {
            relay_sdp_offer_to_agent(state, orig, sessions.get(&session_id), session_id, sdp).await;
            None
        }
        ClientMsg::TunnelQuicCandidate { session_id, addrs } => {
            relay_quic_candidate_to_agent(
                state,
                orig,
                sessions.get(&session_id),
                session_id,
                addrs,
            )
            .await;
            None
        }
        // ── genuinely bidirectional: consume only if WE originated it ──
        ClientMsg::TunnelIce {
            session_id,
            candidate,
        } => {
            if sessions.contains_key(&session_id) {
                relay_ice_to_agent(
                    state,
                    orig,
                    sessions.get(&session_id),
                    session_id,
                    candidate,
                )
                .await;
                None
            } else {
                Some(ClientMsg::TunnelIce {
                    session_id,
                    candidate,
                })
            }
        }
        ClientMsg::TcpHalfClose {
            session_id,
            flow_id,
            direction,
        } => {
            if sessions.contains_key(&session_id) {
                relay_half_close_to_agent(
                    state,
                    sessions.get(&session_id),
                    orig.log_id(),
                    session_id,
                    flow_id,
                    direction,
                )
                .await;
                None
            } else {
                Some(ClientMsg::TcpHalfClose {
                    session_id,
                    flow_id,
                    direction,
                })
            }
        }
        ClientMsg::TcpClosed {
            session_id,
            flow_id,
            reason,
            bytes_in,
            bytes_out,
        } => {
            if sessions.contains_key(&session_id) {
                relay_tcp_closed_to_agent(
                    state,
                    orig,
                    sessions.get(&session_id),
                    session_id,
                    flow_id,
                    reason,
                    (bytes_in, bytes_out),
                )
                .await;
                None
            } else {
                Some(ClientMsg::TcpClosed {
                    session_id,
                    flow_id,
                    reason,
                    bytes_in,
                    bytes_out,
                })
            }
        }
        ClientMsg::UdpClosed {
            session_id,
            flow_id,
            reason,
        } => {
            if sessions.contains_key(&session_id) {
                relay_udp_closed_to_agent(
                    state,
                    orig,
                    sessions.get(&session_id),
                    session_id,
                    flow_id,
                    reason,
                )
                .await;
                None
            } else {
                Some(ClientMsg::UdpClosed {
                    session_id,
                    flow_id,
                    reason,
                })
            }
        }
        ClientMsg::TunnelTerminate { session_id, reason } => {
            if let Some(s) = sessions.remove(&session_id) {
                // FR-158 P2 — the opener's own end ends a kept session's
                // record too.
                if let Some(origin_agent) = orig.origin_agent_id() {
                    crate::tunnel_resume::asked_end(
                        state,
                        s.tunnel_session_id,
                        origin_agent,
                        roomler_ai_remote_control::models::TunnelEndSource::Client,
                        reason,
                    );
                }
                // We originated this session — tear it down like the
                // tunnel-client socket's terminate arm: tell the target
                // agent, drop the reply-channel registration, audit close.
                let _ = state
                    .fleet
                    .rc_hub
                    .send_to_agent(s.agent_id, orig.exit_terminate(s.tunnel_session_id, reason));
                state.tunnel_clients_by_session.remove(&s.tunnel_session_id);
                unindex_session_target(
                    &state.tunnel_sessions_by_target_agent,
                    s.agent_id,
                    s.tunnel_session_id,
                );
                if let Some(origin_agent) = orig.origin_agent_id() {
                    unindex_session_target(
                        &state.tunnel_sessions_by_origin_agent,
                        origin_agent,
                        s.tunnel_session_id,
                    );
                }
                state.tunnel_flows.end_session(s.tunnel_session_id);
                audit_peer_close(state, &s, orig).await;
                None
            } else {
                Some(ClientMsg::TunnelTerminate { session_id, reason })
            }
        }
        // Everything else — target-side answers + non-tunnel rc:* — passes
        // through to the target-side interception / Hub.
        other => Some(other),
    }
}

/// Tear down every tunnel session an agent originated when its WS drops.
/// Mirrors the tunnel-client socket's disconnect path: for each session,
/// tell the target agent, drop the reply-channel registration, and audit
/// the close. Consumes the map. FR-158 P2: a kept session whose client half
/// this connection holds is detached for its window instead, and one another
/// connection holds is left to it ([`crate::tunnel_resume::on_client_teardown`]).
pub async fn teardown_agent_originated_sessions(
    state: &NetworkState,
    orig: &Originator,
    sessions: std::collections::HashMap<ObjectId, TunnelSession>,
) {
    for (_session_id, s) in sessions {
        match crate::tunnel_resume::on_client_teardown(state, orig, s.tunnel_session_id) {
            crate::tunnel_resume::Teardown::Today => {}
            crate::tunnel_resume::Teardown::Detached
            | crate::tunnel_resume::Teardown::LeftAlone => continue,
        }
        state.tunnel_clients_by_session.remove(&s.tunnel_session_id);
        unindex_session_target(
            &state.tunnel_sessions_by_target_agent,
            s.agent_id,
            s.tunnel_session_id,
        );
        // PR-1 — the by-ORIGIN twin (same shape, keyed by the closing
        // originator; see the TunnelOpen relay arm's mirror insert).
        if let Some(origin_agent) = orig.origin_agent_id() {
            unindex_session_target(
                &state.tunnel_sessions_by_origin_agent,
                origin_agent,
                s.tunnel_session_id,
            );
        }
        state.tunnel_flows.end_session(s.tunnel_session_id);
        let _ = state.fleet.rc_hub.send_to_agent(
            s.agent_id,
            orig.exit_terminate(s.tunnel_session_id, CloseReason::ClientShutdown),
        );
        audit_peer_close(state, &s, orig).await;
    }
}

/// Drop one session from the by-target-agent index (see
/// `NetworkState::tunnel_sessions_by_target_agent`), tidying away the agent's
/// entry once its set is empty. The guard is dropped before `remove_if` so
/// the two DashMap operations never overlap on the same shard.
pub(crate) fn unindex_session_target(
    index: &dashmap::DashMap<ObjectId, std::collections::HashSet<ObjectId>>,
    agent_id: ObjectId,
    session_id: ObjectId,
) {
    if let Some(mut set) = index.get_mut(&agent_id) {
        set.remove(&session_id);
    }
    index.remove_if(&agent_id, |_, set| set.is_empty());
}

/// P7 flap resilience: when an agent's WS drops, every tunnel session
/// TARGETING it is dead — the agent's per-connection tunnel peers died with
/// its socket, so even after it reconnects it will reject every forward on
/// those sessions with "tunnel session not open on agent", forever. Push
/// `rc:tunnel.terminate` to each such session's client so its flow
/// supervisor re-opens promptly instead of discovering the corpse one
/// rejected flow at a time. Clients ack with their own `TunnelTerminate`,
/// which runs the normal per-connection teardown + audit; the global
/// reply-channel entry is left for that ack path (pre-P7 clients without
/// the ack still end their session on our terminate, and their entry is
/// swept on their own disconnect, exactly as today).
pub async fn terminate_sessions_targeting_agent(state: &NetworkState, agent_id: ObjectId) {
    // R3 — optional grace before terminating sessions when the target agent's
    // control WS drops. `0` (default) = terminate immediately (pre-R3). `>0` =
    // keep the sessions (their QUIC data plane + the nudge busy-gate index rely
    // on it) and terminate only if the agent is STILL offline after the window.
    // A same-pod re-register (hub) or cross-pod one (fresh foreign Redis
    // presence) cancels it — no explicit cancel registry needed. Pairs with the
    // agent's `tunnel_peers_survive_reattach`.
    let grace = state.settings.rc.tunnel_grace_secs;
    if grace == 0 {
        terminate_agent_sessions_now(state, agent_id).await;
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(grace)).await;
        if state.fleet.rc_hub.is_agent_online(agent_id) {
            debug!(%agent_id, "R3 grace: agent re-registered on this pod — tunnel sessions kept");
            return;
        }
        // A fresh FOREIGN presence record ⇒ the agent re-registered on another
        // pod; keep the sessions (its reclaimed peers serve them). A wedged or
        // unreachable Redis falls through to terminate — fail-safe: never keep a
        // session alive on an unverifiable presence — bounded by the same 250 ms
        // as the open-time rehome probe.
        if let Some(redis) = &state.redis_pubsub
            && let Ok(Ok(Some(_))) = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                redis.agent_presence_foreign(&agent_id.to_hex()),
            )
            .await
        {
            debug!(%agent_id, "R3 grace: agent re-registered on another pod — tunnel sessions kept");
            return;
        }
        info!(%agent_id, grace_secs = grace, "R3 grace expired — agent still offline; terminating tunnel sessions");
        terminate_agent_sessions_now(&state, agent_id).await;
    });
}

/// Immediately terminate every tunnel session targeting `agent_id`: drop the
/// by-target index and push `TunnelTerminate` to each client. The pre-R3
/// behaviour, now also the grace-expiry path.
async fn terminate_agent_sessions_now(state: &NetworkState, agent_id: ObjectId) {
    let Some((_, session_ids)) = state.tunnel_sessions_by_target_agent.remove(&agent_id) else {
        return;
    };
    // FR-158 P2 — a kept session stays indexed and goes on: the socket's own
    // teardown already took out what it held ([`crate::tunnel_resume`]).
    let (kept, session_ids) = crate::tunnel_resume::split_kept(state, session_ids);
    if !kept.is_empty() {
        state
            .tunnel_sessions_by_target_agent
            .entry(agent_id)
            .or_default()
            .extend(kept);
    }
    for sid in session_ids {
        // FR-163 P2 — the exit's flows died with its peers.
        state.tunnel_flows.end_session(sid);
        // Clone the queue out of the map guard: the guard is held for the
        // clone alone.
        let queue = state
            .tunnel_clients_by_session
            .get(&sid)
            .map(|e| e.value().clone());
        if let Some(queue) = queue {
            info!(%agent_id, session_id = %sid, "target agent WS dropped — terminating tunnel session");
            // The push returns at once ([`OriginQueue::send`]). A full queue
            // ends a tunnel client's socket, which dials again, and drops a
            // device origin's frame; that client still heals via the
            // session-gone reject on its next forward.
            let msg = ServerMsg::TunnelTerminate {
                session_id: sid,
                reason: CloseReason::ServerTerminated,
                close_connection: false,
            };
            let pushed = queue.send(msg);
            if pushed != Pushed::Queued {
                debug!(%agent_id, session_id = %sid, ?pushed, "terminate push not queued");
            }
        }
    }
}

/// The `/ws?role=tunnel-client` upgrade (FR-69 P7b, from the host): verify the
/// tunnel-client JWT, the affinity key and the row, say why on refusal, then
/// run the loop. The host keeps the `/ws` route and the role gate.
pub fn ws_upgrade_tunnel_client(
    state: NetworkState,
    token: String,
    tid: Option<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let claims = match state.auth.verify_tunnel_client_token(&token) {
        Ok(c) => c,
        Err(_) => {
            return Response::builder()
                .status(401)
                .body("Unauthorized (tunnel-client)".into())
                .unwrap();
        }
    };

    // S6 — a present affinity key must match the token's tenant.
    if !tid_matches_claim(&tid, &claims.tenant_id) {
        return Response::builder()
            .status(403)
            .body("tid does not match token tenant".into())
            .unwrap();
    }

    let tunnel_client_id = match ObjectId::parse_str(&claims.sub) {
        Ok(id) => id,
        Err(_) => {
            return Response::builder()
                .status(400)
                .body("Invalid tunnel-client ID".into())
                .unwrap();
        }
    };
    let tenant_id = match ObjectId::parse_str(&claims.tenant_id) {
        Ok(id) => id,
        Err(_) => {
            return Response::builder()
                .status(400)
                .body("Invalid tenant ID".into())
                .unwrap();
        }
    };
    let owner_user_id = match ObjectId::parse_str(&claims.owner_user_id) {
        Ok(id) => id,
        Err(_) => {
            return Response::builder()
                .status(400)
                .body("Invalid owner user ID".into())
                .unwrap();
        }
    };
    let token_gen = claims.generation;
    // FR-162 — counted from here to the end of the socket's task, and (P3)
    // waiting until it carries work: its session in the pod's table, or its
    // client's overlay join over it. Its number and its wait are the role's
    // settings. An upgrade that never completes drops the permit with the
    // closure below.
    let policy = state.settings.ws.tunnel_client_waiting_at_most().map_or(
        roomler_core::ws::budget::Policy::COUNTED,
        roomler_core::ws::budget::Policy::waiting_at_most,
    );
    let permit = state.core.socket_budget.admit(
        roomler_core::ws::budget::Role::TunnelClient,
        tunnel_client_id,
        policy,
    );
    let (wait, ends) = budget::wait_of(&state.settings.ws);
    let waits = crate::socket_wait::SocketWait::new(permit, wait, ends);

    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
        // Connect-time revocation check. The periodic re-check (every 60 s)
        // is `spawn_revocation_check`, which `handle_tunnel_client_socket`
        // starts, and each `rc:tunnel.open` is asked by `open_refusal`. All
        // three apply one rule, `tunnel_admission::admission`, as the client's
        // HTTP routes do (`routes::tunnel::accepted_tunnel_client`).
        //
        // ANY, deliberately (#1829): the tombstone is what this read is FOR.
        // A deleted row is refused below as every row the rule refuses is,
        // with the typed `rc:tunnel.revoked` goodbye before close 4003, and
        // the commands that hold this socket, `roomler forward` and `roomler
        // socks5` (with `--agent` or as the mesh), stop on it with exit 7. A
        // LIVE lookup would turn a removal into the `Err` arm's frameless
        // `return`, which they retry as a lost link, forever. A daemon route
        // never holds this socket: it rides its device's agent socket, its
        // open is answered from the device's own row (step 3b of
        // `handle_tunnel_open`), and a flow refused there `origin_revoked`
        // stops and starts again at the daemon's next control socket the
        // server accepts.
        //
        // FR-162 P3 — the read does not hear the budget's end (P1's rule):
        // the goodbye it decides is what stops a removed client's dialing,
        // so it is answered whatever the budget did. The budget's end is
        // asked once the read has answered, ahead of the socket's task.
        let client = match state
            .tunnel_clients
            .find_any_in_tenant(tenant_id, tunnel_client_id)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                warn!(%tunnel_client_id, %e, "tunnel-client lookup failed on WS connect");
                return;
            }
        };
        // FR-163 — a membership read that fails is answered as a row read
        // that fails: the socket is dropped with no frame, and the client
        // dials again.
        let refusal = match tunnel_admission::admission(
            &state.tenants,
            &client,
            token_gen,
            state.fleet.settings.rc.token_generation_check,
        )
        .await
        {
            Ok(refusal) => refusal,
            Err(e) => {
                warn!(%tunnel_client_id, %e, "tunnel-client owner's membership could not be read on WS connect");
                return;
            }
        };
        // Every refusal but the generation's is told its own reason, with the
        // deleted row's close, so a refusal added to the rule is never admitted.
        let generation = |r: &NotAdmitted| matches!(r, NotAdmitted::Row(Refusal::Generation(_)));
        if let Some(row_refusal) = refusal.filter(|r| !generation(r)) {
            // rc.53: mirror of the agent refusal path. Tunnel-clients
            // have their own taxonomy (`ServerMsg::TunnelRevoked`) and
            // the periodic re-check in `handle_tunnel_client_socket`
            // already emits it on mid-session revocation — extend the
            // same notification to the connect-time refusal so the CLI
            // logs "tunnel revoked" instead of opaque socket close.
            info!(%tunnel_client_id, reason = row_refusal.reason(), "tunnel-client refused by the admission rule; refusing WS with rc:tunnel.revoked");
            let revoked = roomler_ai_remote_control::signaling::ServerMsg::TunnelRevoked {
                reason: row_refusal.reason().into(),
            };
            send_goodbye_and_close(socket, &revoked, 4003, "tunnel_client_deleted").await;
            return;
        }
        // FR-103 — a token minted before this client was removed and
        // re-enrolled. To the CLI that is a revoked credential: it stops and
        // says to re-enroll, which is exactly the remedy.
        if let Some(NotAdmitted::Row(Refusal::Generation(reason))) = refusal {
            info!(%tunnel_client_id, reason, row_gen = client.token_gen, "tunnel-client token predates its removal; refusing WS with rc:tunnel.revoked");
            let revoked = roomler_ai_remote_control::signaling::ServerMsg::TunnelRevoked {
                reason: reason.into(),
            };
            send_goodbye_and_close(socket, &revoked, 4003, "tunnel_client_superseded").await;
            return;
        }
        // FR-162 P3 — a socket the budget ended while its row was read goes
        // no further: it is dropped with nothing written, and its permit
        // goes with it.
        if waits.is_ended() {
            budget::say_ended(tunnel_client_id, "connect");
            return;
        }
        handle_tunnel_client_socket(
            state,
            socket,
            tunnel_client_id,
            tenant_id,
            owner_user_id,
            tid,
            token_gen,
            waits,
        )
        .await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tunnel_core::policy::{
        Decision, DestinationRule, HostPattern, PolicyTarget, PortRange, evaluate,
    };

    // ─── #4542: which terminates ask the exit to close the connection ──

    fn originator() -> Originator {
        let (outbound_tx, _rx) = mpsc::channel(1);
        Originator {
            principal: Principal::TunnelClient(ObjectId::new()),
            tenant_id: ObjectId::new(),
            owner_user_id: ObjectId::new(),
            client_version: String::new(),
            client_os: OsKind::Linux,
            // No cell built on this puts a frame on `queue`; a device
            // origin's needs no write side.
            queue: OriginQueue::device_origin(ObjectId::new(), outbound_tx.clone()),
            outbound_tx,
            dialed_tid: None,
            conn_established_ms: 0,
            server_ended: roomler_core::ServerEnded::default(),
            reply_deadline: None,
            tunnel_window: roomler_core::TunnelWindow::default(),
            conn_id: String::new(),
            admitted_gen: 0,
        }
    }

    fn quic_session(exit: ObjectId) -> TunnelSession {
        TunnelSession {
            tunnel_session_id: ObjectId::new(),
            agent_id: exit,
            agent_tenant_id: ObjectId::new(),
            transport: TRANSPORT_QUIC_V1.into(),
        }
    }

    /// `(session_id, reason, close_connection)` of an `rc:tunnel.terminate`.
    fn terminate_fields(msg: ServerMsg) -> (ObjectId, CloseReason, bool) {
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
    fn an_exit_terminate_asks_to_close_only_once_the_server_ended_its_originator() {
        let orig = originator();
        let sid = ObjectId::new();
        for reason in [CloseReason::ClientShutdown, CloseReason::ServerTerminated] {
            assert_eq!(
                terminate_fields(orig.exit_terminate(sid, reason)),
                (sid, reason, false),
                "an originator the server has not ended relays and tears down unmarked"
            );
        }

        // A clone shares the flag, as the agent socket's clones do.
        orig.clone().server_ended.set();

        for reason in [CloseReason::ClientShutdown, CloseReason::ServerTerminated] {
            assert_eq!(
                terminate_fields(orig.exit_terminate(sid, reason)),
                (sid, reason, true),
                "once the server ended the originator, every terminate to an exit asks to close"
            );
        }
    }

    #[test]
    fn the_end_signal_tells_the_sessions_exit_to_close_and_so_does_what_follows() {
        let orig = originator();
        let exit = ObjectId::new();
        let s = quic_session(exit);
        let held = HeldSession::default();
        held.hold(Some(s.clone()));

        let (to, msg) = exit_end(&orig, &held).expect("the session's exit is told");

        assert_eq!(to, exit, "the terminate goes to the session's exit");
        assert_eq!(
            terminate_fields(msg),
            (s.tunnel_session_id, CloseReason::ServerTerminated, true),
            "the end signal's terminate asks the exit to close"
        );
        assert!(
            terminate_fields(
                orig.exit_terminate(s.tunnel_session_id, CloseReason::ServerTerminated)
            )
            .2,
            "the client's ack, relayed, asks the same"
        );
        assert!(
            terminate_fields(orig.exit_terminate(s.tunnel_session_id, CloseReason::ClientShutdown))
                .2,
            "the teardown asks the same"
        );
    }

    #[test]
    fn the_end_signal_without_a_session_tells_no_exit() {
        assert!(exit_end(&originator(), &HeldSession::default()).is_none());
    }

    // ─── #4749: a forward reads its origin as it reads its exit ──

    /// [`check_origin`] with the server's end `ended`, over a read that
    /// answers `origin` beside the exit's row (here a marker), and how many
    /// times the read ran.
    fn checked(ended: bool, origin: OriginRow) -> (Result<&'static str, &'static str>, u32) {
        let reads = Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            std::future::ready(("the exit's row", origin))
        };
        let checked = futures::executor::block_on(check_origin(ended, read));
        (checked, reads.get())
    }

    /// Once the server has ended the origin's connection, the forward is
    /// refused and no row is read, whatever the row would say.
    #[test]
    fn an_origin_the_server_ended_is_refused_and_no_row_is_read() {
        for origin in [
            OriginRow::Admitted,
            OriginRow::Refused("device is quarantined"),
            OriginRow::Unreadable,
        ] {
            assert_eq!(
                checked(true, origin),
                (Err(ORIGIN_ENDED), 0),
                "an origin the server ended, whose row would read {origin:?}"
            );
        }
    }

    /// An origin the server has not ended has its row read once: a row the
    /// rule admits lets the forward go on with the exit's row, and a row the
    /// rule refuses, or one that could not be read, refuses it.
    #[test]
    fn a_live_origins_row_is_read_once_and_refuses_what_its_rule_refuses_or_cannot_read() {
        assert_eq!(
            checked(false, OriginRow::Admitted),
            (Ok("the exit's row"), 1),
            "the rule admits the row: the forward goes on"
        );
        assert_eq!(
            checked(false, OriginRow::Refused("tunnel client has been deleted")),
            (Err("tunnel client has been deleted"), 1),
            "the rule refuses the row, with its reason"
        );
        assert_eq!(
            checked(false, OriginRow::Unreadable),
            (Err(ORIGIN_UNREADABLE), 1),
            "a row that could not be read refuses the forward"
        );
    }

    /// A device origin's row is read in the exit row's own query: both ids,
    /// or one when the device is its own exit.
    #[test]
    fn a_device_origins_row_is_read_in_the_exit_rows_query() {
        let (exit, origin) = (ObjectId::new(), ObjectId::new());
        assert_eq!(device_ids(exit, origin), vec![exit, origin]);
        assert_eq!(
            device_ids(exit, exit),
            vec![exit],
            "one id when the device is its own exit"
        );
    }

    /// A row as [`device_rows`] reads it: its id, and the reason fleet's rule
    /// gives it (`None` admits).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Row(ObjectId, Option<&'static str>);

    fn split(
        read: DaoResult<Vec<Row>>,
        exit: ObjectId,
        origin: ObjectId,
    ) -> (Option<Row>, OriginRow) {
        let (exit_row, origin_row) = device_rows(read, exit, origin, |r| Some(r.0), |r| r.1);
        let exit_row = match exit_row {
            Ok(row) => Some(row),
            Err(DaoError::NotFound) => None,
            Err(e) => panic!("the exit's row answers as find_by_id does: {e}"),
        };
        (exit_row, origin_row)
    }

    /// Out of the one read: the exit's row as `find_by_id` answers it, and the
    /// origin's judged by fleet's rule. An origin row the read did not return
    /// could not be read; a read that failed fails both; one row serves both
    /// when the device is its own exit.
    #[test]
    fn a_device_origins_row_comes_from_the_exits_read_and_is_judged_by_fleets_rule() {
        let (exit, origin) = (ObjectId::new(), ObjectId::new());
        let live_exit = Row(exit, None);
        assert_eq!(
            split(Ok(vec![live_exit, Row(origin, None)]), exit, origin),
            (Some(live_exit), OriginRow::Admitted),
            "both live"
        );
        assert_eq!(
            split(
                Ok(vec![Row(origin, Some("device is quarantined")), live_exit]),
                exit,
                origin
            ),
            (Some(live_exit), OriginRow::Refused("device is quarantined")),
            "the rule refuses the origin's row, in either order"
        );
        assert_eq!(
            split(Ok(vec![live_exit]), exit, origin),
            (Some(live_exit), OriginRow::Unreadable),
            "the origin's row is gone"
        );
        assert_eq!(
            split(Ok(vec![Row(origin, None)]), exit, origin),
            (None, OriginRow::Admitted),
            "the exit's row is gone: NotFound, as find_by_id answers"
        );
        let (exit_row, origin_row) = device_rows(
            Err(DaoError::Forbidden("a read that failed".into())),
            exit,
            origin,
            |r: &Row| Some(r.0),
            |r: &Row| r.1,
        );
        assert!(exit_row.is_err(), "a read that failed fails the exit's row");
        assert_eq!(origin_row, OriginRow::Unreadable, "and the origin's");
        let deleted = Row(exit, Some("device has been deleted"));
        assert_eq!(
            split(Ok(vec![deleted]), exit, exit),
            (Some(deleted), OriginRow::Refused("device has been deleted")),
            "one row serves both when the device is its own exit"
        );
    }

    /// A forward refused for its origin is `acl_denied`, which no client
    /// reads as a lost session (`tunnel_core`'s driver reads only an
    /// `agent_error` with a session-death reason as one), with the reason
    /// `origin refused: <why>`, which holds no session-death text.
    #[test]
    fn a_forward_refused_for_its_origin_is_acl_denied_and_never_reads_as_a_lost_session() {
        use roomler_ai_remote_control::signaling::REJECT_REASON_SESSION_GONE;

        for why in [
            ORIGIN_ENDED,
            ORIGIN_UNREADABLE,
            "device is quarantined",
            "tunnel client has been deleted",
        ] {
            let (kind, reason) = origin_reject(why);
            assert_eq!(kind, RejectKind::AclDenied, "{why}");
            assert_eq!(reason, format!("{REJECT_REASON_ORIGIN_REFUSED}: {why}"));
            for lost in [
                REJECT_REASON_SESSION_GONE,
                REJECT_REASON_NO_SESSION,
                REJECT_REASON_SESSION_MISMATCH,
            ] {
                assert!(!reason.contains(lost), "{reason:?} holds {lost:?}");
            }
        }
    }

    /// The three frames the server relays from a session's client to its exit
    /// (an SDP offer, an ICE and a QUIC candidate) go to the exit of the
    /// session the originator holds, and nowhere once the server has ended
    /// the originator's connection.
    #[test]
    fn the_relays_relay_nothing_for_an_origin_the_server_ended() {
        let orig = originator();
        let exit = ObjectId::new();
        let s = quic_session(exit);
        let sid = s.tunnel_session_id;
        assert_eq!(
            relay_exit(&orig, Some(&s), sid),
            Some(exit),
            "a live origin's frame on its session goes to the session's exit"
        );
        assert_eq!(relay_exit(&orig, None, sid), None, "no session");
        assert_eq!(
            relay_exit(&orig, Some(&s), ObjectId::new()),
            None,
            "a frame that names another session"
        );
        // A clone shares the flag, as the agent socket's clones do.
        orig.clone().server_ended.set();
        assert_eq!(
            relay_exit(&orig, Some(&s), sid),
            None,
            "once the server ended the origin's connection"
        );
    }

    #[tokio::test]
    async fn the_end_signal_returns_once_the_loop_told_the_exit() {
        let ended = roomler_core::ServerEnded::default();
        let (end_tx, mut end_rx) = mpsc::channel::<oneshot::Sender<()>>(1);
        let connection_loop = tokio::spawn(async move {
            let told = end_rx.recv().await.expect("the loop gets the signal");
            told.send(()).expect("the check waits for the loop");
        });

        assert!(
            signal_end(&ended, &end_tx, Duration::from_secs(5)).await,
            "the check hears that the loop told the exit"
        );
        assert!(ended.get(), "the connection reads as ended by the server");
        connection_loop.await.unwrap();
    }

    #[tokio::test]
    async fn a_loop_that_does_not_answer_holds_the_end_no_longer_than_its_bound() {
        let ended = roomler_core::ServerEnded::default();
        let (end_tx, _end_rx) = mpsc::channel::<oneshot::Sender<()>>(1);
        let started = std::time::Instant::now();

        let told = tokio::time::timeout(
            Duration::from_secs(5),
            signal_end(&ended, &end_tx, Duration::from_millis(200)),
        )
        .await
        .expect("the end goes on once the bound passes");

        assert!(!told, "the loop did not tell the exit");
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(
            ended.get(),
            "the client's ack and the teardown still ask the exit to close"
        );
    }

    #[tokio::test]
    async fn a_loop_that_ended_does_not_hold_the_end() {
        let ended = roomler_core::ServerEnded::default();
        let (end_tx, end_rx) = mpsc::channel::<oneshot::Sender<()>>(1);
        drop(end_rx);

        let told = tokio::time::timeout(
            Duration::from_secs(5),
            signal_end(&ended, &end_tx, Duration::from_secs(60)),
        )
        .await
        .expect("the end goes on at once");

        assert!(!told);
        assert!(ended.get());
    }

    #[test]
    fn no_terminate_this_module_sends_an_exit_is_built_by_hand() {
        fn code(src: &str) -> &str {
            &src[..src.find("#[cfg(test)]").unwrap_or(src.len())]
        }
        for (file, src) in [
            ("tunnel.rs", code(include_str!("tunnel.rs"))),
            ("agent_arms.rs", code(include_str!("agent_arms.rs"))),
            ("tunnel_resume.rs", code(include_str!("tunnel_resume.rs"))),
        ] {
            for (at, _) in src.match_indices("send_to_agent(") {
                let call = &src[at..];
                let call = &call[..call.find(";").unwrap_or(call.len())];
                assert!(
                    !call.contains("TunnelTerminate"),
                    "{file}: a terminate an exit gets is built by Originator::exit_terminate: {call}"
                );
            }
        }
    }

    // ─── #4571: the keepalive and the receive deadline ──

    /// A deployment pings every 30 s and ends a socket silent for 90 s, the
    /// client's own keepalive and deadline. Only a test's period replaces
    /// them, and the deadline stays three of its periods.
    #[test]
    fn a_deployment_pings_every_30_s_and_ends_a_socket_silent_for_90_s() {
        let mut rc = roomler_ai_config::RcSettings::default();
        assert_eq!(
            keepalive(&rc),
            (Duration::from_secs(30), Duration::from_secs(90))
        );
        rc.tunnel_ping_every = Some(Duration::from_millis(400));
        assert_eq!(
            keepalive(&rc),
            (Duration::from_millis(400), Duration::from_millis(1200))
        );
    }

    // ─── #4649: the send deadline, the bounded end, the session a socket holds ──

    /// The send deadline and the end's bounds the cells below run.
    const BOUND: Duration = Duration::from_millis(200);
    /// What a cell allows the runtime on top of a bound.
    const SLACK: Duration = Duration::from_secs(1);
    /// Longer than any cell waits.
    const WAIT: Duration = Duration::from_secs(5);
    /// A keepalive period no cell reaches.
    const HOUR: Duration = Duration::from_secs(3600);

    /// A sink whose writes never complete.
    struct NeverWrites;

    impl Sink<Message> for NeverWrites {
        type Error = std::convert::Infallible;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn start_send(self: std::pin::Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }
    }

    /// A reply the loop sends, numbered.
    fn reply_n(n: usize) -> ServerMsg {
        ServerMsg::Error {
            session_id: None,
            code: "bad_request".into(),
            message: format!("reply {n}"),
            open_nonce: None,
        }
    }

    fn revoked() -> ServerMsg {
        ServerMsg::TunnelRevoked {
            reason: "revoked".into(),
        }
    }

    /// A queue's byte count that no cell of the send deadline reaches.
    fn any_bytes() -> QueuedBytes {
        QueuedBytes::new(usize::MAX)
    }

    /// The same deadline for every write, whatever its size: the cells of
    /// the write side's ends, which #4680 does not change.
    fn fixed(deadline: Duration) -> SendDeadline {
        SendDeadline::fixed(deadline)
    }

    /// #4680 — a deployment gives each write 30 s plus its bytes at 32 KiB/s:
    /// a Ping or the close 30 s, a frame of a few hundred bytes milliseconds
    /// more, and the netmap of an organisation of 10,000 peers about 30 s +
    /// 229 s. Only a test's deadline replaces the 30 s, and the bytes' time
    /// stays.
    #[test]
    fn a_deployments_send_deadline_grows_with_the_size_of_the_write() {
        let (secs, ms) = (Duration::from_secs, Duration::from_millis);
        let mut rc = roomler_ai_config::RcSettings::default();
        let deadline = send_deadline(&rc);
        assert_eq!(deadline.for_len(0), secs(30), "a Ping, the close");
        assert_eq!(deadline.for_len(670), secs(30) + ms(20), "an overlay delta");
        assert_eq!(deadline.for_len(32 * 1024), secs(31));
        assert_eq!(
            deadline.for_len(7_500_000),
            secs(30) + ms(228_881),
            "the netmap of 10,000 peers"
        );

        rc.tunnel_send_deadline = Some(ms(250));
        let deadline = send_deadline(&rc);
        assert_eq!(deadline.for_len(0), ms(250));
        assert_eq!(deadline.for_len(32 * 1024), ms(1250));
        assert_eq!(deadline.for_len(7_500_000), ms(250 + 228_881));
    }

    /// A sink whose every write completes `after` it starts, as a link that
    /// takes that long to carry each frame. Each frame it takes goes to
    /// `written`; its close completes once its last write has.
    struct WritesAfter {
        after: Duration,
        writing: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
        written: futures::channel::mpsc::UnboundedSender<Message>,
    }

    impl Sink<Message> for WritesAfter {
        type Error = std::convert::Infallible;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            self.poll_flush(cx)
        }

        fn start_send(self: std::pin::Pin<&mut Self>, frame: Message) -> Result<(), Self::Error> {
            let this = self.get_mut();
            this.writing = Some(Box::pin(tokio::time::sleep(this.after)));
            let _ = this.written.unbounded_send(frame);
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            let this = self.get_mut();
            if let Some(writing) = this.writing.as_mut() {
                std::task::ready!(std::future::Future::poll(writing.as_mut(), cx));
                this.writing = None;
            }
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            self.poll_flush(cx)
        }
    }

    /// A sink that takes every text frame at once and never completes the
    /// write of a Ping, or its close.
    #[derive(Default)]
    struct TakesTextOnly {
        stalled: bool,
    }

    impl Sink<Message> for TakesTextOnly {
        type Error = std::convert::Infallible;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            self.poll_flush(cx)
        }

        fn start_send(self: std::pin::Pin<&mut Self>, frame: Message) -> Result<(), Self::Error> {
            self.get_mut().stalled = matches!(frame, Message::Ping(_));
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            if self.stalled {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(Ok(()))
            }
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }
    }

    /// A deployment's settings with a test's base, [`BOUND`]: each write gets
    /// the base plus its bytes at the deployment's floor.
    fn test_base() -> roomler_ai_config::RcSettings {
        roomler_ai_config::RcSettings {
            tunnel_send_deadline: Some(BOUND),
            ..Default::default()
        }
    }

    /// A frame of 32 KiB and a few bytes more: at the deployment's floor, the
    /// base plus a second and a few milliseconds.
    fn frame_of_32_kib() -> ServerMsg {
        sized(32 * 1024)
    }

    /// A frame of 64 KiB and a few bytes more: the base plus two seconds.
    fn frame_of_64_kib() -> ServerMsg {
        sized(64 * 1024)
    }

    /// #4680 — a write that takes longer than the base but completes within
    /// its frame's deadline does not end the socket: the frame is written, and
    /// the write side ends only with its queue. On the real clock, with the
    /// test's base and the deployment's floor: the link carries the frame in
    /// the base plus a second, a second after the base alone would end the
    /// write and a second before the frame's deadline (the base plus two), as
    /// [`SLACK`] allows the runtime.
    #[tokio::test]
    async fn a_write_that_completes_after_the_base_within_its_deadline_keeps_the_socket() {
        let rc = test_base();
        let after = BOUND + Duration::from_secs(1);
        let (written, read) = futures::channel::mpsc::unbounded();
        let sink = WritesAfter {
            after,
            writing: None,
            written,
        };
        let (queue_tx, queue) = mpsc::channel(4);
        let (_end_tx, end) = mpsc::channel(1);
        let started = tokio::time::Instant::now();
        let writer = tokio::spawn(write_side(
            sink,
            queue,
            any_bytes(),
            end,
            HOUR,
            send_deadline(&rc),
        ));
        let frame = frame_of_64_kib();
        let text = serde_json::to_string(&frame).unwrap();
        queue_tx.try_send(frame).unwrap();
        drop(queue_tx);

        let ended = tokio::time::timeout(BOUND + Duration::from_secs(2) + SLACK, writer)
            .await
            .expect("the write side ends with its queue")
            .unwrap();

        assert_eq!(
            ended,
            WriteEnd::QueueClosed,
            "the write had its frame's deadline, not the base"
        );
        assert!(
            started.elapsed() >= after,
            "the write took longer than the base: {:?}",
            started.elapsed()
        );
        let written: Vec<Message> = read.collect().await;
        assert_eq!(written, vec![Message::text(text)], "the frame is written");
    }

    /// #4680 — a write that does not complete within its frame's deadline
    /// still ends the socket as a lost link: at the base plus its bytes at the
    /// floor, no earlier.
    #[tokio::test]
    async fn a_write_that_misses_its_deadline_ends_the_socket_at_that_deadline() {
        let rc = test_base();
        let within = BOUND + Duration::from_secs(1);
        let (queue_tx, queue) = mpsc::channel(4);
        let (_end_tx, end) = mpsc::channel(1);
        let started = tokio::time::Instant::now();
        let writer = tokio::spawn(write_side(
            NeverWrites,
            queue,
            any_bytes(),
            end,
            HOUR,
            send_deadline(&rc),
        ));
        queue_tx.try_send(frame_of_32_kib()).unwrap();

        let ended = tokio::time::timeout(within + SLACK, writer)
            .await
            .expect("the write side ends at the frame's deadline")
            .unwrap();

        assert_eq!(ended, WriteEnd::Lost { timed_out: true });
        assert!(
            started.elapsed() >= within,
            "the write had the base and its bytes' time: {:?}",
            started.elapsed()
        );
    }

    /// #4680 — a Ping's write gets the base, whatever frame went before it:
    /// after a frame of 64 KiB is written, the next period's Ping, which never
    /// completes, ends the socket one base after it went, not two seconds.
    #[tokio::test]
    async fn a_ping_gets_the_base_whatever_frame_went_before_it() {
        let rc = test_base();
        let (queue_tx, queue) = mpsc::channel(4);
        let (_end_tx, end) = mpsc::channel(1);
        queue_tx.try_send(frame_of_64_kib()).unwrap();
        let started = tokio::time::Instant::now();

        let ended = tokio::time::timeout(
            2 * BOUND + SLACK,
            write_side(
                TakesTextOnly::default(),
                queue,
                any_bytes(),
                end,
                BOUND,
                send_deadline(&rc),
            ),
        )
        .await
        .expect("the Ping's write ends one base after it went");

        assert_eq!(ended, WriteEnd::Lost { timed_out: true });
        assert!(
            started.elapsed() >= 2 * BOUND,
            "the Ping goes one period in and has the base"
        );
    }

    /// #4680 — the server's end closes within the base, whatever frame went
    /// before the close: the queue's frame of 64 KiB is written, and a close
    /// that never completes ends the write side one base later, not two
    /// seconds.
    #[tokio::test]
    async fn the_close_gets_the_base_whatever_frame_went_before_it() {
        let rc = test_base();
        let (queue_tx, queue) = mpsc::channel(4);
        let (end_tx, end) = mpsc::channel(1);
        let (done, closed) = oneshot::channel();
        queue_tx.try_send(frame_of_64_kib()).unwrap();
        end_tx.try_send(done).unwrap();
        let started = tokio::time::Instant::now();

        let ended = tokio::time::timeout(
            BOUND + SLACK,
            write_side(
                TakesTextOnly::default(),
                queue,
                any_bytes(),
                end,
                HOUR,
                send_deadline(&rc),
            ),
        )
        .await
        .expect("the close ends one base after the frame");

        assert_eq!(ended, WriteEnd::Closed);
        assert!(started.elapsed() >= BOUND, "the close had the base");
        assert!(closed.await.is_ok(), "the end is answered");
    }

    #[tokio::test]
    async fn a_write_that_does_not_complete_within_the_deadline_ends_the_socket() {
        let (queue_tx, queue) = mpsc::channel(4);
        let (_end_tx, end) = mpsc::channel(1);
        let started = tokio::time::Instant::now();
        let writer = tokio::spawn(write_side(
            NeverWrites,
            queue,
            any_bytes(),
            end,
            HOUR,
            fixed(BOUND),
        ));
        queue_tx.try_send(reply_n(0)).unwrap();

        let ended = tokio::time::timeout(BOUND + SLACK, writer)
            .await
            .expect("the write side ends within the deadline")
            .unwrap();

        assert_eq!(ended, WriteEnd::Lost { timed_out: true });
        assert!(started.elapsed() >= BOUND, "the write had its deadline");
    }

    #[tokio::test]
    async fn a_ping_that_does_not_complete_within_the_deadline_ends_the_socket() {
        let (_queue_tx, queue) = mpsc::channel::<ServerMsg>(4);
        let (_end_tx, end) = mpsc::channel(1);
        let started = tokio::time::Instant::now();

        let ended = tokio::time::timeout(
            2 * BOUND + SLACK,
            write_side(NeverWrites, queue, any_bytes(), end, BOUND, fixed(BOUND)),
        )
        .await
        .expect("the write side ends within the period and the deadline");

        assert_eq!(ended, WriteEnd::Lost { timed_out: true });
        assert!(
            started.elapsed() >= 2 * BOUND,
            "the Ping goes one period in and has its deadline"
        );
    }

    #[tokio::test]
    async fn a_reply_that_cannot_be_queued_within_the_deadline_ends_the_socket() {
        // A queue of one, and a write side whose write never completes: it
        // takes the first frame and holds it, and the second fills the queue.
        let (queue_tx, queue) = mpsc::channel(1);
        let (_end_tx, end) = mpsc::channel(1);
        let writer = tokio::spawn(write_side(
            NeverWrites,
            queue,
            any_bytes(),
            end,
            HOUR,
            fixed(4 * WAIT),
        ));
        queue_tx.try_send(reply_n(0)).unwrap();
        tokio::time::timeout(WAIT, async {
            while queue_tx.capacity() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the write side takes the first frame");
        queue_tx.try_send(reply_n(1)).unwrap();
        let orig = Originator {
            outbound_tx: queue_tx.clone(),
            reply_deadline: Some(ReplyDeadline {
                within: BOUND,
                write_side: writer.abort_handle(),
            }),
            ..originator()
        };

        let started = tokio::time::Instant::now();
        tokio::time::timeout(BOUND + SLACK, orig.reply(reply_n(2)))
            .await
            .expect("the reply returns to the loop within the deadline");
        assert!(started.elapsed() >= BOUND, "the reply waited for room");

        let ended = tokio::time::timeout(WAIT, writer)
            .await
            .expect("the reply ends the write side");
        assert!(
            ended.as_ref().is_err_and(|e| e.is_cancelled()),
            "the socket ends as a lost link: {ended:?}"
        );
        // The loop runs on: its next reply returns at once.
        tokio::time::timeout(BOUND, orig.reply(reply_n(3)))
            .await
            .expect("a reply on an ended socket returns at once");
    }

    /// A healthy client: it reads, so every write completes. The write side
    /// runs past six deadlines, writes every frame in order and a Ping each
    /// period, and ends only when the queue does.
    #[tokio::test]
    async fn a_write_side_whose_client_reads_is_never_ended_early() {
        let (sink, read) = futures::channel::mpsc::unbounded::<Message>();
        let (queue_tx, queue) = mpsc::channel(8);
        let (_end_tx, end) = mpsc::channel(1);
        let writer = tokio::spawn(write_side(
            sink,
            queue,
            any_bytes(),
            end,
            BOUND / 2,
            fixed(BOUND),
        ));
        let mut sent = Vec::new();
        let started = tokio::time::Instant::now();
        while started.elapsed() < 6 * BOUND {
            let msg = reply_n(sent.len());
            sent.push(serde_json::to_string(&msg).unwrap());
            queue_tx
                .send(msg)
                .await
                .expect("the write side takes every frame");
            tokio::time::sleep(BOUND / 10).await;
        }
        assert!(
            !writer.is_finished(),
            "a write side whose client reads ran past six deadlines"
        );
        drop(queue_tx);

        let ended = tokio::time::timeout(WAIT, writer)
            .await
            .expect("the write side ends with its queue")
            .unwrap();
        assert_eq!(ended, WriteEnd::QueueClosed);
        let written: Vec<Message> = read.collect().await;
        let texts: Vec<String> = written
            .iter()
            .filter_map(|m| match m {
                Message::Text(t) => Some(t.as_str().to_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, sent, "every frame is written, in order");
        let pings = written
            .iter()
            .filter(|m| matches!(m, Message::Ping(_)))
            .count();
        assert!(pings >= 6, "a Ping each period: {pings}");
    }

    /// The server's end, with a write side whose writes never complete and a
    /// connection loop that never answers: the end completes within its two
    /// bounds, tells the session's exit itself, once, and ends the write side.
    #[tokio::test]
    async fn the_servers_end_completes_within_its_bound_and_tells_the_exit_once() {
        let (queue_tx, queue) = mpsc::channel(4);
        let (end_write_tx, end_write) = mpsc::channel(1);
        let writer = tokio::spawn(write_side(
            NeverWrites,
            queue,
            any_bytes(),
            end_write,
            HOUR,
            fixed(4 * WAIT),
        ));
        let write = WriteSide {
            end: end_write_tx,
            abort: writer.abort_handle(),
        };
        let orig = Originator {
            outbound_tx: queue_tx,
            ..originator()
        };
        let exit = ObjectId::new();
        let s = quic_session(exit);
        let held = HeldSession::default();
        held.hold(Some(s.clone()));
        let (end_tx, _loop_never_answers) = mpsc::channel(1);
        let told = std::sync::Mutex::new(Vec::new());

        tokio::time::timeout(
            2 * BOUND + SLACK,
            end_socket(
                &orig,
                &held,
                &end_tx,
                &write,
                revoked(),
                |to, msg| told.lock().unwrap().push((to, msg)),
                BOUND,
                BOUND,
            ),
        )
        .await
        .expect("the end completes within its bounds");

        let told = told.into_inner().unwrap();
        assert_eq!(told.len(), 1, "the exit is told once: {told:?}");
        let (to, msg) = told.into_iter().next().unwrap();
        assert_eq!(to, exit, "the terminate goes to the session's exit");
        assert_eq!(
            terminate_fields(msg),
            (s.tunnel_session_id, CloseReason::ServerTerminated, true),
            "the end's terminate asks the exit to close"
        );
        let ended = tokio::time::timeout(WAIT, writer)
            .await
            .expect("the end ends the write side");
        assert!(ended.is_err_and(|e| e.is_cancelled()));
        assert!(
            exit_end(&orig, &held).is_none(),
            "the loop's arm, after the end, tells the exit nothing more"
        );
    }

    /// The server's end, with a loop that answers: the loop's arm tells the
    /// exit, the end tells it nothing more, and a client that reads is sent
    /// `rc:tunnel.revoked`, then the close.
    #[tokio::test]
    async fn the_servers_end_tells_the_exit_once_when_the_loop_has_told_it() {
        let (sink, read) = futures::channel::mpsc::unbounded::<Message>();
        let (queue_tx, queue) = mpsc::channel(4);
        let (end_write_tx, end_write) = mpsc::channel(1);
        let writer = tokio::spawn(write_side(
            sink,
            queue,
            any_bytes(),
            end_write,
            HOUR,
            fixed(BOUND),
        ));
        let write = WriteSide {
            end: end_write_tx,
            abort: writer.abort_handle(),
        };
        let orig = Originator {
            outbound_tx: queue_tx,
            ..originator()
        };
        let held = HeldSession::default();
        held.hold(Some(quic_session(ObjectId::new())));
        let (end_tx, mut end_rx) = mpsc::channel::<oneshot::Sender<()>>(1);
        let connection_loop = {
            let (orig, held) = (orig.clone(), held.clone());
            tokio::spawn(async move {
                let told = end_rx.recv().await.expect("the loop gets the signal");
                let terminate = exit_end(&orig, &held);
                let _ = told.send(());
                terminate
            })
        };
        let told = std::sync::Mutex::new(Vec::new());

        tokio::time::timeout(
            2 * BOUND + SLACK,
            end_socket(
                &orig,
                &held,
                &end_tx,
                &write,
                revoked(),
                |to, msg| told.lock().unwrap().push((to, msg)),
                BOUND,
                BOUND,
            ),
        )
        .await
        .expect("the end completes within its bounds");

        assert!(
            connection_loop.await.unwrap().is_some(),
            "the loop's arm tells the exit"
        );
        assert!(
            told.lock().unwrap().is_empty(),
            "the end tells it nothing more"
        );
        let ended = tokio::time::timeout(WAIT, writer).await.unwrap().unwrap();
        assert_eq!(ended, WriteEnd::Closed);
        let written: Vec<Message> = read.collect().await;
        assert_eq!(
            written,
            vec![Message::text(serde_json::to_string(&revoked()).unwrap())],
            "the client is sent rc:tunnel.revoked, and the close ends what it reads"
        );
    }

    /// Whoever ends the held session, its exit is told once: the socket's own
    /// close or teardown tells it, unmarked; after the server's end, which
    /// tells it, nothing tells it again.
    #[test]
    fn the_exit_of_a_held_session_is_told_once() {
        let orig = originator();
        let s = quic_session(ObjectId::new());
        let held = HeldSession::default();

        held.hold(Some(s.clone()));
        let ended = held.take().expect("the socket holds the session");
        assert!(held.current().is_none(), "an ended session is not held");
        let (to, msg) = ended
            .terminate(&orig, Some(CloseReason::ClientShutdown))
            .expect("the exit is told the session ended");
        assert_eq!(to, s.agent_id);
        assert_eq!(
            terminate_fields(msg),
            (s.tunnel_session_id, CloseReason::ClientShutdown, false)
        );
        assert!(
            ended.terminate(&orig, None).is_none(),
            "a close that names another session tells no exit"
        );

        held.hold(Some(s.clone()));
        assert!(
            exit_end(&orig, &held).is_some(),
            "the server's end tells it"
        );
        assert!(
            exit_end(&orig, &held).is_none(),
            "a second end tells it nothing more"
        );
        let ended = held.take().expect("the end leaves the session held");
        assert!(
            ended
                .terminate(&orig, Some(CloseReason::ClientShutdown))
                .is_none(),
            "the teardown after the end tells it nothing more"
        );
    }

    // ─── #4662: a connection's queue, as the server's other parts reach it ──

    use queue::{DROP_LINE_EVERY, OUTBOUND_BYTES, OUTBOUND_CAP, frame_len};

    /// What a tunnel client's full queue writes, once.
    const END_LINE: &str = "found its queue full; ending it as a lost link";
    /// What a device origin's full queue writes, at most once a second.
    const DROP_LINE: &str = "found its socket's queue full; dropped";

    /// Tunnel client `id`'s queue of `frames` frames and `bytes` bytes, which
    /// the cell fills itself, and a stand-in for its write side that runs
    /// until the queue ends it.
    fn client_queue(
        id: ObjectId,
        frames: usize,
        bytes: usize,
    ) -> (
        OriginQueue,
        mpsc::Receiver<ServerMsg>,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, rx) = mpsc::channel(frames);
        let write_side = tokio::spawn(std::future::pending::<()>());
        let queue =
            OriginQueue::tunnel_client(id, tx, QueuedBytes::new(bytes), write_side.abort_handle());
        (queue, rx, write_side)
    }

    /// The accept a session's exit relays for flow `n`.
    fn accept(session_id: ObjectId, n: u32) -> ServerMsg {
        ServerMsg::TcpForwardAccept {
            session_id,
            flow_id: n,
            dc_index: 0,
        }
    }

    /// A frame of about `len` bytes.
    fn sized(len: usize) -> ServerMsg {
        ServerMsg::Error {
            session_id: None,
            code: "bad_request".into(),
            message: "x".repeat(len),
            open_nonce: None,
        }
    }

    /// The flow ids of the accepts `rx` holds, in order.
    fn queued_flows(rx: &mut mpsc::Receiver<ServerMsg>) -> Vec<u32> {
        let mut flows = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ServerMsg::TcpForwardAccept { flow_id, .. } => flows.push(flow_id),
                other => panic!("expected rc:tunnel.tcp.accept, got {other:?}"),
            }
        }
        flows
    }

    /// The lines of `text` that carry `words`.
    fn lines_with(text: &str, words: &str) -> usize {
        text.lines().filter(|l| l.contains(words)).count()
    }

    /// The stand-in write side has ended, as a full queue ends it.
    async fn assert_ended(write_side: tokio::task::JoinHandle<()>) {
        let ended = tokio::time::timeout(WAIT, write_side)
            .await
            .expect("the write side ends");
        assert!(
            ended.is_err_and(|e| e.is_cancelled()),
            "only the queue ends the stand-in"
        );
    }

    /// The stand-in write side still runs.
    async fn assert_runs(write_side: &mut tokio::task::JoinHandle<()>) {
        assert!(
            tokio::time::timeout(BOUND, write_side).await.is_err(),
            "nothing ends the write side"
        );
    }

    /// A deployment's tunnel client queues 4,096 frames and 16 MiB, never
    /// fewer frames than `roomler` queues for the server.
    #[test]
    fn a_deployment_queues_4096_frames_and_16_mib_for_a_tunnel_client() {
        assert_eq!((OUTBOUND_CAP, OUTBOUND_BYTES), (4096, 16 << 20));
        const { assert!(OUTBOUND_CAP >= 256) };
    }

    /// A full queue ends a tunnel client's socket, once: one line, naming the
    /// client and the session, and the write side ends. Every handle of the
    /// connection then finds the socket ended, and nothing more is queued.
    #[tokio::test]
    async fn a_full_tunnel_client_queue_ends_that_socket_once() {
        let (id, session_id) = (ObjectId::new(), ObjectId::new());
        let (queue, mut rx, write_side) = client_queue(id, 2, OUTBOUND_BYTES);
        let session = queue.for_session(session_id);
        assert_eq!(session.send(accept(session_id, 0)), Pushed::Queued);
        assert_eq!(session.send(accept(session_id, 1)), Pushed::Queued);

        let (pushed, lines) = capture(tracing::Level::INFO, || session.send(accept(session_id, 2)));

        assert_eq!(pushed, Pushed::Full);
        assert_eq!(lines_with(&lines, END_LINE), 1, "one line: {lines}");
        assert!(
            lines.contains(&id.to_hex()) && lines.contains(&session_id.to_hex()),
            "the line names the client and the session: {lines}"
        );
        assert_ended(write_side).await;
        let (later, lines) = capture(tracing::Level::INFO, || {
            [session.send(accept(session_id, 3)), queue.send(reply_n(4))]
        });
        assert_eq!(
            later,
            [Pushed::Closed, Pushed::Closed],
            "every handle finds the socket ended"
        );
        assert!(lines.is_empty(), "the end writes its line once: {lines}");
        assert_eq!(queued_flows(&mut rx), [0, 1], "nothing more is queued");
    }

    /// The byte bound: a frame that would take a queue holding anything past
    /// `bytes` ends the socket, once, as a full queue does.
    #[tokio::test]
    async fn a_frame_past_the_queues_byte_bound_ends_that_socket_once() {
        let (id, session_id) = (ObjectId::new(), ObjectId::new());
        let len = frame_len(&accept(session_id, 7));
        let (queue, mut rx, write_side) = client_queue(id, 16, 3 * len);
        let session = queue.for_session(session_id);
        for _ in 0..3 {
            assert_eq!(session.send(accept(session_id, 7)), Pushed::Queued);
        }

        let (pushed, lines) = capture(tracing::Level::INFO, || session.send(accept(session_id, 7)));

        assert_eq!(pushed, Pushed::Full);
        assert_eq!(lines_with(&lines, END_LINE), 1, "one line: {lines}");
        assert!(lines.contains("bytes"), "the line names the bound: {lines}");
        assert_ended(write_side).await;
        assert_eq!(session.send(accept(session_id, 7)), Pushed::Closed);
        assert_eq!(queued_flows(&mut rx), [7, 7, 7], "nothing more is queued");
    }

    /// An empty queue takes one frame of any size, as the user socket's does.
    #[tokio::test]
    async fn an_empty_queue_takes_one_frame_of_any_size() {
        let (queue, mut rx, mut write_side) = client_queue(ObjectId::new(), 4, 1024);
        assert_eq!(queue.send(sized(64 * 1024)), Pushed::Queued);
        assert_runs(&mut write_side).await;
        assert!(rx.try_recv().is_ok(), "the frame is queued");
    }

    /// The count of a queue's bytes is the text frames' lengths: the handles
    /// add each frame's as they queue it, and the write side takes it off as
    /// it takes the frame, so a client that reads never meets the bound.
    #[tokio::test]
    async fn the_write_side_takes_each_frames_bytes_off_the_queue() {
        for msg in [accept(ObjectId::new(), 7), sized(100), reply_n(3)] {
            assert_eq!(frame_len(&msg), serde_json::to_string(&msg).unwrap().len());
        }
        let session_id = ObjectId::new();
        let len = frame_len(&accept(session_id, 7));
        let (sink, read) = futures::channel::mpsc::unbounded::<Message>();
        let (queue_tx, queue_rx) = mpsc::channel(4);
        let (_end_tx, end) = mpsc::channel(1);
        let bytes = QueuedBytes::new(2 * len);
        let writer = tokio::spawn(write_side(
            sink,
            queue_rx,
            bytes.clone(),
            end,
            HOUR,
            fixed(WAIT),
        ));
        let queue = OriginQueue::tunnel_client(
            ObjectId::new(),
            queue_tx,
            bytes.clone(),
            writer.abort_handle(),
        )
        .for_session(session_id);

        for n in 0..20 {
            assert_eq!(queue.send(accept(session_id, n)), Pushed::Queued);
            assert!(bytes.held() > 0, "the queue's count holds the frame");
            tokio::time::timeout(WAIT, async {
                while bytes.held() > 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the write side takes the frame's bytes off");
        }
        drop(queue);
        let ended = tokio::time::timeout(WAIT, writer)
            .await
            .expect("the write side ends with its queue")
            .unwrap();
        assert_eq!(
            ended,
            WriteEnd::QueueClosed,
            "a client that reads is never ended"
        );
        let written: Vec<Message> = read.collect().await;
        assert_eq!(written.len(), 20, "every frame is written");
    }

    /// A full queue for a session a device originates drops the frame and
    /// writes one line a second at most, with the count since the last; the
    /// device's socket stays, and takes frames once it has room.
    #[tokio::test]
    async fn a_full_device_origin_queue_drops_the_frame_with_one_line_a_second() {
        let (agent_id, session_id) = (ObjectId::new(), ObjectId::new());
        let (tx, mut rx) = mpsc::channel(1);
        let queue = OriginQueue::device_origin(agent_id, tx).for_session(session_id);
        assert_eq!(queue.send(accept(session_id, 0)), Pushed::Queued);

        let (pushed, lines) = capture_warns(|| {
            (1..=5)
                .map(|n| queue.send(accept(session_id, n)))
                .collect::<Vec<_>>()
        });

        assert_eq!(pushed, [Pushed::Full; 5], "each frame is dropped");
        assert_eq!(lines_with(&lines, DROP_LINE), 1, "one line: {lines}");
        assert!(
            lines.contains(&agent_id.to_hex()) && lines.contains(&session_id.to_hex()),
            "the line names the device and the session: {lines}"
        );
        assert!(lines.contains("dropped=1"), "{lines}");
        tokio::time::sleep(DROP_LINE_EVERY + Duration::from_millis(50)).await;
        let (pushed, lines) = capture_warns(|| queue.send(accept(session_id, 6)));
        assert_eq!(pushed, Pushed::Full);
        assert_eq!(lines_with(&lines, DROP_LINE), 1, "{lines}");
        assert!(
            lines.contains("dropped=5"),
            "the count since the last line: {lines}"
        );

        assert_eq!(queued_flows(&mut rx), [0], "a dropped frame is not queued");
        assert_eq!(
            queue.send(accept(session_id, 7)),
            Pushed::Queued,
            "the device's socket takes frames once it has room"
        );
        assert_eq!(queued_flows(&mut rx), [7]);
    }

    /// A queue with room takes every frame in order, from every handle of the
    /// connection, and ends nothing.
    #[tokio::test]
    async fn a_queue_with_room_takes_every_frame_in_order_and_ends_nothing() {
        let session_id = ObjectId::new();
        let (queue, mut rx, mut write_side) = client_queue(ObjectId::new(), 8, OUTBOUND_BYTES);
        let session = queue.for_session(session_id);
        let (tx, mut device_rx) = mpsc::channel(8);
        let device = OriginQueue::device_origin(ObjectId::new(), tx).for_session(session_id);

        let (pushed, lines) = capture(tracing::Level::INFO, || {
            (0..8)
                .flat_map(|n| {
                    [
                        session.send(accept(session_id, n)),
                        device.send(accept(session_id, n)),
                    ]
                })
                .collect::<Vec<_>>()
        });

        assert_eq!(pushed, [Pushed::Queued; 16]);
        assert!(lines.is_empty(), "{lines}");
        assert_eq!(queued_flows(&mut rx), (0..8).collect::<Vec<_>>());
        assert_eq!(queued_flows(&mut device_rx), (0..8).collect::<Vec<_>>());
        assert_runs(&mut write_side).await;
    }

    /// A closed queue takes nothing and ends nothing: no line, and the write
    /// side runs on.
    #[tokio::test]
    async fn a_closed_queue_takes_nothing_and_ends_nothing() {
        let session_id = ObjectId::new();
        let (queue, rx, mut write_side) = client_queue(ObjectId::new(), 1, OUTBOUND_BYTES);
        drop(rx);
        let (tx, device_rx) = mpsc::channel(1);
        drop(device_rx);
        let device = OriginQueue::device_origin(ObjectId::new(), tx).for_session(session_id);

        let (pushed, lines) = capture(tracing::Level::INFO, || {
            [
                queue.for_session(session_id).send(accept(session_id, 0)),
                queue.send(reply_n(1)),
                device.send(accept(session_id, 2)),
            ]
        });

        assert_eq!(pushed, [Pushed::Closed; 3]);
        assert!(lines.is_empty(), "{lines}");
        assert_runs(&mut write_side).await;
    }

    /// A policy granting `127.0.0.1:port` on every device to `subjects`.
    fn policy(subjects: Vec<PolicySubject>, port: u16) -> TunnelPolicy {
        let now = DateTime::now();
        TunnelPolicy {
            id: Some(ObjectId::new()),
            tenant_id: ObjectId::new(),
            name: format!("grant :{port}"),
            subjects,
            targets: vec![PolicyTarget::AllAgents],
            allowlist: vec![DestinationRule {
                host_pattern: HostPattern::Cidr("127.0.0.0/8".into()),
                port_range: PortRange {
                    low: port,
                    high: port,
                },
                proto: ProtocolKind::Any,
            }],
            max_concurrent_flows: None,
            max_bytes_per_session: None,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        }
    }

    fn role(role_id: ObjectId) -> PolicySubject {
        PolicySubject::RoleId { role_id }
    }

    /// [`forward_role_ids`] over `policies` with a lookup that answers
    /// `answer`, and how many times the lookup ran.
    fn resolve(
        policies: &[TunnelPolicy],
        answer: Result<Vec<ObjectId>, &'static str>,
    ) -> (Vec<ObjectId>, u32) {
        let calls = Cell::new(0);
        let lookup = || {
            calls.set(calls.get() + 1);
            std::future::ready(answer)
        };
        let roles =
            futures::executor::block_on(forward_role_ids(policies, lookup, ObjectId::new()));
        (roles, calls.get())
    }

    /// Whether `evaluate` lets `subject` reach `127.0.0.1:port` on some device.
    fn allows(policies: &[TunnelPolicy], subject: &ResolvedSubject, port: u16) -> bool {
        matches!(
            evaluate(
                policies,
                subject,
                ObjectId::new(),
                "127.0.0.1",
                port,
                ProtocolKind::Tcp
            ),
            Decision::Allow { .. }
        )
    }

    /// FR-163 — the owner's membership is read for a forward only when a
    /// live policy names the owner in a `UserId` subject: a deleted policy,
    /// another person's subject or a role's never asks for it.
    #[test]
    fn only_a_live_policy_naming_the_owner_asks_for_the_owners_membership() {
        let owner = ObjectId::new();
        let naming = policy(vec![PolicySubject::UserId { user_id: owner }], 9000);
        assert!(names_person(std::slice::from_ref(&naming), owner));
        let other = policy(
            vec![PolicySubject::UserId {
                user_id: ObjectId::new(),
            }],
            9000,
        );
        assert!(!names_person(
            &[other, policy(vec![role(ObjectId::new())], 9000)],
            owner
        ));
        let deleted = TunnelPolicy {
            deleted_at: Some(bson::DateTime::now()),
            ..naming
        };
        assert!(!names_person(&[deleted], owner));
    }

    /// Run `f` with every WARN+ event captured; return its value and the text.
    fn capture_warns<T>(f: impl FnOnce() -> T) -> (T, String) {
        capture(tracing::Level::WARN, f)
    }

    /// Run `f` with every event at `level` or above captured; return its
    /// value and the text. Installed thread-scoped, through the one capture
    /// helper (#3403), so a parallel test's events never land in it.
    fn capture<T>(level: tracing::Level, f: impl FnOnce() -> T) -> (T, String) {
        let buf = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(buf.clone())
            .with_max_level(level)
            .finish();
        let out = roomler_log_capture::with_default(subscriber, f);
        (out, buf.text())
    }

    /// No live policy names a role: no role list can change the decision, so
    /// none is read.
    #[test]
    fn without_a_role_subject_the_roles_are_not_read() {
        let others = vec![
            policy(
                vec![PolicySubject::UserId {
                    user_id: ObjectId::new(),
                }],
                9001,
            ),
            policy(
                vec![PolicySubject::TunnelClientId {
                    tunnel_client_id: ObjectId::new(),
                }],
                9002,
            ),
            policy(
                vec![PolicySubject::AgentId {
                    agent_id: ObjectId::new(),
                }],
                9003,
            ),
            policy(vec![PolicySubject::AllUsers], 9004),
        ];
        assert_eq!(resolve(&others, Ok(vec![ObjectId::new()])), (vec![], 0));
        assert_eq!(resolve(&[], Ok(vec![ObjectId::new()])), (vec![], 0));
    }

    /// A policy the evaluator skips (deleted) names no role either.
    #[test]
    fn a_deleted_role_policy_reads_nothing() {
        let mut gone = policy(vec![role(ObjectId::new())], 9000);
        gone.deleted_at = Some(DateTime::now());
        assert_eq!(resolve(&[gone], Ok(vec![ObjectId::new()])), (vec![], 0));
    }

    /// A live role subject: the roles are read once, returned as read, and
    /// decide the role policy: a holder is allowed, anyone else is not.
    #[test]
    fn a_role_subject_reads_the_roles_and_they_decide_the_policy() {
        let ops = ObjectId::new();
        let other = ObjectId::new();
        let policies = vec![policy(vec![role(ops)], 9000)];

        let (held, calls) = resolve(&policies, Ok(vec![other, ops]));
        assert_eq!((held.clone(), calls), (vec![other, ops], 1));
        let holder = ResolvedSubject {
            user_id: Some(ObjectId::new()),
            role_ids: held,
            principal: Principal::TunnelClient(ObjectId::new()),
        };
        assert!(allows(&policies, &holder, 9000), "a holder of the role");

        let (none_held, _) = resolve(&policies, Ok(vec![other]));
        let not_holder = ResolvedSubject {
            role_ids: none_held,
            ..holder
        };
        assert!(!allows(&policies, &not_holder, 9000), "a person without it");
    }

    /// The read fails: no roles, a WARN that names the origin and the error,
    /// and never an allow through a role. A user subject in the same set still
    /// allows its user: only role subjects lose.
    #[test]
    fn an_unreadable_role_list_is_no_roles_and_a_warn_never_an_allow() {
        let person = ObjectId::new();
        let origin = ObjectId::new();
        let ops = ObjectId::new();
        let policies = vec![
            policy(vec![role(ops)], 9000),
            policy(vec![PolicySubject::UserId { user_id: person }], 9001),
        ];
        let calls = Cell::new(0);
        let (roles, warns) = capture_warns(|| {
            futures::executor::block_on(forward_role_ids(
                &policies,
                || {
                    calls.set(calls.get() + 1);
                    std::future::ready(Err::<Vec<ObjectId>, _>("role store unreachable"))
                },
                origin,
            ))
        });

        assert_eq!((roles.clone(), calls.get()), (vec![], 1));
        assert!(warns.contains("WARN"), "a WARN is written: {warns}");
        assert!(warns.contains("roles unreadable"), "{warns}");
        assert!(
            warns.contains(&origin.to_hex()),
            "the WARN names the origin: {warns}"
        );
        assert!(
            warns.contains("role store unreachable"),
            "and the error: {warns}"
        );

        let subject = ResolvedSubject {
            user_id: Some(person),
            role_ids: roles,
            principal: Principal::Agent(origin),
        };
        assert!(
            !allows(&policies, &subject, 9000),
            "an unreadable role list never allows through a role"
        );
        assert!(
            allows(&policies, &subject, 9001),
            "a user subject in the same set evaluates as before"
        );
    }

    /// FR-133 P2e: what network sends a caller, inline in the tunnel, SSH and
    /// DERP handlers, so read from the source (docs anchor these files'
    /// lines). The tunnel client prints an open error as `{code}: {message}`
    /// and the tunnel audit stores a forward's reject reason, so each names
    /// the device, never an "agent"; the codes are wire names and stay. The
    /// clients' classifier reads an open error by its code (`origin_revoked`,
    /// `cross_tenant`), and a forward's reason must never read as the client's
    /// session-death signal (`is_session_gone_reject`). `roomler ssh` and the web
    /// app print the SSH route's refusals.
    #[test]
    fn network_refusals_say_device_not_agent() {
        use roomler_ai_remote_control::signaling::{
            REJECT_REASON_NO_SESSION, REJECT_REASON_SESSION_GONE, REJECT_REASON_SESSION_MISMATCH,
        };
        fn code(src: &str) -> &str {
            &src[..src.find("#[cfg(test)]").unwrap_or(src.len())]
        }
        let files: [(&str, &str, &[&str], &[&str]); 3] = [
            (
                "tunnel.rs",
                code(include_str!("tunnel.rs")),
                &[
                    "\"device {agent_id} does not exist\"",
                    "\"device belongs to a different tenant\"",
                    "\"device is quarantined or deleted\"",
                    "\"device is homed on another pod; re-dial and retry\"",
                    "\"originating device could not be read; retry the open\"",
                    "\"device row vanished\"",
                    "\"device unreachable: {e}\"",
                ],
                &[
                    "agent {agent_id} does not exist",
                    "agent belongs to a different tenant",
                    "\"agent is quarantined or deleted",
                    "\"agent is homed on another pod",
                    "originating agent is",
                    "agent row vanished",
                    "agent unreachable",
                ],
            ),
            (
                "routes/agent_ssh.rs",
                code(include_str!("routes/agent_ssh.rs")),
                &[
                    "\"Invalid device id\"",
                    "\"Device not found\"",
                    "this device's daemon cannot run SSH sessions as the person at its screen",
                    "this device's daemon does not honour consent_mode yet (needs the P5d daemon)",
                ],
                &[
                    "Invalid agent id",
                    "Agent not found",
                    "this device's agent",
                    "the P5d agent",
                ],
            ),
            (
                "derp.rs",
                code(include_str!("derp.rs")),
                &["\"Invalid device ID\""],
                &["Invalid agent ID"],
            ),
        ];
        for (file, code, says, said) in files {
            for words in says {
                assert!(code.contains(words), "{file} no longer says {words}");
                for phrase in [
                    REJECT_REASON_SESSION_GONE,
                    REJECT_REASON_NO_SESSION,
                    REJECT_REASON_SESSION_MISMATCH,
                ] {
                    assert!(!words.contains(phrase), "{words} reads as session death");
                }
            }
            for words in said {
                assert!(!code.contains(words), "{file} says {words} again");
            }
        }
    }
}
