// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! The `network`-owned arms of the agent socket that have not moved yet
//! (FR-69): SSH activity + the SSH request leg, key-rotation reports, DERP
//! tickets, relay probe reports, and the tunnel relay (this agent as a
//! tunnel TARGET). The socket itself is the fleet module's since P5c and the
//! controller's `rc:*` path is the remote module's since P6; what is left
//! here leaves with `network` (P7).

use bson::oid::ObjectId;
use roomler_ai_remote_control::signaling::{ClientMsg, RelayRegionRtt, ServerMsg};
use tracing::{debug, info, warn};

use crate::{NetworkState, TunnelClientOutbound, tunnel::Pushed};

// FR-69 P5a: the rc control pair (publish + apply) is the fleet module's now;
// re-exported so every path in this crate reads as before.
pub use roomler_ai_mod_fleet::ctrl::{apply_rc_ctrl, publish_rc_ctrl};
// FR-69 P5c — the agent socket and its pump moved to the fleet module too;
// the relay probe report (network's, still here) reads the RTT ladder the
// hello uses.
pub use roomler_ai_mod_fleet::socket::prefs_from_rtt;

/// Minimum spacing between Mongo persists of an agent's probe table. The
/// Hub's live copy refreshes on EVERY report regardless.
const PROBE_PERSIST_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);

/// Persist one device-reported SSH activity row (P8).
///
/// Everything trustworthy in the row — which tenant, which device — is taken
/// from the authenticated connection by the caller and passed in here;
/// everything else is the device's claim. Best-effort by design: a log line
/// must never be able to disturb a live session, so a failed insert is warned
/// and dropped.
///
/// `detail` is re-clamped server-side. The device already caps it, but a
/// length bound that only exists on the reporting side is not a bound.
#[allow(clippy::too_many_arguments)]
pub async fn record_ssh_activity(
    state: &NetworkState,
    tenant_id: ObjectId,
    agent_id: ObjectId,
    grant_id: Option<String>,
    caller: String,
    kind: roomler_ai_remote_control::models::SshActivityKind,
    detail: Option<String>,
    exit_code: Option<i32>,
    allowed: bool,
) {
    use roomler_ai_remote_control::models::SshActivityEvent;

    let detail = detail.map(|mut d| {
        if d.chars().count() > SshActivityEvent::MAX_DETAIL {
            d = d.chars().take(SshActivityEvent::MAX_DETAIL).collect();
            d.push('…');
        }
        d
    });
    let event = SshActivityEvent {
        id: None,
        tenant_id,
        agent_id,
        grant_id,
        caller,
        kind,
        detail,
        exit_code,
        allowed,
        at: bson::DateTime::now(),
    };
    if let Err(e) = state.ssh_activity.record(event).await {
        warn!(%agent_id, %e, "ssh_activity insert failed");
    }
}

/// FR-40 — persist a device's [`ClientMsg::KeyRotated`] onto its agent row.
/// Same rules as the config report: last report wins, `reported_at`
/// is stamped here, `detail` is re-clamped on receipt. Public keys only —
/// the frame has no field for anything else, by construction.
#[allow(clippy::too_many_arguments)]
pub async fn record_key_rotation_report(
    state: &NetworkState,
    tenant_id: ObjectId,
    agent_id: ObjectId,
    request_id: String,
    outcome: roomler_ai_remote_control::models::KeyRotationOutcome,
    old_public_key: Option<String>,
    new_public_key: Option<String>,
    key_epoch: u32,
    detail: Option<String>,
) {
    use roomler_ai_remote_control::models::KeyRotationReport;

    let clamp = |s: String, max: usize| -> String {
        if s.chars().count() > max {
            let mut t: String = s.chars().take(max).collect();
            t.push('…');
            t
        } else {
            s
        }
    };
    // A WireGuard public key is 44 base64 chars; anything longer is not one.
    const MAX_KEY: usize = 64;
    let report = KeyRotationReport {
        request_id: clamp(request_id, 64),
        outcome,
        old_public_key: old_public_key.map(|k| clamp(k, MAX_KEY)),
        new_public_key: new_public_key.map(|k| clamp(k, MAX_KEY)),
        key_epoch,
        detail: detail.map(|d| clamp(d, KeyRotationReport::MAX_DETAIL)),
        reported_at: bson::DateTime::now(),
    };
    info!(
        %agent_id, request_id = %report.request_id, outcome = ?report.outcome,
        key_epoch, "overlay-key rotation reported by the device"
    );
    if let Err(e) = state
        .fleet
        .agents
        .record_key_rotation_report(tenant_id, agent_id, &report)
        .await
    {
        warn!(%agent_id, %e, "key rotation report write failed");
    }
}

/// The device-originated SSH leg (`roomler ssh <device>`).
///
/// Mirrors the fleet module's exec request and goes through the SAME
/// [`agent_ssh::dispatch`] the HTTP route uses, so there is exactly one place
/// where the gates are evaluated regardless of how the request arrived.
///
/// [`agent_ssh::dispatch`]: crate::routes::agent_ssh::dispatch
#[allow(clippy::too_many_arguments)]
pub async fn handle_agent_ssh_request(
    state: &NetworkState,
    tenant_id: bson::oid::ObjectId,
    origin_agent_id: bson::oid::ObjectId,
    request_id: String,
    target: String,
    public_key: String,
    session_secs: u64,
    // FR-137 S-B3 — an agent session's ticket, which an older agent may still
    // send. Refused, never verified: FR-90 is parked.
    ssh_ticket: Option<String>,
    reply_tx: roomler_ai_remote_control::session::ClientTx,
) {
    // A refusal carries no address, so it carries no host key either — the two
    // are only ever meaningful together.
    let fail = |msg: String| ServerMsg::SshResponse {
        request_id: request_id.clone(),
        address: None,
        port: None,
        grant_id: None,
        host_pubkey: None,
        expires_at_ms: None,
        error: Some(msg),
    };

    // The origin's owner is the person whose permissions this runs under. A
    // device whose row vanished mid-flight has no principal, so it gets
    // nothing — and LIVE means a removed device counts as vanished.
    let origin = match state
        .fleet
        .agents
        .find_live_in_tenant(tenant_id, origin_agent_id)
        .await
    {
        Ok(a) => a,
        Err(e) => {
            let _ = reply_tx.try_send(fail(format!("origin device unknown: {e}")));
            return;
        }
    };

    let agent =
        match roomler_ai_mod_fleet::socket::resolve_exec_target(&state.fleet, tenant_id, &target)
            .await
        {
            Some(a) => a,
            None => {
                let _ = reply_tx.try_send(fail(format!("no device named {target:?} in this org")));
                return;
            }
        };

    // FR-137 S-B3 — a request carrying an agent session's ticket rides the
    // caller into `dispatch`, which refuses and audits it. The wire keeps the
    // field, parse-only, and ignoring it would answer a session's request as
    // the device owner's own.
    use crate::routes::agent_ssh::CallerSession;
    let session = if ssh_ticket.is_some() {
        CallerSession::Refused("an agent session's ticket, and FR-90 is parked")
    } else {
        CallerSession::None
    };
    // The person accountable: the origin device's owner.
    let accountable = origin.owner_user_id;

    // "<person> (via <device>)" — the target's log and consent prompt name
    // both the human accountable and the box the request came from.
    let who = state
        .users
        .base
        .find_by_id(accountable)
        .await
        .map(|u| u.display_name)
        .unwrap_or_else(|_| accountable.to_hex());
    let display = format!("{who} (via {})", origin.name);
    let caller = crate::routes::agent_ssh::Caller {
        user_id: accountable,
        display,
        origin_agent_id: Some(origin_agent_id),
        session,
    };

    let res = crate::routes::agent_ssh::dispatch(
        state,
        tenant_id,
        &agent,
        &caller,
        &public_key,
        session_secs,
    )
    .await;

    // EXHAUSTIVE — this hand-written mapping is how `host_pubkey` went missing
    // on this leg in the first place: the HTTP response gained the field and a
    // field-by-field literal silently kept sending the old shape, which
    // compiles perfectly. Binding every field means the next addition has to be
    // decided about rather than forgotten.
    let crate::routes::agent_ssh::SshResponseBody {
        address,
        port,
        // Dropped on purpose: this leg answers a device that named its own
        // target, so echoing the MagicDNS name back tells it nothing it did
        // not just say. The HTTP leg keeps it for display.
        name: _,
        grant_id,
        host_pubkey,
        expires_at_ms,
        error,
    } = res;
    let msg = ServerMsg::SshResponse {
        request_id: request_id.clone(),
        address,
        port,
        grant_id,
        host_pubkey,
        expires_at_ms,
        error,
    };
    if reply_tx.try_send(msg).is_err() {
        warn!(%origin_agent_id, %request_id, "rc:ssh.response undeliverable — origin WS gone");
    }
}

/// Multi-region DERP: answer a ticket request. The ticket binds the agent's
/// overlay `(network_id, wg_public_key)` — exactly the invariants the central
/// `/derp` enforces from Mongo, so a PoP relay can enforce them with the
/// PUBLIC key alone.
///
/// FR-155 P1e: it carries `generation`, the generation of the control socket
/// that asked (its Hub entry's), never the row's. While the token rotation is
/// on, a ticket is minted only to a socket the row admits, read on the
/// primary within the DERP registration's bound
/// (`crate::derp::registration_generation`), and nothing is awaited from that
/// read to the mint. So every ticket below the row's generation was minted
/// before its rotation's commit or within that read just after it, and the
/// floor the commit pushes to the regional relays lasts at least as long as
/// that ticket does (`roomler_core::relay_floors`).
pub async fn handle_derp_ticket_request(
    state: &NetworkState,
    agent_id: ObjectId,
    tenant_id: ObjectId,
    generation: u32,
    tx: &tokio::sync::mpsc::Sender<ServerMsg>,
) {
    let Some(signer) = &state.derp_ticket else {
        debug!(%agent_id, "derp ticket requested but no signer configured");
        return;
    };
    let Some(node) =
        crate::overlay::current_node(state, crate::overlay::NodeIdentity::Agent(agent_id)).await
    else {
        debug!(%agent_id, "derp ticket requested but agent has no overlay node");
        return;
    };
    // The row's read is the last await before the mint, so the ticket is
    // minted within the read's bound of the read's start.
    if state.fleet.rc_hub.token_rotation() {
        match crate::derp::registration_generation(state, tenant_id, agent_id, generation).await {
            crate::derp::RegistrationGeneration::Admit => {}
            crate::derp::RegistrationGeneration::Refused { reason, row_gen } => {
                info!(%agent_id, generation, row_gen, reason, "derp ticket not minted: the socket is not at the row's generation");
                return;
            }
            crate::derp::RegistrationGeneration::Unavailable(e) => {
                warn!(%agent_id, generation, %e, "derp ticket not minted: the row could not be read");
                return;
            }
        }
    }
    match signer.mint_at(&node.network_id.to_hex(), &node.wg_public_key, generation) {
        Ok((ticket, exp)) => {
            let _ = tx.try_send(ServerMsg::DerpTicket { ticket, exp });
        }
        Err(e) => warn!(%agent_id, %e, "derp ticket mint failed"),
    }
}

/// Multi-region relay PoPs: derive the agent's `relay_home` from a probe
/// report and fan it out (Hub live copy always; Mongo rate-limited).
///
/// Hysteresis: the home only MOVES when the best region improves on the
/// current home's measured RTT by >20%, or the current home stopped being
/// measurable (dropped from the region set, or all its samples timed out).
/// This keeps a border-line agent from flapping between two near-equal PoPs —
/// the sticky pair cache protects live pairs, this protects everything else.
pub async fn handle_relay_probe_report(
    state: &NetworkState,
    agent_id: ObjectId,
    results: &[RelayRegionRtt],
    last_persist: &mut Option<std::time::Instant>,
) {
    let map = &state.turn_map;
    if !map.enabled || map.regions.is_empty() {
        return;
    }
    let known: Vec<&RelayRegionRtt> = results
        .iter()
        .filter(|r| map.regions.contains_key(&r.region))
        .collect();
    let best = known
        .iter()
        .filter_map(|r| r.rtt_ms.map(|ms| (ms, r.region.as_str())))
        .min();
    let current = state.fleet.rc_hub.agent_relay_home(agent_id);
    let new_home: Option<String> = match (best, current.as_deref()) {
        // Nothing measurable (full-UDP-block / dead PoPs) → default region.
        (None, _) => None,
        (Some((_, b)), None) => Some(b.to_string()),
        (Some((best_ms, b)), Some(cur)) => {
            let cur_ms = known
                .iter()
                .find(|r| r.region == cur)
                .and_then(|r| r.rtt_ms);
            match cur_ms {
                None => Some(b.to_string()),
                Some(c) if f64::from(best_ms) < f64::from(c) * 0.8 => Some(b.to_string()),
                Some(_) => Some(cur.to_string()),
            }
        }
    };
    state
        .fleet
        .rc_hub
        .set_agent_relay_home(agent_id, new_home.clone(), prefs_from_rtt(results));
    let due = last_persist
        .map(|t| t.elapsed() >= PROBE_PERSIST_MIN_INTERVAL)
        .unwrap_or(true);
    if !due {
        return;
    }
    *last_persist = Some(std::time::Instant::now());
    if let Err(e) = state
        .fleet
        .agents
        .set_relay_home(agent_id, new_home.as_deref(), results)
        .await
    {
        warn!(%agent_id, %e, "set_relay_home (agents) failed");
    }
    if let Err(e) = state
        .overlay_nodes
        .set_relay_home_for_agent(agent_id, new_home.as_deref())
        .await
    {
        warn!(%agent_id, %e, "set_relay_home (overlay_nodes) failed");
    }
    debug!(%agent_id, home = ?new_home, "relay probe report processed");
}

/// Exit-side frames the relay below dropped because the device that sent
/// them does not serve the session as its exit (#4608): another device's
/// session, an ended one, or an id no open made. The line that drops each
/// shows the total.
static NOT_THE_EXIT_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether `device` serves `session_id` as its exit: the session's id is in
/// the device's set of [`NetworkState::tunnel_sessions_by_target_agent`].
/// The open puts it there before the exit is told of the session, and the
/// session's end takes it out.
fn serves_as_exit(
    exits: &dashmap::DashMap<ObjectId, std::collections::HashSet<ObjectId>>,
    device: ObjectId,
    session_id: ObjectId,
) -> bool {
    exits
        .get(&device)
        .is_some_and(|sessions| sessions.contains(&session_id))
}

/// What [`from_the_exit`] does with an exit-side frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitCheck {
    /// The device serves the session as its exit: on to [`relay_to_client`],
    /// whose no-client branch asks [`probe_split_evidence`] itself.
    Relay,
    /// Not the session's exit, and this pod holds the session's client:
    /// dropped and counted.
    DropOnly,
    /// Not the session's exit, and this pod holds no client for the session:
    /// dropped and counted, and [`probe_split_evidence`] asked, as a relay to
    /// an absent client asks it.
    DropAndProbeSplit,
}

/// The [`ExitCheck`] for a frame `device` sent for `session_id`:
/// [`serves_as_exit`] over the exit sets, then, for a drop, whether
/// `clients` (this pod's [`NetworkState::tunnel_clients_by_session`]) holds
/// the session's client. Both lookups end inside this call, so the result
/// holds no map guard.
fn check_exit_frame<Client>(
    exits: &dashmap::DashMap<ObjectId, std::collections::HashSet<ObjectId>>,
    clients: &dashmap::DashMap<ObjectId, Client>,
    device: ObjectId,
    session_id: ObjectId,
) -> ExitCheck {
    if serves_as_exit(exits, device, session_id) {
        ExitCheck::Relay
    } else if clients.contains_key(&session_id) {
        ExitCheck::DropOnly
    } else {
        ExitCheck::DropAndProbeSplit
    }
}

/// [`check_exit_frame`] for a frame `device` sent for `session_id`, asked by
/// every arm of [`relay_tunnel_msg_from_agent`] before it relays. A frame
/// for a session the device does not serve as its exit is dropped, with
/// one debug line naming the session and the device, and counted; when this
/// pod holds no client for the session, the drop asks
/// [`probe_split_evidence`] too. Nothing here awaits: the check is an owned
/// value before the relay's await or the probe's spawn.
fn from_the_exit(state: &NetworkState, device: ObjectId, session_id: ObjectId) -> bool {
    let check = check_exit_frame(
        &state.tunnel_sessions_by_target_agent,
        &state.tunnel_clients_by_session,
        device,
        session_id,
    );
    if check == ExitCheck::Relay {
        return true;
    }
    let total = NOT_THE_EXIT_TOTAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    debug!(
        session = %session_id, %device, not_the_exit_total = total,
        "agent → client relay: the device is not this session's exit; dropping"
    );
    if check == ExitCheck::DropAndProbeSplit {
        probe_split_evidence(state, session_id);
    }
    false
}

/// Intercept tunnel-flow `ClientMsg` variants from the agent and route
/// the corresponding `ServerMsg` to the registered tunnel-client (if
/// any) keyed by `session_id`. Non-tunnel variants are returned
/// unchanged so the caller can pass them to the Hub.
///
/// `agent_id` is the device that sent the frame, the connection's own. A
/// frame is relayed only when that device serves the session as its exit
/// ([`from_the_exit`]); a frame for a session another device serves is
/// dropped and counted, and consumed as a relay to an absent client is.
///
/// Returns `None` if the message was consumed by the tunnel relay
/// (don't dispatch to the Hub afterwards), or `Some(parsed)` if the
/// caller should continue with Hub dispatch.
pub async fn relay_tunnel_msg_from_agent(
    state: &NetworkState,
    agent_id: ObjectId,
    parsed: ClientMsg,
) -> Option<ClientMsg> {
    match parsed {
        ClientMsg::TcpForwardAccept {
            session_id,
            flow_id,
            dc_index,
        } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            relay_to_client(
                state,
                session_id,
                ServerMsg::TcpForwardAccept {
                    session_id,
                    flow_id,
                    dc_index,
                },
            )
            .await;
            None
        }
        ClientMsg::TcpForwardReject {
            session_id,
            flow_id,
            kind,
            reason,
        } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            state.tunnel_flows.remove(session_id, flow_id, false);
            relay_to_client(
                state,
                session_id,
                ServerMsg::TcpForwardReject {
                    session_id,
                    flow_id,
                    kind,
                    reason,
                },
            )
            .await;
            None
        }
        ClientMsg::TcpHalfClose {
            session_id,
            flow_id,
            direction,
        } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            relay_to_client(
                state,
                session_id,
                ServerMsg::TcpHalfClose {
                    session_id,
                    flow_id,
                    direction,
                },
            )
            .await;
            None
        }
        // The AGENT end of a flow closing. Byte counts are deliberately
        // ignored here: the audit row is written once, from the
        // ORIGINATOR's close (see `ws::tunnel::audit_tcp_close`), and
        // booking both ends would double every flow's volume.
        ClientMsg::TcpClosed {
            session_id,
            flow_id,
            reason,
            ..
        } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            state.tunnel_flows.remove(session_id, flow_id, false);
            relay_to_client(
                state,
                session_id,
                ServerMsg::TcpClosed {
                    session_id,
                    flow_id,
                    reason,
                },
            )
            .await;
            None
        }
        // UDP ASSOCIATE relays — mirror the Tcp* variants above. The
        // agent bound a UDP socket (Accept) / rejected / closed a UDP
        // flow; relay each to the tunnel-client by session_id.
        ClientMsg::UdpForwardAccept {
            session_id,
            flow_id,
            dc_index,
        } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            relay_to_client(
                state,
                session_id,
                ServerMsg::UdpForwardAccept {
                    session_id,
                    flow_id,
                    dc_index,
                },
            )
            .await;
            None
        }
        ClientMsg::UdpForwardReject {
            session_id,
            flow_id,
            kind,
            reason,
        } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            state.tunnel_flows.remove(session_id, flow_id, true);
            relay_to_client(
                state,
                session_id,
                ServerMsg::UdpForwardReject {
                    session_id,
                    flow_id,
                    kind,
                    reason,
                },
            )
            .await;
            None
        }
        ClientMsg::UdpClosed {
            session_id,
            flow_id,
            reason,
        } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            state.tunnel_flows.remove(session_id, flow_id, true);
            relay_to_client(
                state,
                session_id,
                ServerMsg::UdpClosed {
                    session_id,
                    flow_id,
                    reason,
                },
            )
            .await;
            None
        }
        ClientMsg::TunnelTerminate { session_id, reason } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            // FR-163 P2 — the exit ended the session, and its flows with it.
            state.tunnel_flows.end_session(session_id);
            relay_to_client(
                state,
                session_id,
                ServerMsg::TunnelTerminate {
                    session_id,
                    reason,
                    close_connection: false,
                },
            )
            .await;
            None
        }
        ClientMsg::TunnelSdpAnswer { session_id, sdp } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            relay_to_client(
                state,
                session_id,
                ServerMsg::TunnelSdpAnswer { session_id, sdp },
            )
            .await;
            None
        }
        ClientMsg::TunnelIce {
            session_id,
            candidate,
        } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            relay_to_client(
                state,
                session_id,
                ServerMsg::TunnelIce {
                    session_id,
                    candidate,
                },
            )
            .await;
            None
        }
        // Phase 1c: the agent's QUIC endpoint is up — relay its cert
        // fingerprint (for the client to pin) + dialable addrs to the
        // tunnel-client so it can connect the direct P2P QUIC link.
        ClientMsg::TunnelQuicReady {
            session_id,
            cert_fingerprint,
            addrs,
            derp_pubkey,
        } => {
            if !from_the_exit(state, agent_id, session_id) {
                return None;
            }
            relay_to_client(
                state,
                session_id,
                ServerMsg::TunnelQuicReady {
                    session_id,
                    cert_fingerprint,
                    addrs,
                    // R4 — relayed verbatim; the client needs the agent's
                    // DERP identity to dial the quic-derp-v1 leg.
                    derp_pubkey,
                },
            )
            .await;
            None
        }
        // `TunnelHello` / `TunnelOpen` / `TcpForwardRequest` /
        // `TunnelSdpOffer` are tunnel-client → server messages;
        // agents shouldn't emit them. Pass through to the Hub so a
        // misbehaving agent gets a `bad_message` rather than being
        // silently dropped.
        other => Some(other),
    }
}

/// Push a `ServerMsg` to the tunnel-client registered for
/// `session_id`. No-op when the client has gone away (peer torn
/// down between agent emit + relay).
async fn relay_to_client(state: &NetworkState, session_id: bson::oid::ObjectId, msg: ServerMsg) {
    if relay_into(&state.tunnel_clients_by_session, session_id, msg)
        .await
        .is_none()
    {
        debug!(%session_id, "agent → client relay: no registered tunnel-client; dropping");
        probe_split_evidence(state, session_id);
    }
}

/// #4662 — [`relay_to_client`]'s push: `msg` onto the queue `clients` holds
/// for `session_id`, which returns at once
/// ([`crate::tunnel::OriginQueue::send`]): a full queue ends a tunnel client's
/// socket, and drops a device origin's frame. `None` when no client is
/// registered for the session.
async fn relay_into(
    clients: &TunnelClientOutbound,
    session_id: ObjectId,
    msg: ServerMsg,
) -> Option<Pushed> {
    let queue = clients
        .get(&session_id)
        .map(|entry| entry.value().clone())?;
    let pushed = queue.send(msg);
    if pushed == Pushed::Closed {
        debug!(%session_id, "agent → client relay: channel closed");
    }
    Some(pushed)
}

/// C-3 split evidence for a tunnel frame dropped because this pod holds no
/// client for `session_id`: if ANOTHER pod owns this session's record, the
/// drop was a cross-pod split (the agent's WS re-homed away from the
/// client's pod), not a torn-down client. Counted like the A2b agent probe;
/// throttled to 1/5 s. Asked by [`relay_to_client`]'s no-client branch and
/// by [`from_the_exit`]'s drop of a frame for a session with no client on
/// this pod. Only owned values go into the spawn.
fn probe_split_evidence(state: &NetworkState, session_id: bson::oid::ObjectId) {
    if let Some(dir) = state.cluster_directory.clone() {
        static LAST_MS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

        let now = bson::DateTime::now().timestamp_millis();
        let last = LAST_MS.load(std::sync::atomic::Ordering::Relaxed);
        if now - last >= 5_000
            && LAST_MS
                .compare_exchange(
                    last,
                    now,
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
        {
            tokio::spawn(async move {
                let key = roomler_core::cluster::directory::tunnel_key(&session_id.to_hex());
                if let Ok(Some(owner)) = dir.get(&key).await
                    && dir.is_foreign(&owner)
                {
                    let total = roomler_core::cluster::metrics::SPLIT_EVIDENCE_TOTAL
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        + 1;
                    warn!(
                        session = %session_id, owner = %owner, total,
                        "SPLIT EVIDENCE: tunnel relay dropped but another pod owns the session"
                    );
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #4608 — the decision every arm of the exit-side relay asks first: a
    /// device serves a session as its exit only while the session's id is in
    /// the device's set.
    #[test]
    fn a_device_serves_only_the_sessions_in_its_exit_set() {
        let (exit, other, drained) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        let (session, others_session, ended, drained_session) = (
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
        );
        let exits = dashmap::DashMap::<ObjectId, std::collections::HashSet<ObjectId>>::new();
        exits.entry(exit).or_default().extend([session, ended]);
        exits.entry(other).or_default().insert(others_session);
        exits.entry(drained).or_default().insert(drained_session);
        // A session's end takes its id out of the exit's set; when every
        // session of a device ends at once, its whole set goes.
        exits.get_mut(&exit).expect("the exit's set").remove(&ended);
        exits.remove(&drained);

        let table = [
            ("the exit and its session", exit, session, true),
            (
                "the same device and another device's session",
                exit,
                others_session,
                false,
            ),
            ("another device and the session", other, session, false),
            ("an unknown session id", exit, ObjectId::new(), false),
            ("an id removed from the set", exit, ended, false),
            (
                "a device whose whole set was dropped",
                drained,
                drained_session,
                false,
            ),
            (
                "a device the index never held",
                ObjectId::new(),
                session,
                false,
            ),
        ];
        for (case, device, session_id, serves) in table {
            assert_eq!(serves_as_exit(&exits, device, session_id), serves, "{case}");
        }
    }

    /// #4608 — which branch of the exit check asks the split-evidence probe:
    /// only a drop of a frame for a session with no client on this pod. The
    /// exit's own frame goes on to `relay_to_client`, whose no-client branch
    /// asks the probe itself. That branch is not pinned here: it needs a
    /// `NetworkState` (MongoDB), and the probe reads the cluster directory
    /// (Redis).
    #[test]
    fn a_dropped_frame_asks_the_split_probe_only_with_no_client_on_this_pod() {
        let (exit, other) = (ObjectId::new(), ObjectId::new());
        let (session, lone) = (ObjectId::new(), ObjectId::new());
        let exits = dashmap::DashMap::<ObjectId, std::collections::HashSet<ObjectId>>::new();
        exits.entry(exit).or_default().extend([session, lone]);
        // `session`'s client is on this pod; `lone`'s is not.
        let clients = dashmap::DashMap::<ObjectId, tokio::sync::mpsc::Sender<ServerMsg>>::new();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        clients.insert(session, tx);

        let table = [
            (
                "the exit, its client on this pod",
                exit,
                session,
                ExitCheck::Relay,
            ),
            (
                "the exit, no client on this pod",
                exit,
                lone,
                ExitCheck::Relay,
            ),
            (
                "another device, the client on this pod",
                other,
                session,
                ExitCheck::DropOnly,
            ),
            (
                "another device, no client on this pod",
                other,
                lone,
                ExitCheck::DropAndProbeSplit,
            ),
            (
                "a device and a session this pod holds neither of",
                ObjectId::new(),
                ObjectId::new(),
                ExitCheck::DropAndProbeSplit,
            ),
            (
                "the exit and an unknown session id",
                exit,
                ObjectId::new(),
                ExitCheck::DropAndProbeSplit,
            ),
        ];
        for (case, device, session_id, check) in table {
            assert_eq!(
                check_exit_frame(&exits, &clients, device, session_id),
                check,
                "{case}"
            );
        }
    }

    // ─── #4662: what the session's exit relays, onto its client's queue ──

    use crate::tunnel::{OriginQueue, QueuedBytes};
    use std::time::Duration;
    use tokio::sync::mpsc;

    /// Longer than a relay that returns at once takes.
    const AT_ONCE: Duration = Duration::from_secs(1);
    /// Longer than any cell waits.
    const WAIT: Duration = Duration::from_secs(5);

    /// The registry with `queue` in it for `session_id`, as the session's open
    /// registers it.
    fn registered(session_id: ObjectId, queue: &OriginQueue) -> TunnelClientOutbound {
        let clients = TunnelClientOutbound::default();
        clients.insert(session_id, queue.for_session(session_id));
        clients
    }

    /// A tunnel client's queue of `frames` frames, which the cell fills
    /// itself, and a stand-in for its write side that runs until the queue
    /// ends it.
    fn client_queue(
        frames: usize,
    ) -> (
        OriginQueue,
        mpsc::Receiver<ServerMsg>,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, rx) = mpsc::channel(frames);
        let write_side = tokio::spawn(std::future::pending::<()>());
        let queue = OriginQueue::tunnel_client(
            ObjectId::new(),
            tx,
            QueuedBytes::new(usize::MAX),
            write_side.abort_handle(),
        );
        (queue, rx, write_side)
    }

    /// The exit's accept for flow `n`, relayed, which returns at once.
    async fn relay(clients: &TunnelClientOutbound, session_id: ObjectId, n: u32) -> Option<Pushed> {
        let accept = ServerMsg::TcpForwardAccept {
            session_id,
            flow_id: n,
            dc_index: 0,
        };
        tokio::time::timeout(AT_ONCE, relay_into(clients, session_id, accept))
            .await
            .expect("the relay returns at once")
    }

    /// The flow ids of the accepts `rx` holds, in order.
    fn flows(rx: &mut mpsc::Receiver<ServerMsg>) -> Vec<u32> {
        let mut flows = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ServerMsg::TcpForwardAccept { flow_id, .. } => flows.push(flow_id),
                other => panic!("expected rc:tunnel.tcp.accept, got {other:?}"),
            }
        }
        flows
    }

    #[tokio::test]
    async fn a_relay_to_a_full_tunnel_client_queue_ends_that_socket_once() {
        let session_id = ObjectId::new();
        let (queue, mut rx, write_side) = client_queue(1);
        let clients = registered(session_id, &queue);
        assert_eq!(relay(&clients, session_id, 0).await, Some(Pushed::Queued));

        assert_eq!(relay(&clients, session_id, 1).await, Some(Pushed::Full));

        let ended = tokio::time::timeout(WAIT, write_side)
            .await
            .expect("the full queue ends the socket");
        assert!(ended.is_err_and(|e| e.is_cancelled()));
        assert_eq!(
            relay(&clients, session_id, 2).await,
            Some(Pushed::Closed),
            "a later relay finds the socket ended"
        );
        assert_eq!(flows(&mut rx), [0], "nothing more is queued");
    }

    #[tokio::test]
    async fn a_relay_to_a_full_device_origin_queue_drops_the_frame() {
        let session_id = ObjectId::new();
        let (tx, mut rx) = mpsc::channel(1);
        let clients = registered(session_id, &OriginQueue::device_origin(ObjectId::new(), tx));
        assert_eq!(relay(&clients, session_id, 0).await, Some(Pushed::Queued));

        assert_eq!(relay(&clients, session_id, 1).await, Some(Pushed::Full));

        assert_eq!(flows(&mut rx), [0], "the frame is dropped");
        assert_eq!(
            relay(&clients, session_id, 2).await,
            Some(Pushed::Queued),
            "nothing ends: the device's socket takes the next frame"
        );
        assert_eq!(flows(&mut rx), [2]);
    }

    #[tokio::test]
    async fn a_relay_to_a_queue_with_room_queues_every_frame_in_order() {
        let session_id = ObjectId::new();
        let (queue, mut rx, mut write_side) = client_queue(8);
        let clients = registered(session_id, &queue);

        for n in 0..8 {
            assert_eq!(relay(&clients, session_id, n).await, Some(Pushed::Queued));
        }

        assert_eq!(flows(&mut rx), (0..8).collect::<Vec<_>>());
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut write_side)
                .await
                .is_err(),
            "nothing ends the socket"
        );
    }

    #[tokio::test]
    async fn a_relay_to_a_closed_queue_does_nothing() {
        let session_id = ObjectId::new();
        let (queue, rx, mut write_side) = client_queue(1);
        drop(rx);
        let clients = registered(session_id, &queue);

        assert_eq!(relay(&clients, session_id, 0).await, Some(Pushed::Closed));
        assert_eq!(
            relay(&clients, ObjectId::new(), 1).await,
            None,
            "a session with no client registered"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut write_side)
                .await
                .is_err(),
            "nothing ends the socket"
        );
    }
}
