// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! The agent socket (`/ws?role=agent`): the hello, the Hub registration,
//! presence, the read loop, the teardown order — fleet's since FR-69 P5c.
//!
//! Moved from the host's `ws/remote_control.rs` with one structural change:
//! the pipeline of relays and explicit arms that served `remote`- and
//! `network`-owned messages is ONE dispatch by `ClientMsg::namespace()`
//! through `Core::agent_socket` — the handlers those modules registered (the
//! host's transitional ones until P6/P7) — and the per-connection state
//! those arms kept in this loop's locals (the tunnel originator, its
//! sessions, the probe-persist throttle) lives behind their lifecycles,
//! keyed by the connection id minted here. The teardown order is unchanged
//! and written once (see `roomler_core::agent_socket`).
//!
//! The host keeps the `/ws` upgrade and the role gate (D7) and calls
//! [`handle_agent_socket`] from its agent branch: the URL, the wire and the
//! LB pinning are untouched.

use axum::extract::ws::{Message, WebSocket};
use bson::oid::ObjectId;
use futures::{SinkExt, StreamExt};
use roomler_ai_remote_control::{
    models::{ConsentMode, RpcCap},
    signaling::{AgentSysStats, ClientMsg, Owner, RelayRegionRtt, Role, ServerMsg},
    turn_creds::relay_regions_wire,
};
use roomler_ai_services::dao::base::{DaoError, DaoResult};
use std::num::NonZeroU32;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::FleetState;
use crate::hub::{DispatchCtx, ExecDelivery};
use crate::socket_end::SocketEnd;
use axum::{extract::WebSocketUpgrade, response::Response};
use roomler_core::ws::upgrade::{MAX_WS_MESSAGE_BYTES, send_goodbye_and_close, tid_matches_claim};
use roomler_core::ws::writer::{
    Queued, SendDeadline, USER_SOCKET_QUEUE_BYTES, WRITER_ENDS_WITHIN, WriteEnd, WsSender,
    write_side,
};

/// Handle a socket that authenticated as an agent.
///
/// Lifecycle: verify + look up agent, expect `rc:agent.hello`, register with
/// the Hub, then relay `rc:*` traffic in both directions until the socket closes.
#[allow(clippy::too_many_arguments)]
pub async fn handle_agent_socket(
    state: FleetState,
    socket: WebSocket,
    agent_id: ObjectId,
    tenant_id: ObjectId,
    owner_user_id: ObjectId,
    // PR-1 rehome — the affinity key this agent dialed with (None =
    // pre-S6 agent build); direction input when THIS agent originates
    // tunnel opens toward a foreign-homed target.
    dialed_tid: Option<String>,
    // FR-155 P1b — the token generation the upgrade admitted this
    // connection under (its `gen` claim).
    generation: u32,
    // FR-162 — this socket's place in the pod's table of sockets, held to the
    // end of this task. `None`: the socket budget is off.
    permit: Option<roomler_core::ws::budget::Permit>,
) {
    info!(%agent_id, %tenant_id, "remote-control agent WS connected");
    let conn_established_ms = bson::DateTime::now().timestamp_millis();

    // #4675 — the write half goes to the socket's writer once the Hub holds
    // the device (below); nothing writes to the socket before that.
    let (socket_tx, mut socket_rx) = socket.split();

    // Wait for the agent's hello message — it announces OS + capabilities.
    let hello = match hello_under_budget(&mut socket_rx, HELLO_WAIT, permit.as_ref()).await {
        Ok(ClientMsg::AgentHello {
            machine_name,
            os,
            arch,
            arch_emulated,
            agent_version,
            displays,
            caps,
            advertised_routes,
            supports_relay_regions,
            ssh_host_pubkey,
            peer_auth_key,
            // FR-138 — the sessions the device kept through the loss of its
            // last control socket, which this hello claims back.
            kept_sessions,
            // FR-158 P2 — the tunnel sessions the device kept, claimed back.
            kept_tunnels,
        }) => (
            machine_name,
            os,
            (arch, arch_emulated),
            agent_version,
            displays,
            caps,
            advertised_routes,
            supports_relay_regions,
            (ssh_host_pubkey, peer_auth_key, kept_sessions, kept_tunnels),
        ),
        Ok(other) => {
            warn!(%agent_id, ?other, "agent opened WS without rc:agent.hello — closing");
            return;
        }
        // #3517 — the socket ended before its hello. Nothing registered, so
        // the disconnect line below never prints for this connection: one
        // line of its own says how it ended, with the same fields.
        //
        // FR-22 P5a — one such end is expected, and is no warning: a
        // hand-over probe the device did not need. At a network change a
        // device opens a replacement socket beside its control socket and
        // says no hello on it. When the old socket answers first, the
        // replacement closes with the probe's own reason, and nothing was
        // ever registered for it. `log_before_hello` writes that end and the
        // socket budget's (FR-162 P1) at debug, and every other at warn.
        Err(end) => {
            end.log_before_hello(agent_id);
            return;
        }
    };
    let (
        machine_name,
        os,
        (arch, arch_emulated),
        agent_version,
        displays,
        caps,
        advertised_routes,
        supports_relay_regions,
        (ssh_host_pubkey, peer_auth_key, kept_sessions, kept_tunnels),
    ) = hello;
    // FR-155 P1c — a registration admits only the device's current
    // generation. While the rotation is on, the row is read on the primary
    // after the hello, before anything is written, and the connection's
    // generation is judged against its `token_gen` by the upgrade's rule and
    // in the upgrade's order. A refusal registers and writes nothing. From
    // this read to the admit, the pod's floor refuses a registration below a
    // rotation the pod has applied (`hub::rotation`).
    if state.rc_hub.token_rotation() {
        match registration_generation(&state, tenant_id, agent_id, generation).await {
            RegistrationGeneration::Admit => {}
            RegistrationGeneration::RowGone => {
                info!(
                    %agent_id, %tenant_id, at = "registration",
                    "refusing agent WS: row gone (a reaped ephemeral device?)"
                );
                // #4685 — answered as the registration answers a row that is
                // gone after its admit: the typed goodbye, then the close
                // frame. No writer runs yet, so both go straight onto the
                // socket, within `WRITER_ENDS_WITHIN`.
                write_refusal(socket_tx).await;
                return;
            }
            RegistrationGeneration::Other { reason, row_gen } => {
                info!(
                    %agent_id, generation, reason, row_gen, at = "registration",
                    "refusing agent WS: token of another generation"
                );
                return;
            }
        }
    }
    // FR-100 P1a — likewise a device key: stored only in its one canonical
    // shape, so a browser's first pin never starts from a key no browser can
    // import. A hint either way (the browser pins what signed), so this
    // checks a device's bug, not an attacker.
    let peer_auth_key = if peer_auth_key.is_empty()
        || roomler_ai_remote_control::signaling::peer_auth_key_is_well_formed(&peer_auth_key)
    {
        peer_auth_key
    } else {
        warn!(
            %agent_id,
            len = peer_auth_key.len(),
            "agent hello carried a malformed device key — storing none"
        );
        String::new()
    };

    // This connection's id: the key every module's per-connection state is
    // held under (`AgentCtx::conn_id`, below), and (#2552) what the row names
    // as the connection that wrote its hello, so this connection's teardown
    // writes `Offline` only while no newer hello has replaced it.
    let conn_id = uuid::Uuid::new_v4().to_string();

    // Persist: mark online, update hello fields on the Mongo row, while it is live
    // and not quarantined (#4685). Best-effort: signaling still works if Mongo lags.
    if let Err(e) = state
        .agents
        .update_hello(
            agent_id,
            &agent_version,
            &displays,
            &caps,
            &advertised_routes,
            &ssh_host_pubkey,
            &peer_auth_key,
            &arch,
            arch_emulated,
            &conn_id,
        )
        .await
    {
        warn!(%agent_id, %e, "agent update_hello failed");
    }

    // Register with the Hub and start pumping server → socket.
    //
    // rc.53: register_agent now returns `(tx, cancel, rx)`:
    //   * `tx` is captured for the eventual `unregister_agent` call so
    //     a displaced-handler late unregister doesn't evict a newer
    //     connection's entry (critique #4 race fix).
    //   * `cancel` is an `Arc<AgentCancel>` the read-loop `select!`s on,
    //     so a displacement triggers an immediate read-loop exit
    //     instead of waiting up to one 25 s keepalive interval (#3517:
    //     and it says which of the Hub's triggers fired it).
    //   * `rx` feeds the pump task as before.
    let max_sessions = caps.max_simultaneous_sessions.max(1);
    // P6 — an arbiter-capable agent serializes + fences concurrent input
    // itself; the hub then skips the P3 single-INPUT-holder downgrade.
    let input_arbiter = caps.input.iter().any(|c| c == "arbiter");
    // Fleet RPC — distilled here so the Hub can refuse a pre-feature agent
    // with 412 instead of pushing a frame it drops in its unknown-tag branch,
    // which would leave the caller waiting out its whole deadline.
    let supports_exec = caps.has_rpc(RpcCap::Exec);
    // Roomler SSH — same distillation, same reason: a grant pushed to a build
    // without the `ssh-server` feature is recorded by nobody, and the caller
    // then dials a port that authenticates them against an empty table.
    let supports_ssh = caps.has_rpc(RpcCap::Ssh);
    // FR-83 — this connection answers grants, so the server may hold the
    // caller for the answer. Equality-matched through `has_rpc`: `ssh` is a
    // prefix of it, and every pre-FR-83 agent advertises `ssh`.
    let acks_ssh_grants = caps.has_rpc(RpcCap::SshGrantAck);
    // FR-85 P3 — whether the agent serves remote recording (it advertises
    // `remote` only while its owner's gate is on), and P3c-2, whether it has
    // a recorder at all (`available`). Equality-matched: `remote` is a
    // prefix of `remote-audio`.
    let records = crate::hub::RecordSupport::from_caps(&caps);
    // FR-92 — it parses the org's keep-busy policy. Equality, never a prefix.
    let supports_keep_busy = advertises_keep_busy(&caps);
    // FR-138 — the window this connection is announced, if any: read before
    // the registration, which holds a place for each session the hello claims
    // back only under one. With the window at 0, or no `rc-resume`, nothing
    // is read.
    let crate::resume_scope::HelloWindows {
        resume,
        tunnel_advertised,
        tunnel: tunnel_window,
    } = crate::resume_scope::resume_hello(&state, tenant_id, agent_id, &caps, kept_sessions).await;
    let resume_window = resume.window;
    let crate::hub::Registration {
        tx: registered_tx,
        cancel,
        rx,
        claims: resume_claims,
        refused: refused_claims,
        reaped: reaped_at_registration,
        registered_at,
    } = match state.rc_hub.register_agent_resuming(
        agent_id,
        tenant_id,
        owner_user_id,
        os,
        max_sessions,
        input_arbiter,
        supports_exec,
        generation,
        resume,
    ) {
        Ok(registration) => registration,
        // FR-155 P1b — the connection is below the lowest generation this pod
        // admits for the device: a rotation's floor, or (P1c, while the
        // rotation is on) the entry it would replace. Nothing was registered.
        // The hello's write is left for the next hello or the presence sweep
        // to replace: a guarded Offline write here could land after the new
        // generation's hello, which this one may have followed, and mark a
        // connected device off.
        Err(refused) => {
            info!(
                %agent_id, generation, floor = refused.floor,
                "refusing agent WS: below the generation this pod admits for the device"
            );
            return;
        }
    };
    // #4675 — the socket's one writer, which alone owns its write half, and
    // the queue in front of it: as many messages as the Hub's channel to the
    // device holds, and a full queue drops a message as that channel does.
    // The pump (below) puts the Hub's messages on it; the loop's `sender`
    // keeps it open until the teardown.
    let (sender, queue) =
        WsSender::dropping(crate::hub::SERVER_TX_CAPACITY, USER_SOCKET_QUEUE_BYTES);
    let deadline = send_deadline(&state.settings.rc);
    let mut writer = tokio::spawn(write_side(socket_tx, queue, None, deadline));
    // The cell that holds this connection's tunnel resume, built here for
    // `actx` and announced below.
    let tunnel_cell = roomler_core::TunnelWindow::new(tunnel_window.unwrap_or(0));
    let kept_tunnel_claims = kept_tunnels.len();
    // FR-69 P5c — what the other modules' arms need about this connection,
    // built once. `conn_id` is per CONNECTION (a displacing connection for
    // the same agent gets its own), which is the key a module uses for the
    // state it creates on `hello` and releases on `closing`: the tunnel
    // originator with its sessions and transports, the probe-persist
    // throttle. The lifecycles run in HOOK_ORDER.
    let actx = roomler_core::AgentCtx {
        conn_id: conn_id.clone(),
        agent_id,
        tenant_id,
        owner_user_id,
        agent_version: agent_version.clone(),
        os,
        dialed_tid,
        conn_established_ms,
        generation,
        tx: registered_tx.clone(),
        // FR-158 P2b — the writer's queue, for an answer that waits for room.
        // It does not hold the queue open; a wait in progress does, until its
        // message is queued.
        socket: roomler_core::SocketQueue::new(&sender),
        resume: roomler_core::AgentResume {
            window_secs: resume_window.unwrap_or(0),
            claims: resume_claims,
            registered_at: resume_window.map(|_| registered_at),
            reaped: reaped_at_registration,
        },
        tunnel: roomler_core::TunnelResume {
            window: tunnel_cell.clone(),
            claims: crate::resume_scope::tunnel_claims(kept_tunnels),
            registered_at: tunnel_window.map(|_| registered_at),
        },
        server_ended: cancel.server_ended(),
    };
    let lifecycles = state.agent_socket.lifecycles();
    // #4685 — every registration reads the device's row on the primary after
    // its admit, whatever the token rotation says, and before the connection
    // is announced: the ONLINE transition, the presence claim and the
    // holders' `hello` all come after it. A row the upgrade refuses (removed
    // or quarantined), or a row that is gone, ends this connection as a
    // kicked one ends: its own entry leaves the Hub by its tx identity, so a
    // newer connection of the device is never taken out by it; the typed
    // goodbye and the close frame go out through the writer; and the teardown
    // runs, which finds the entry gone and so writes no Offline. Its pump
    // never starts, so nothing the Hub queued for this connection reaches the
    // device. A read that fails admits, as the rotation's read does. The
    // removal writes the row before its kick, on every pod
    // (`removal::remove_agent_device`), so in any order of the two a removed
    // device's connection is taken by the kick or ends here.
    if let Some(pause) = state.settings.rc.registration_row_check_pause {
        tokio::time::sleep(pause).await;
    }
    if let RowVerdict::Refuse(reason) = registration_row(&state, tenant_id, agent_id).await {
        let own_entry = state
            .rc_hub
            .end_refused_registration(agent_id, &registered_tx);
        info!(
            %agent_id, %tenant_id, reason, own_entry, at = "registration",
            "refusing agent WS with rc:goodbye"
        );
        queue_refusal(&sender);
        teardown(
            Teardown {
                state: &state,
                agent_id,
                tenant_id,
                machine_name: &machine_name,
                conn_id: &conn_id,
                actx: &actx,
                lifecycles: &lifecycles,
                registered_tx: &registered_tx,
                sender,
                writer,
                pump: None,
                presence_token: None,
                announced_sleep: None,
            },
            SocketEnd::Refused,
        )
        .await;
        return;
    }
    // FR-162 — the socket has carried work since its hello was read
    // (`hello_under_budget`), and the socket budget never ends a socket at
    // work. So no connection the Hub holds is one the budget ended: a socket
    // it ended registered nothing.
    debug_assert!(permit.as_ref().is_none_or(|permit| !permit.is_ended()));
    // FR-138 — the window goes out before anything answers a claim, and a
    // claim refused at once (no window, or past the device's capacity) is
    // answered now.
    if let Some(secs) = resume_window {
        let _ = registered_tx.try_send(ServerMsg::AgentResumeWindow { secs });
        info!(%agent_id, secs, claims = actx.resume.claims.len(), "rc resume window announced");
    }
    // FR-158 P2 — the tunnel window, right after FR-138's, queued before the network module's
    // `hello` (below) answers a tunnel claim. Its answers go into the socket's queue directly,
    // not through the Hub's channel, so one can reach the device first: P3 takes either order.
    // Only a connection that advertises `tunnel-resume` is told one. Then its cell goes on the
    // hub's entry, so a scope change can set it: a re-announce that finds the cell comes after
    // this frame, and one that ran before found none and the next reading corrects it.
    if let Some(secs) = tunnel_window {
        let _ = registered_tx.try_send(ServerMsg::AgentTunnelResumeWindow { secs });
        info!(%agent_id, secs, claims = kept_tunnel_claims, "tunnel resume window announced");
    }
    if tunnel_advertised {
        state
            .rc_hub
            .set_agent_tunnel_resume(agent_id, &registered_tx, &tunnel_cell);
    }
    // FR-22 Part 5 — what this server accepts of the device's hand-over, for a
    // device that asked. Silence reads as `off` on the device.
    if let Some(say) = crate::handover::announcement(&state.settings.rc.control_ws_handover, &caps)
    {
        let _ = registered_tx.try_send(say);
    }
    for session_id in &refused_claims {
        let _ = registered_tx.try_send(ServerMsg::Terminate {
            session_id: *session_id,
            reason: roomler_ai_remote_control::models::EndReason::AgentDisconnect,
            limit: None,
        });
    }
    if !refused_claims.is_empty() {
        info!(%agent_id, refused = refused_claims.len(), "rc session claims refused at the hello");
    }
    state.rc_hub.set_agent_ssh_support(agent_id, supports_ssh);
    // FR-94 — equality-matched: `exec` is its prefix (see the word's doc).
    state
        .rc_hub
        .set_agent_exec_system_support(agent_id, caps.has_rpc(RpcCap::ExecSystem));
    // FR-105 — equality-matched too: `ssh` is its prefix.
    state
        .rc_hub
        .set_agent_ssh_system_support(agent_id, caps.has_rpc(RpcCap::SshSystem));
    // FR-97 P5a — whether a command may name `run_as: console_user` to this
    // connection. Per connection: an older agent would ignore the field.
    state
        .rc_hub
        .set_agent_console_user_support(agent_id, caps.has_rpc(RpcCap::ConsoleUser));
    state
        .rc_hub
        .set_agent_ssh_grant_ack(agent_id, acks_ssh_grants);
    // FR-163 P2 — whether it ends a grant's sessions on `rc:ssh.revoke`.
    // Equality-matched: `ssh` is its prefix.
    state
        .rc_hub
        .set_agent_ssh_revoke(agent_id, caps.has_rpc(RpcCap::SshRevoke));
    // FR-163 P2 — whether it ends one flow of a tunnel session on
    // `rc:tunnel.tcp.end` / `rc:tunnel.udp.end`. Equality-matched through
    // `has_rpc`.
    state
        .rc_hub
        .set_agent_flow_end(agent_id, caps.has_rpc(RpcCap::TunnelFlowEnd));
    state.rc_hub.set_agent_record_support(agent_id, records);
    // FR-99 — whether the agent serves privacy mode (`privacy-mode`, only
    // while its owner allows it) or could (`privacy-available`).
    // Equality-matched through `has_rpc`.
    state
        .rc_hub
        .set_agent_privacy_support(agent_id, crate::hub::PrivacySupport::from_caps(&caps));
    // FR-101 P2 — whether its prompt names the features a policy says to ask
    // about. Equality-matched through `has_rpc`.
    state
        .rc_hub
        .set_agent_asks_features(agent_id, caps.has_rpc(RpcCap::SessionPolicy));
    // FR-101 P2b — and the device owner's own floor, so the hub can name it.
    state
        .rc_hub
        .set_agent_device_session_policy(agent_id, caps.session_policy);
    // FR-101 P4b-2 — whether it keeps an idle limit, so the viewer is told
    // one only where the device enforces it. Equality-matched.
    state
        .rc_hub
        .set_agent_enforces_idle(agent_id, caps.has_rpc(RpcCap::IdleTimeout));
    // FR-99 P3b — whether it honours a lock ask, so the ask is sent only
    // where the device can take it. Equality-matched.
    state
        .rc_hub
        .set_agent_honours_lock_on_end(agent_id, caps.has_rpc(RpcCap::LockOnEnd));
    // FR-128 — whether it decides `rc_overlay = auto` itself, so `auto` is
    // sent only where the device can take it. Equality-matched.
    state
        .rc_hub
        .set_agent_honours_rc_overlay_auto(agent_id, caps.has_rpc(RpcCap::RcOverlayAuto));
    state
        .rc_hub
        .set_agent_keep_busy_support(agent_id, supports_keep_busy);
    // FR-132 P1b — whether a saved desired config can be pushed to it. Before
    // the row read below, so a save that finds this unset is one that read
    // carries. Equality-matched through `has_rpc`.
    state
        .rc_hub
        .set_agent_config_support(agent_id, caps.has_rpc(RpcCap::Config));
    // The pump puts the Hub's messages on the writer's queue (above).
    let pump = tokio::spawn(pump_server_messages(rx, sender.clone(), agent_id));

    debug!(%agent_id, %machine_name, "agent registered in Hub");

    // Multi-region relay PoPs: seed the Hub's live relay_home from the row
    // (probing refreshes it within seconds when enabled), and push the probe
    // targets — ONLY to an agent that advertised the capability (its ServerMsg
    // deserializer would error on the unknown variant otherwise) and only
    // when regions are actually configured+enabled.
    let mut device_name = machine_name.clone();
    // Remote config — read off the row we are already fetching, pushed below.
    let mut desired_config = None;
    // FR-40 — a standing rotation order with no answer yet is re-ordered on
    // connect (the offline case, through the same path as the online one).
    // ⚠️ NOT an order delivered seconds ago: the device that just rotated
    // reconnects before its `rotated` report is written, and re-pushing the
    // same order there made it refuse a duplicate and overwrite its own
    // success (P1b, first field run) — see `overlay_key::should_redeliver`.
    // ⚠️ And never an order the device has ALREADY executed: its join under
    // another key is the proof (P1d, third cycle — a lost report plus two
    // reconnects turned one click into three rotations).
    let mut pending_key_rotation: Option<String> = None;
    // LIVE: the upgrade already refused a tombstone with the typed goodbye,
    // so this only differs if the device was removed in the meantime — and
    // then there is nothing to seed; the removal's kick is on its way.
    if let Ok(row) = state.agents.find_live_in_tenant(tenant_id, agent_id).await {
        if let Some(req) = row.key_rotation.as_ref()
            && !roomler_ai_remote_control::models::order_is_satisfied(
                req,
                row.overlay_identity.as_ref(),
            )
            && roomler_ai_remote_control::models::should_redeliver(
                req,
                row.key_rotation_report.as_ref(),
                bson::DateTime::now(),
            )
        {
            pending_key_rotation = Some(req.request_id.clone());
        }
        // Prefs = the persisted probe table ordered by RTT (nearest first) —
        // the load-aware fallback ladder until a fresh report replaces it.
        let prefs = prefs_from_rtt(row.relay_rtt.as_deref().unwrap_or(&[]));
        state
            .rc_hub
            .set_agent_relay_home(agent_id, row.relay_home.clone(), prefs);
        // The row name wins over the hello machine_name — admins rename devices.
        device_name = row.name;
        if !row.desired_config.is_empty() {
            desired_config = Some(row.desired_config);
        }
    }
    // P4 — announce the online transition (`agents.last_presence` ledger
    // CAS: a reconnect that was already broadcast as online stays silent).
    crate::presence::note_transition(
        &state,
        tenant_id,
        agent_id,
        &device_name,
        crate::presence::ONLINE,
    )
    .await;
    if supports_relay_regions && let Some((regions, rev)) = relay_regions_wire(&state.turn_map) {
        let _ = registered_tx.try_send(ServerMsg::RelayRegions { regions, rev });
    }

    // Remote config (docs/remote-config.md) — RECONCILE-ON-CONNECT is what a
    // device converges by, deliberately: a device that was offline for a week
    // and one that missed a save converge through the same code, so the offline
    // case is exercised on every connect rather than only when nobody is
    // watching. FR-132 P1b — a save also nudges a connected device with this
    // same frame (`remote_config::set_desired_config`), through the same hub
    // call, which keeps the two from racing. A nudge that is lost costs nothing
    // but the wait for this one.
    if let Some(desired) = desired_config {
        if caps.has_rpc(RpcCap::Config) {
            let _ = state
                .rc_hub
                .push_desired_config(agent_id, tenant_id, desired);
        } else {
            // Unlike `Goodbye`/`UpdateNow`, this one must not be sent blind.
            // A pre-feature agent drops the unknown tag in its `debug!` branch
            // and the admin is left looking at a pending change that quietly
            // evaporated — so say so here instead.
            info!(
                %agent_id, %device_name, revision = desired.revision,
                "desired config not pushed — this device's agent predates \
                 rc:agent.config; update it or apply the config locally"
            );
        }
    }

    // FR-92 — the org's keep-busy policy, on EVERY connect and BOTH ways: a
    // re-allow made while the device was offline must clear the deny it
    // persisted. Cap-gated (equality) — a pre-FR-92 agent cannot parse it.
    if supports_keep_busy {
        push_keep_busy_policy_on_connect(&state, tenant_id, agent_id, &registered_tx).await;
    }

    // FR-40 — reconcile-on-connect for a rotation order the device has not
    // answered. Cap-gated for the same reason as the config push: a
    // pre-feature agent would drop the frame silently while the dashboard
    // showed a rotation in flight — and this one is a security action.
    if let Some(request_id) = pending_key_rotation {
        if caps.has_rpc(RpcCap::KeyRotate) {
            if registered_tx
                .try_send(ServerMsg::KeyRotate {
                    request_id: request_id.clone(),
                })
                .is_ok()
            {
                info!(%agent_id, %device_name, %request_id, "overlay-key rotation order delivered on connect");
                if let Err(e) = state
                    .agents
                    .mark_key_rotation_delivered(tenant_id, agent_id, &request_id)
                    .await
                {
                    warn!(%agent_id, %e, "key_rotation delivered_at write failed");
                }
            }
        } else {
            info!(
                %agent_id, %device_name, %request_id,
                "overlay-key rotation not ordered — this device's agent predates \
                 rc:agent.key_rotate; update it first"
            );
        }
    }

    // Phase A-1 — mirror the registration into the cross-pod presence
    // directory. The owner token is per-REGISTRATION (fresh conn_id), so a
    // same-pod reconnect's late teardown can't release the new socket's
    // claim. Best-effort: Redis down ⇒ pod-local behavior only.
    let agent_hex = agent_id.to_hex();
    let presence_token = state.redis_pubsub.as_ref().map(|r| {
        r.agent_owner_token(
            &uuid::Uuid::new_v4().to_string(),
            bson::DateTime::now().timestamp_millis(),
        )
    });
    if let (Some(redis), Some(token)) = (&state.redis_pubsub, &presence_token) {
        if let Err(e) = redis.agent_presence_set(&agent_hex, token).await {
            warn!(%agent_id, %e, "agent presence SET failed (register)");
        }
        // Registered-token registry for the SIGTERM sweep (newest wins —
        // a displacing registration overwrites the displaced one's entry).
        state.agent_presence_tokens.insert(agent_id, token.clone());
    }

    // The holders learn of the connection (`actx`, above), in HOOK_ORDER,
    // once the registration's read of the row has admitted it.
    for (_, lc) in &lifecycles {
        lc.hello(&actx).await;
    }
    // FR-138 — every claim is answered before the read loop starts, so the
    // device's next frames meet its sessions decided. The module that owns
    // remote sessions answers them in its `hello`; what is left (it is not
    // mounted, or failed part way) is refused here.
    let unanswered = state
        .rc_hub
        .refuse_unanswered_claims(agent_id, &registered_tx);
    if !unanswered.is_empty() {
        warn!(%agent_id, unanswered = unanswered.len(), "rc session claims no module answered — refused");
    }

    // Build a ctx once — it's Copy-able across messages for this connection.
    let ctx = DispatchCtx {
        role: Role::Agent,
        user_id: None,
        agent_id: Some(agent_id),
        controller_name: None,
        controller_tx: None,
        // Unused for agent-role dispatch (only a controller's SessionRequest
        // consumes these); harmless defaults.
        consent_mode: ConsentMode::Prompt,
        override_reason: None,
        input_mode: None,
        tenant_name: None,
        may_record: false,
        rc_overlay: roomler_ai_remote_control::models::RcOverlayMode::Off,
        session_policy: crate::hub::OrgPolicy::Unavailable,
        max_duration: None,
        idle_secs: None,
        lock_on_end: None,
        org_session_cap: None,
        slot: None,
    };

    // Phase A-1 — server-side receive-liveness, symmetric to the agent's
    // rc.293 deadline: reconnect/reap must key on frames RECEIVED, because
    // a TLS-inspecting middlebox keeps the TCP leg alive (ACKing) long
    // after the peer is gone. The device's own frames feed this deadline:
    // its 25 s pings and 30 s heartbeats mean a healthy inbound leg is
    // never silent for 90 s. The server sends no Ping on this socket (its
    // writer runs with no Ping period, #4675). Breaking the loop runs the
    // normal teardown below — the read loop IS the reaper; no registry, no
    // sweeper task. The writer's own end (a write that failed or missed its
    // send deadline) ends the loop too, in the arm after the cancel.
    let rx_deadline = std::time::Duration::from_secs(state.settings.rc.ws_rx_deadline_secs.max(2));
    let mut liveness = tokio::time::interval(std::time::Duration::from_secs(
        state.settings.rc.ws_liveness_tick_secs.max(1),
    ));
    liveness.tick().await; // arm; first tick fires immediately
    let mut last_rx = std::time::Instant::now();
    // FR-55 P4 — the device's goodbye before a sleep, when it said one: the
    // teardown's offline transition carries it, so a dashboard learns why the
    // device went in the same event that tells it the device went.
    let mut announced_sleep: Option<roomler_ai_remote_control::models::SleepView> = None;
    // #4676 — what this connection writes for the `rc:rpc.result`s the Hub
    // did not resolve ([`ResultLines`]).
    let mut results = ResultLines::default();

    // Read loop. rc.53: wrapped in `tokio::select!` so the Hub's
    // displacement-cancel notify exits this loop within milliseconds
    // — without the cancel arm, a displaced socket would linger up
    // to one 25 s keepalive interval (auto-fail #3 in v2 plan).
    //
    // #3517 — every exit breaks with how the socket ended, and the
    // disconnect line at the end of the teardown carries it. A bare
    // `break` does not compile here, so a new exit has to name its cause.
    let end = loop {
        tokio::select! {
            // `biased` so cancel fires deterministically when both
            // arms are ready in the same poll cycle. Without this,
            // tokio's random arm selection could starve the cancel
            // for several iterations in a hot read loop.
            biased;
            _ = cancel.notified() => {
                let end = SocketEnd::Cancelled(cancel.reason());
                info!(
                    %agent_id,
                    by = end.by().map(tracing::field::display),
                    "agent connection cancelled by Hub; exiting read-loop"
                );
                break end;
            }
            // #4675 — the writer's end: a write that failed or did not
            // complete within its send deadline, a lost link. The device
            // dials again, as after any close.
            ended = &mut writer => {
                let end = SocketEnd::Writer(ended.ok());
                info!(
                    %agent_id,
                    cause = %end.cause(),
                    "agent WS writer ended; exiting read-loop"
                );
                break end;
            }
            _ = liveness.tick() => {
                let elapsed = last_rx.elapsed();
                if elapsed > rx_deadline {
                    let elapsed_s = elapsed.as_secs();
                    warn!(%agent_id, elapsed_s,
                        "agent WS receive-liveness deadline exceeded — reaping half-open socket");
                    break SocketEnd::LivenessDeadline { elapsed_s };
                }
                continue;
            }
            maybe_msg = socket_rx.next() => {
                let Some(msg) = maybe_msg else { break SocketEnd::StreamEnd };
                // EVERY inbound frame proves the leg alive — including
                // Pings/Pongs/Binary (the catch-all below).
                last_rx = std::time::Instant::now();
                match msg {
                    Ok(Message::Text(text)) => match serde_json::from_str::<ClientMsg>(&text) {
                        Ok(parsed) => {
                            // FR-69 P5c — every message has ONE owner
                            // (`ClientMsg::namespace()`). Fleet's own arms run
                            // below; `remote`'s and `network`'s run through the
                            // handlers their modules registered on the core —
                            // the tunnel relays, the overlay relay, the probe
                            // report, the DERP ticket, SSH, key rotation, the
                            // session stats. A handler hands back what it did
                            // not consume, and that reaches the Hub's own
                            // dispatch below exactly as before.
                            let parsed = match parsed.namespace() {
                                Owner::Fleet => parsed,
                                owner => match state.agent_socket.handler(owner.id()) {
                                    Some(handler) => match handler.handle(&actx, parsed).await {
                                        Some(rest) => rest,
                                        None => continue,
                                    },
                                    None => {
                                        debug!(
                                            %agent_id, owner = owner.id(),
                                            "no agent-socket handler registered for this owner — the message reaches the Hub dispatch"
                                        );
                                        parsed
                                    }
                                },
                            };
                            // Fleet RPC. Rebinding through a `match` rather
                            // than two `if let`s keeps `parsed` un-moved on
                            // the fall-through path that still reaches the
                            // Hub dispatch below.
                            let parsed = match parsed {
                                // A command's answer — resolve whoever is
                                // parked on it, when this device is the one its
                                // command went to (#4676). An unknown id is
                                // normal: that caller already hit its deadline.
                                ClientMsg::RpcResult {
                                    request_id,
                                    exit_code,
                                    stdout,
                                    stderr,
                                    truncated,
                                    duration_ms,
                                    error,
                                } => {
                                    let delivery = state.rc_hub.deliver_exec_result(
                                        agent_id,
                                        &request_id,
                                        roomler_ai_remote_control::models::ExecOutcome {
                                            exit_code,
                                            stdout,
                                            stderr,
                                            truncated,
                                            duration_ms,
                                            error,
                                            // FR-94 — a worker's result says
                                            // nothing about its identity; the
                                            // audit's `ran_as` is the server's
                                            // own routing decision.
                                            ran_as: None,
                                        },
                                    );
                                    results.say(agent_id, &request_id, delivery);
                                    continue;
                                }
                                // A device asking to run something on ANOTHER
                                // device (`roomler exec`). Spawned: the
                                // target's command can take minutes and this
                                // is the REQUESTING agent's read loop.
                                ClientMsg::RpcExecRequest {
                                    request_id,
                                    target,
                                    shell,
                                    command,
                                    timeout_ms,
                                } => {
                                    let state = state.clone();
                                    let reply_tx = registered_tx.clone();
                                    tokio::spawn(async move {
                                        handle_agent_exec_request(
                                            &state, tenant_id, agent_id, request_id, target, shell,
                                            command, timeout_ms, reply_tx,
                                        )
                                        .await;
                                    });
                                    continue;
                                }
                                // Remote config — the device's own account of
                                // what it did with a pushed desired-config
                                // (`docs/remote-config.md`). Recorded on the
                                // agent row rather than in `config_audit`:
                                // that collection holds the SERVER's decisions
                                // and is authoritative, while this is a claim
                                // by a host that may be compromised. Folding
                                // them together would leave a reader unable to
                                // tell which is which.
                                //
                                // ⚠️ `tenant_id` / `agent_id` come from the
                                // authenticated WS, never the frame, so a
                                // device can only report about itself.
                                ClientMsg::ConfigStatus {
                                    revision,
                                    outcome,
                                    live,
                                    needs_restart,
                                    detail,
                                } => {
                                    let state = state.clone();
                                    tokio::spawn(async move {
                                        record_config_report(
                                            &state,
                                            tenant_id,
                                            agent_id,
                                            revision,
                                            outcome,
                                            live,
                                            needs_restart,
                                            detail,
                                        )
                                        .await;
                                    });
                                    continue;
                                }
                                // FR-55 P4 — the device is going to sleep. It is
                                // a goodbye: record why, then leave the loop so
                                // the ordinary teardown runs NOW (the Hub
                                // unregistration, the Offline write, the offline
                                // transition), instead of the device reading
                                // online until the receive deadline reaps a
                                // socket nobody will answer. The agent closes its
                                // side as well, so a server that cannot decode
                                // the notice still sees the close.
                                //
                                // Inline, not spawned: the record must be on the
                                // row before the offline event tells a dashboard
                                // to look. ⚠️ `agent_id` is the authenticated
                                // socket's, and the write is keyed by this
                                // connection's hello (`conn_id`): a displaced
                                // connection cannot mark a reconnected device
                                // asleep.
                                ClientMsg::AgentSleeping { power } => {
                                    info!(
                                        %agent_id,
                                        policy = %power.policy,
                                        on_ac = ?power.on_ac,
                                        held = power.held,
                                        "agent is going to sleep — closing its socket as the goodbye (FR-55 P4)"
                                    );
                                    let notice = roomler_ai_remote_control::models::SleepNotice {
                                        at: bson::DateTime::now(),
                                        power,
                                    };
                                    match state.agents.record_sleep(agent_id, &conn_id, &notice).await {
                                        Ok(true) => {
                                            announced_sleep = roomler_ai_remote_control::models::SleepView::of(
                                                Some(&notice),
                                                false,
                                            );
                                        }
                                        Ok(false) => debug!(
                                            %agent_id,
                                            "sleep notice from a connection that no longer holds the row — not recorded"
                                        ),
                                        Err(e) => warn!(%agent_id, %e, "agent record_sleep failed"),
                                    }
                                    break SocketEnd::Sleep;
                                }
                                other => other,
                            };
                            // Phase 7: refresh last_seen_at on every heartbeat. Hub
                            // dispatch is a no-op for AgentHeartbeat (handled here);
                            // we still call dispatch so any future routing logic
                            // (e.g. metrics fan-out) only needs one entry point.
                            // Stats PR-1: destructure the fields BEFORE `parsed`
                            // moves into dispatch — the sample ingest below needs
                            // them. The legacy rss/cpu scalars are hardcoded 0 on
                            // every shipped agent, so they are deliberately NOT
                            // persisted (a real zero must stay distinguishable
                            // from "not measured"; the v2 `sys` block covers it).
                            let heartbeat_sessions = if let ClientMsg::AgentHeartbeat {
                                active_sessions,
                                sys,
                                srflx_count,
                                warm_relay,
                                companion_version,
                                caps,
                                keep_busy,
                                power,
                                ..
                            } = &parsed
                            {
                                Some((
                                    *active_sessions,
                                    sys.clone(),
                                    *srflx_count,
                                    warm_relay.clone(),
                                    companion_version.clone(),
                                    caps.clone(),
                                    (keep_busy.clone(), power.clone()),
                                ))
                            } else {
                                None
                            };
                            if let Err(e) = state.rc_hub.dispatch(&ctx, parsed) {
                                warn!(%agent_id, %e, "rc:* dispatch failed (agent)");
                            }
                            if let Some((
                                active_sessions,
                                sys,
                                srflx_count,
                                warm_relay,
                                companion_version,
                                caps,
                                (keep_busy, power),
                            )) = heartbeat_sessions
                            {
                                // FR-43 P2c — an agent announces changed
                                // capabilities here because caps otherwise
                                // travel only in `rc:agent.hello`, and a macOS
                                // daemon's GUI worker attaches after that.
                                //
                                // ⚠️ `None` means "no news", NOT "no
                                // capabilities": the stored blob must be left
                                // alone, the same rule as `permissions`' own
                                // `None` vs `Some([])`.
                                if let Some(caps) = caps.as_ref()
                                    && let Err(e) =
                                        state.agents.update_capabilities(agent_id, caps).await
                                {
                                    warn!(%agent_id, %e, "agent update_capabilities failed");
                                }
                                // FR-85 P3 — the device's owner switches remote
                                // recording on or off while connected, and the
                                // agent re-announces its caps here. Without this
                                // the hub would keep the hello's answer until the
                                // next reconnect: an owner's OFF would still let
                                // controllers ask for RECORD (the device refuses
                                // them, but the grant should not say yes), and an
                                // ON would do nothing. Same `None` rule as above.
                                if let Some(caps) = caps.as_ref() {
                                    state.rc_hub.set_agent_record_support(
                                        agent_id,
                                        crate::hub::RecordSupport::from_caps(caps),
                                    );
                                    // FR-99 — the owner switches privacy mode
                                    // on or off while connected: the same
                                    // reasoning, and an OFF must stop the
                                    // next grant at once.
                                    state.rc_hub.set_agent_privacy_support(
                                        agent_id,
                                        crate::hub::PrivacySupport::from_caps(caps),
                                    );
                                    // FR-101 P2 — and whether its prompt names
                                    // `ask` features, for an agent that updated
                                    // its words without reconnecting.
                                    state.rc_hub.set_agent_asks_features(
                                        agent_id,
                                        caps.has_rpc(RpcCap::SessionPolicy),
                                    );
                                    // FR-101 P2b — and its floor: a new
                                    // `off` reaches the next grant at once.
                                    state.rc_hub.set_agent_device_session_policy(
                                        agent_id,
                                        caps.session_policy,
                                    );
                                    // FR-101 P4b-2 — and its idle word.
                                    state.rc_hub.set_agent_enforces_idle(
                                        agent_id,
                                        caps.has_rpc(RpcCap::IdleTimeout),
                                    );
                                    // FR-99 P3b — and its lock word.
                                    state.rc_hub.set_agent_honours_lock_on_end(
                                        agent_id,
                                        caps.has_rpc(RpcCap::LockOnEnd),
                                    );
                                    // FR-128 — and its `auto` word.
                                    state.rc_hub.set_agent_honours_rc_overlay_auto(
                                        agent_id,
                                        caps.has_rpc(RpcCap::RcOverlayAuto),
                                    );
                                    // FR-94 — the SYSTEM service came up, was
                                    // anchored, or went away while this worker
                                    // stayed connected: route the next command
                                    // by what the device says now.
                                    state.rc_hub.set_agent_exec_system_support(
                                        agent_id,
                                        caps.has_rpc(RpcCap::ExecSystem),
                                    );
                                    // FR-105 — and its SSH word, for the
                                    // same reason.
                                    state.rc_hub.set_agent_ssh_system_support(
                                        agent_id,
                                        caps.has_rpc(RpcCap::SshSystem),
                                    );
                                    // FR-163 P2 — and its revoke word. The
                                    // device reads its switch at each
                                    // announcement, and the switch changes
                                    // only with the daemon's environment or
                                    // config, so at a restart.
                                    state.rc_hub.set_agent_ssh_revoke(
                                        agent_id,
                                        caps.has_rpc(RpcCap::SshRevoke),
                                    );
                                    // FR-163 P2 — and its flow-end word, read
                                    // at each announcement for the same reason.
                                    state.rc_hub.set_agent_flow_end(
                                        agent_id,
                                        caps.has_rpc(RpcCap::TunnelFlowEnd),
                                    );
                                    // FR-92 — the owner re-allowed keep busy on
                                    // the device, so its word reappeared: hand it
                                    // the org's policy NOW, or a deny made while
                                    // the word was absent would never reach it.
                                    // Only on the reappearance — caps are also
                                    // re-announced for the record word and the
                                    // worker's permissions.
                                    let keep_busy = advertises_keep_busy(caps);
                                    let had_keep_busy = state
                                        .rc_hub
                                        .set_agent_keep_busy_support(agent_id, keep_busy);
                                    if keep_busy && !had_keep_busy {
                                        push_keep_busy_policy_on_connect(
                                            &state,
                                            tenant_id,
                                            agent_id,
                                            &registered_tx,
                                        )
                                        .await;
                                    }
                                }
                                match state
                                    .agents
                                    .touch_heartbeat(
                                        agent_id,
                                        warm_relay.as_deref(),
                                        companion_version.as_deref(),
                                        keep_busy.as_ref(),
                                        power.as_ref(),
                                    )
                                    .await
                                {
                                    // FR-92 P7 — the row as it was BEFORE this
                                    // beat came back with the write: an edge
                                    // between its brief and this one is a
                                    // history row (the device's claim). Inline,
                                    // not spawned: edges are rare, and two
                                    // beats' edges must land in order.
                                    //
                                    // ⚠️ `tenant_id` / `agent_id` are the
                                    // authenticated socket's, never the frame's.
                                    Ok(Some(before)) => {
                                        crate::keep_busy::record_device_edge(
                                            &state,
                                            tenant_id,
                                            agent_id,
                                            &before,
                                            keep_busy.as_ref(),
                                        )
                                        .await;
                                    }
                                    Ok(None) => {
                                        debug!(%agent_id, "heartbeat for a device row that is gone");
                                    }
                                    Err(e) => {
                                        warn!(%agent_id, %e, "agent touch_heartbeat failed");
                                    }
                                }
                                // C4 stage 2 (PR-B) — the warm leg mirrored onto
                                // the overlay-node row is `network`'s write
                                // (FR-69 P5c): its lifecycle does it.
                                for (_, lc) in &lifecycles {
                                    lc.heartbeat(&actx, warm_relay.as_deref()).await;
                                }
                                if state.settings.stats.enabled {
                                    let unix = std::time::SystemTime::now()
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .unwrap_or_default()
                                        .as_secs()
                                        as i64;
                                    // Wave 2 — the per-peer edges ride the
                                    // same block; pulled out before `sys`
                                    // is consumed below.
                                    let mesh_links: Vec<bson::Document> = sys
                                        .as_ref()
                                        .map(|s| s.links.iter().map(mesh_link_doc).collect())
                                        .unwrap_or_default();
                                    let sys_doc = sys.map(|s| machine_sys_doc(&s, srflx_count));
                                    if let Err(e) = state
                                        .stats
                                        .upsert_machine_sample(
                                            tenant_id,
                                            agent_id,
                                            unix,
                                            active_sessions,
                                            sys_doc,
                                        )
                                        .await
                                    {
                                        debug!(%agent_id, %e, "machine sample persist failed");
                                    }
                                    // Wave 2 — this agent's view of the
                                    // mesh, replaced whole (one row per
                                    // agent). Kept OUT of the minute
                                    // buckets: it's current-state, not a
                                    // time series, and the graph reads
                                    // the newest snapshot per agent.
                                    if !mesh_links.is_empty()
                                        && let Err(e) = state
                                            .stats
                                            .upsert_mesh_snapshot(tenant_id, agent_id, &mesh_links)
                                            .await
                                    {
                                        debug!(%agent_id, %e, "mesh snapshot persist failed");
                                    }
                                }
                                // Phase A-1 — refresh the presence claim, gated
                                // on STILL holding the hub slot (an admin-kicked
                                // agent whose socket lingers must not re-assert
                                // a record the hub no longer serves).
                                if state.rc_hub.is_agent_online(agent_id)
                                    && let (Some(redis), Some(token)) =
                                        (&state.redis_pubsub, &presence_token)
                                    && let Err(e) =
                                        redis.agent_presence_set(&agent_hex, token).await
                                {
                                    debug!(%agent_id, %e, "agent presence refresh failed");
                                }
                            }
                        }
                        Err(e) => {
                            debug!(%agent_id, %e, "ignoring non-rc:* message on agent socket");
                        }
                    },
                    // The WebSocket library's own Pong answers the Ping. A
                    // Pong that the loop wrote would be a second one.
                    Ok(Message::Ping(_)) => {}
                    Ok(Message::Close(frame)) => break SocketEnd::of_close(frame),
                    Err(e) => break SocketEnd::of_error(&e),
                    _ => {}
                }
            }
        }
    };

    teardown(
        Teardown {
            state: &state,
            agent_id,
            tenant_id,
            machine_name: &machine_name,
            conn_id: &conn_id,
            actx: &actx,
            lifecycles: &lifecycles,
            registered_tx: &registered_tx,
            sender,
            writer,
            pump: Some(pump),
            presence_token,
            announced_sleep,
        },
        end,
    )
    .await;
}

/// #4685 — what a registered connection's [`teardown`] needs. The read
/// loop's ends and the registration's refusal end through the same one.
struct Teardown<'a> {
    state: &'a FleetState,
    agent_id: ObjectId,
    tenant_id: ObjectId,
    machine_name: &'a str,
    /// The connection's id, which its hello wrote on the row.
    conn_id: &'a str,
    actx: &'a roomler_core::AgentCtx,
    lifecycles: &'a [(
        &'static str,
        std::sync::Arc<dyn roomler_core::AgentSocketLifecycle>,
    )],
    /// The Hub's channel to this connection: its tx identity.
    registered_tx: &'a roomler_ai_remote_control::session::ClientTx,
    sender: WsSender,
    writer: tokio::task::JoinHandle<WriteEnd>,
    /// `None` at a refused registration, whose pump never started.
    pump: Option<tokio::task::JoinHandle<()>>,
    /// The presence claim this connection made, if it made one.
    presence_token: Option<String>,
    /// The device's goodbye before a sleep, when it said one.
    announced_sleep: Option<roomler_ai_remote_control::models::SleepView>,
}

/// The teardown of a registered connection, written once: the holders
/// release, the Hub entry goes (only while it is this connection's), the
/// writer writes what is queued, and while the removal was ours the row's
/// Offline, the presence release and the offline event follow. Then the
/// disconnect line says how the socket ended.
async fn teardown(t: Teardown<'_>, end: SocketEnd) {
    let Teardown {
        state,
        agent_id,
        tenant_id,
        machine_name,
        conn_id,
        actx,
        lifecycles,
        registered_tx,
        sender,
        mut writer,
        pump,
        presence_token,
        announced_sleep,
    } = t;
    let agent_hex = agent_id.to_hex();
    // Teardown: unregister + mark offline. rc.53: thread `registered_tx`
    // into unregister_agent so a displaced-handler late unregister
    // doesn't evict the newer connection's registry entry
    // (critique #4 race fix). Pump task exits when the Hub drops its
    // sender (during unregister_agent), so we don't need to abort it
    // explicitly — but the `pump.abort()` is kept as a belt-and-
    // suspenders for the case where the tx-identity check skipped
    // the removal and the pump is still wired to the live channel.
    // #4675 — then, unless the writer's own end ended the loop, the writer
    // writes what is queued, within 1 s, then ends; a device that does not
    // read is cut at the bound.
    // FR-69 P5c — the holders release first, BEFORE the Hub unregistration
    // and regardless of who owns the slot: `network` tears down the tunnel
    // sessions this connection originated (P3b-2 — they live on its peers)
    // and terminates every session targeting the agent (P7 flap resilience:
    // a reconnected instance rejects every forward on them forever).
    for (_, lc) in lifecycles {
        lc.closing(actx).await;
    }

    // Phase A-1 — the Mongo Offline write + presence release are GATED on
    // the hub removal being OURS: a displaced handler's late teardown must
    // not clobber the displacing connection's Online status or its fresh
    // presence claim (the status-race twin of the rc.53 registry fix).
    // #4685 — a refused registration took its own entry out before this, so
    // its removal here is never ours.
    let removal_was_ours = state.rc_hub.unregister_agent(agent_id, Some(registered_tx));
    if let Some(pump) = &pump {
        pump.abort();
    }
    if !matches!(end, SocketEnd::Writer(_)) {
        // The pump's clone and the loop's `sender` are the queue's only
        // senders, so dropping both closes the queue. The writer then writes
        // what is queued and ends with `QueueClosed`. A new holder of a sender
        // must drop before this point, or every teardown waits its full second.
        if let Some(pump) = pump {
            let _ = pump.await;
        }
        close_queue(sender, &end);
        if tokio::time::timeout(WRITER_ENDS_WITHIN, &mut writer)
            .await
            .is_err()
        {
            writer.abort();
        }
    }
    // FR-69 P5c — the holders learn whether this removal was ours: `network`
    // runs the overlay leave only then (rc.307 B — a displaced connection's
    // late teardown must not mark the overlay row Offline AFTER the replacing
    // connection's re-join set it Online; the fleet gate right below is the
    // same pattern for the Mongo status and the presence claim).
    for (_, lc) in lifecycles {
        lc.closed(actx, removal_was_ours).await;
    }
    if removal_was_ours {
        // #2552 — and only while the row still names THIS connection. The
        // hub hears of a displacing connection only after its hello's
        // `Online` write, so the gate above can answer "ours" between that
        // write and the new registration; a newer hello's `conn_id` makes
        // this write match nothing, in whichever order the two land.
        match state.agents.mark_offline_if_conn(agent_id, conn_id).await {
            Ok(true) => {}
            Ok(false) => {
                debug!(%agent_id, "agent offline write skipped: a newer hello, or a refused row")
            }
            Err(e) => warn!(%agent_id, %e, "agent mark_offline_if_conn failed"),
        }
        // P4 — offline event, SUPPRESSED when a newer registration owns the
        // directory record (a re-homed agent's late teardown on the old pod:
        // the device is alive on another pod, and its ledger stays "online").
        let mut foreign_claim = false;
        if let (Some(redis), Some(token)) = (&state.redis_pubsub, &presence_token) {
            match redis.agent_presence_del_if_owned(&agent_hex, token).await {
                Ok(true) => {}
                Ok(false) => {
                    foreign_claim = redis
                        .agent_presence_exists(&agent_hex)
                        .await
                        .unwrap_or(false);
                }
                Err(e) => {
                    debug!(%agent_id, %e, "agent presence release failed");
                }
            }
            // Drop OUR token from the sweep registry (identity-gated: a
            // displacing registration's newer token must survive).
            state
                .agent_presence_tokens
                .remove_if(&agent_id, |_, stored| stored == token);
        }
        if !foreign_claim {
            // FR-55 P4 — with the reason, when the device gave one.
            crate::presence::note_transition_with(
                state,
                tenant_id,
                agent_id,
                machine_name,
                crate::presence::OFFLINE,
                announced_sleep,
            )
            .await;
        }
    } else {
        debug!(%agent_id, "teardown skipped Offline+presence (this connection did not hold the hub entry)");
    }
    // #3517 — how the socket ended (`socket_end`). A field that does not
    // apply to this end is left off the line.
    info!(
        %agent_id,
        cause = %end.cause(),
        code = end.code(),
        reason = end.reason(),
        kind = end.kind().map(tracing::field::display),
        error = end.error(),
        elapsed_s = end.elapsed_s(),
        by = end.by().map(tracing::field::display),
        "remote-control agent WS disconnected"
    );
}

/// Fleet RPC — a device asked to run a command on another device
/// (`roomler exec`, whose CLI has no user credentials of its own and so goes
/// through the daemon's already-authenticated agent WS).
///
/// Two things make this leg safe beyond the four normal gates:
///
/// * The acting principal is the ORIGINATING device's `owner_user_id`, never
///   anything taken off the wire — so `EXEC_DEVICE` is still evaluated against
///   a real person.
/// * `ExecPolicy::can_originate` must be set on the origin device (checked in
///   [`crate::agent_exec::authorize`]). Without it, one compromised laptop
///   would inherit its owner's exec rights across the whole fleet.
///
/// Cross-tenant is impossible by construction: the target is resolved WITHIN
/// `tenant_id`, which is this socket's own enrollment.
#[allow(clippy::too_many_arguments)]
async fn handle_agent_exec_request(
    state: &FleetState,
    tenant_id: bson::oid::ObjectId,
    origin_agent_id: bson::oid::ObjectId,
    request_id: String,
    target: String,
    shell: String,
    command: String,
    timeout_ms: u64,
    reply_tx: roomler_ai_remote_control::session::ClientTx,
) {
    use roomler_ai_remote_control::models::ExecOutcome;

    let reply = |outcome: ExecOutcome| ServerMsg::RpcExecResponse {
        request_id: request_id.clone(),
        exit_code: outcome.exit_code,
        stdout: outcome.stdout,
        stderr: outcome.stderr,
        truncated: outcome.truncated,
        duration_ms: outcome.duration_ms,
        error: outcome.error,
    };
    let fail = |msg: String| {
        reply(ExecOutcome {
            error: Some(msg),
            ..Default::default()
        })
    };

    // Resolve the origin's owner — the person whose permissions this runs
    // under. A device whose row vanished mid-flight has no principal, so it
    // gets nothing — and LIVE means a removed device counts as vanished.
    let origin = match state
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

    // Target by hex id, else by device name — an operator types `winhost-a`,
    // not an ObjectId.
    let agent = match resolve_exec_target(state, tenant_id, &target).await {
        Some(a) => a,
        None => {
            let _ = reply_tx.try_send(fail(format!("no device named {target:?} in this org")));
            return;
        }
    };

    // "<person> (via <device>)" — the consent prompt on the target names both
    // the human accountable for the command and the box it came from.
    let who = state
        .users
        .base
        .find_by_id(origin.owner_user_id)
        .await
        .map(|u| u.display_name)
        .unwrap_or_else(|_| origin.owner_user_id.to_hex());
    let caller = crate::agent_exec::Caller {
        user_id: origin.owner_user_id,
        display: format!("{who} (via {})", origin.name),
        origin_agent_id: Some(origin_agent_id),
        source: "cli",
    };
    let body = crate::agent_exec::ExecRequestBody {
        shell,
        command,
        timeout_ms,
        max_output_bytes: 0,
        cwd: None,
    };
    let res = crate::agent_exec::dispatch(state, tenant_id, &agent, &caller, &body).await;
    if reply_tx.try_send(reply(res.outcome)).is_err() {
        warn!(%origin_agent_id, %request_id, "rc:rpc.response undeliverable — origin WS gone");
    }
}

/// Persist a device's [`ClientMsg::ConfigStatus`] onto its agent row.
///
/// Last-report-wins rather than a collection: unlike `ssh_activity` there is
/// no history worth keeping here — an operator asks "did this land?", which is
/// a question about the CURRENT desired revision. The trail of who asked for
/// what already exists in `config_audit`, on the authoritative side.
///
/// ⚠️ `reported_at` is stamped HERE, not taken off the wire. A device's clock
/// is not a fact the control plane should inherit — a skewed host would
/// otherwise be able to make its report look newer (or older) than it is.
#[allow(clippy::too_many_arguments)]
async fn record_config_report(
    state: &FleetState,
    tenant_id: ObjectId,
    agent_id: ObjectId,
    revision: u64,
    outcome: roomler_ai_remote_control::models::ConfigOutcome,
    live: Vec<String>,
    needs_restart: Vec<String>,
    detail: Option<String>,
) {
    use roomler_ai_remote_control::models::ConfigReport;

    // Re-clamped on receipt: a bound that exists only on the reporting side is
    // not a bound, since the reporting side is the untrusted one.
    let detail = detail.map(|mut d| {
        if d.chars().count() > ConfigReport::MAX_DETAIL {
            d = d.chars().take(ConfigReport::MAX_DETAIL).collect();
            d.push('…');
        }
        d
    });
    let report = ConfigReport {
        revision,
        outcome,
        live,
        needs_restart,
        detail,
        reported_at: bson::DateTime::now(),
    };
    if let Err(e) = state
        .agents
        .record_config_report(tenant_id, agent_id, &report)
        .await
    {
        warn!(%agent_id, %e, "config report write failed");
    }
}

/// Resolve an exec target within one org: hex agent id first, then an
/// exact-then-case-insensitive device name.
pub async fn resolve_exec_target(
    state: &FleetState,
    tenant_id: bson::oid::ObjectId,
    target: &str,
) -> Option<roomler_ai_remote_control::models::Agent> {
    // LIVE, like the by-name arm below, which searches the live listing: an
    // id must not reach a device a name cannot (#1821).
    if let Ok(oid) = bson::oid::ObjectId::parse_str(target)
        && let Ok(a) = state.agents.find_live_in_tenant(tenant_id, oid).await
    {
        return Some(a);
    }
    let page = state
        .agents
        .list_for_tenant(
            tenant_id,
            &roomler_ai_services::dao::base::PaginationParams {
                page: 1,
                per_page: 500,
                before: None,
            },
        )
        .await
        .ok()?;
    page.items
        .iter()
        .find(|a| a.name == target)
        .or_else(|| {
            page.items
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(target))
        })
        .cloned()
}

/// The agent's measured regions ordered by RTT (nearest first) — the
/// load-aware fallback ladder handed to the Hub alongside `relay_home`.
pub fn prefs_from_rtt(results: &[RelayRegionRtt]) -> Vec<String> {
    let mut measured: Vec<(u32, &str)> = results
        .iter()
        .filter_map(|r| r.rtt_ms.map(|ms| (ms, r.region.as_str())))
        .collect();
    measured.sort_unstable();
    measured.into_iter().map(|(_, r)| r.to_string()).collect()
}

/// FR-155 P1c — what the registration's read of the row says about the
/// connection's generation ([`handle_agent_socket`]).
enum RegistrationGeneration {
    /// Admitted as before: the row is at the connection's generation, or is
    /// removed or quarantined (left to the removal's own paths), or the read
    /// failed (the upgrade's check stands, and the pod's check,
    /// `crate::generation_check`, ends an entry below its row's generation).
    Admit,
    /// No row: refused, as the upgrade refuses it.
    RowGone,
    /// A live row of another generation: refused, as the upgrade refuses it,
    /// with FR-103's reason.
    Other { reason: &'static str, row_gen: u32 },
}

/// FR-155 P1c — the upgrade's generation check, run again at the
/// registration on the row as the primary holds it: `refusal_reason` first,
/// so a removed or quarantined row is the removal's to answer, then
/// `generation_refusal`. `NotFound` only is a row gone; any other error
/// admits, as the upgrade's read does.
async fn registration_generation(
    state: &FleetState,
    tenant_id: ObjectId,
    agent_id: ObjectId,
    generation: u32,
) -> RegistrationGeneration {
    let row = match state
        .agents
        .find_any_in_tenant_on_the_primary(tenant_id, agent_id)
        .await
    {
        Ok(row) => row,
        Err(roomler_ai_services::dao::base::DaoError::NotFound) => {
            return RegistrationGeneration::RowGone;
        }
        Err(e) => {
            warn!(
                %agent_id, %e,
                "agent row unreadable at the registration: admitted under the upgrade's check"
            );
            return RegistrationGeneration::Admit;
        }
    };
    if crate::auth_agent::refusal_reason(&row).is_some() {
        return RegistrationGeneration::Admit;
    }
    match crate::auth_agent::generation_refusal(
        generation,
        row.token_gen,
        crate::auth_agent::generation_from_rotation(&row),
        state.settings.rc.token_generation_check,
    ) {
        Some(reason) => RegistrationGeneration::Other {
            reason,
            row_gen: row.token_gen,
        },
        None => RegistrationGeneration::Admit,
    }
}

/// #4685 — what the registration's read of the device's row, after its
/// admit, decides ([`handle_agent_socket`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowVerdict {
    /// The row is one the upgrade admits, or the read failed.
    Admit,
    /// The row is removed or quarantined (`refusal_reason`'s words), or it is
    /// gone: the connection is answered with the typed goodbye.
    Refuse(&'static str),
}

/// #4685 — the verdict on the registration's read, from the read's result
/// alone: `Ok` carries the row as `refusal_reason` judges it (`Some` refuses).
/// A row it refuses and a row that is gone refuse; a row it admits admits,
/// and so does a read that failed, as the rotation's read does, so a database
/// error never reads as a removed row.
fn row_verdict(read: DaoResult<Option<&'static str>>) -> RowVerdict {
    match read {
        Ok(None) => RowVerdict::Admit,
        Ok(Some(reason)) => RowVerdict::Refuse(reason),
        Err(DaoError::NotFound) => RowVerdict::Refuse("no such device"),
        Err(_) => RowVerdict::Admit,
    }
}

/// #4685 — the registration's read of the device's row, on the primary,
/// after its admit, and its verdict ([`row_verdict`]).
async fn registration_row(
    state: &FleetState,
    tenant_id: ObjectId,
    agent_id: ObjectId,
) -> RowVerdict {
    let read = state
        .agents
        .find_any_in_tenant_on_the_primary(tenant_id, agent_id)
        .await;
    if let Err(e) = &read
        && !matches!(e, DaoError::NotFound)
    {
        warn!(
            %agent_id, %e, at = "registration",
            "agent row unreadable after the admit: admitted, as the rotation's read does"
        );
    }
    row_verdict(read.map(|row| crate::auth_agent::refusal_reason(&row)))
}

/// The typed goodbye a device whose row the server refuses is answered with,
/// at the upgrade and at the registration (#4685): `rc:goodbye AgentDeleted`,
/// which its daemon stops on (exit 7).
pub(crate) fn refused_goodbye() -> ServerMsg {
    ServerMsg::Goodbye {
        reason: roomler_ai_remote_control::signaling::AgentCloseReason::AgentDeleted,
        message: "This device's server-side row was deleted (or quarantined). \
              Re-enrol with a fresh enrollment token from the admin UI to \
              revive (soft-deleted rows rehydrate by (tenant_id, machine_id))."
            .into(),
    }
}

/// The close frame that follows [`refused_goodbye`].
const REFUSED_CLOSE_CODE: u16 = 4003;
const REFUSED_CLOSE_REASON: &str = "agent_deleted";

/// [`refused_goodbye`] as its text frame. A goodbye that does not serialise
/// is left out, with a WARN, and the close frame still goes.
fn refused_goodbye_text() -> Option<Message> {
    match serde_json::to_string(&refused_goodbye()) {
        Ok(json) => Some(Message::Text(json.into())),
        Err(e) => {
            warn!(%e, "failed to serialise Goodbye payload; closing without it");
            None
        }
    }
}

fn refused_close() -> Message {
    Message::Close(Some(axum::extract::ws::CloseFrame {
        code: REFUSED_CLOSE_CODE,
        reason: REFUSED_CLOSE_REASON.into(),
    }))
}

/// #4685 — a refused registration's answer, on its writer's queue: the typed
/// goodbye, then the close frame. The queue is empty, so both are taken, and
/// the writer sends them in that order; the teardown gives it
/// [`WRITER_ENDS_WITHIN`].
fn queue_refusal(sender: &WsSender) {
    if let Some(text) = refused_goodbye_text() {
        let _ = sender.send(text);
    }
    let _ = sender.send(refused_close());
}

/// #4685 — [`queue_refusal`]'s two frames written straight onto the socket's
/// write half, for a refusal before any writer runs (the rotation's read of
/// a row that is gone, before the admit): both within
/// [`WRITER_ENDS_WITHIN`], and the socket is dropped after.
async fn write_refusal<S>(mut sink: S)
where
    S: futures::Sink<Message> + Unpin,
{
    let frames = async {
        if let Some(text) = refused_goodbye_text()
            && sink.send(text).await.is_err()
        {
            return;
        }
        let _ = sink.send(refused_close()).await;
    };
    if tokio::time::timeout(WRITER_ENDS_WITHIN, frames)
        .await
        .is_err()
    {
        debug!("refusal frames did not go out within their bound; dropping the socket");
    }
}

/// Parse the next inbound WS text frame as [`ClientMsg`]. Skips non-text frames.
/// #3517 — a socket that ends first says how, as the read loop's ends do.
async fn read_next_rc(
    socket_rx: &mut futures::stream::SplitStream<WebSocket>,
) -> Result<ClientMsg, SocketEnd> {
    while let Some(msg) = socket_rx.next().await {
        match msg {
            Ok(Message::Text(text)) => {
                if let Ok(parsed) = serde_json::from_str::<ClientMsg>(&text) {
                    return Ok(parsed);
                }
            }
            Ok(Message::Close(frame)) => return Err(SocketEnd::of_close(frame)),
            Err(e) => return Err(SocketEnd::of_error(&e)),
            _ => continue,
        }
    }
    Err(SocketEnd::StreamEnd)
}

/// #4675 — the base of how long one write to a device's control socket may
/// take: 30 s, as on a user socket (`USER_SOCKET_SEND_DEADLINE`) and a tunnel
/// client's (`TUNNEL_SEND_DEADLINE`). Each write also gets the time its bytes
/// take at [`AGENT_SOCKET_SEND_FLOOR`]. A write that has not completed by then
/// ends the socket as a lost link, and the device dials again.
pub(crate) const AGENT_SOCKET_SEND_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(30);

/// #4675 — the rate each write to a device's control socket is given for its
/// bytes, on top of [`AGENT_SOCKET_SEND_DEADLINE`]: 32 KiB/s, about
/// 256 kbit/s. Most frames here are a few KB, which adds well under a second.
/// The largest is the overlay netmap a device gets at each join, which grows
/// with its organisation, at about 0.3 to 0.75 KB a peer: 7.5 MB for 10,000
/// peers, which gets 30 s + 229 s. A relayed message, such as an SDP offer,
/// is at most the 8 MiB a socket takes in one message (`MAX_WS_MESSAGE_BYTES`),
/// which gets 30 s + 256 s. A link that carries 256 kbit/s completes each.
pub(crate) const AGENT_SOCKET_SEND_FLOOR: NonZeroU32 = NonZeroU32::new(32 * 1024).unwrap();

/// The send deadline the agent socket runs: [`AGENT_SOCKET_SEND_DEADLINE`],
/// or a test's (`rc.agent_socket_send_deadline`, which no deployment can
/// set), plus each write's bytes at [`AGENT_SOCKET_SEND_FLOOR`].
pub(crate) fn send_deadline(rc: &roomler_ai_config::RcSettings) -> SendDeadline {
    SendDeadline::scaled(
        rc.agent_socket_send_deadline
            .unwrap_or(AGENT_SOCKET_SEND_DEADLINE),
        AGENT_SOCKET_SEND_FLOOR,
    )
}

/// #4675 — the agent socket's pump: each of the Hub's messages to the device
/// goes on the socket's queue, serialised, and the socket's writer sends it.
/// A message that does not serialise is skipped, with a WARN. A full queue
/// drops the message, as the Hub's channel to a device does, and the socket
/// stays: a WARN says how many were dropped, once a second at most. The pump
/// ends with the Hub's sender, or once the socket takes nothing more.
pub async fn pump_server_messages(
    mut rx: mpsc::Receiver<ServerMsg>,
    sender: WsSender,
    agent_id: ObjectId,
) {
    let mut drops = Drops::default();
    loop {
        let due = drops.due();
        let msg = tokio::select! {
            msg = rx.recv() => msg,
            // The drops no WARN has said yet, once their second is up.
            () = tokio::time::sleep_until(due.unwrap_or_else(tokio::time::Instant::now)),
                if due.is_some() =>
            {
                say_drops(agent_id, drops.say(tokio::time::Instant::now()));
                continue;
            }
        };
        let Some(msg) = msg else { break };
        let json = match serde_json::to_string(&msg) {
            Ok(s) => s,
            Err(e) => {
                warn!(%e, "serializing ServerMsg failed");
                continue;
            }
        };
        match sender.send(Message::text(json)) {
            Queued::Yes => {}
            Queued::Dropped => {
                say_drops(agent_id, drops.dropped(tokio::time::Instant::now()));
            }
            Queued::Full | Queued::Ended => break,
        }
    }
}

/// #4675 — how often, at most, the pump says how many messages the socket's
/// queue dropped.
const DROPS_SAID_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// #4675 — the messages a socket's queue dropped that no WARN has said yet,
/// and when the last WARN was written: one each [`DROPS_SAID_EVERY`] at most.
#[derive(Debug, Default)]
struct Drops {
    unsaid: u64,
    said_at: Option<tokio::time::Instant>,
}

impl Drops {
    /// One more message dropped, at `now`: the count to say now, if a WARN
    /// is due.
    fn dropped(&mut self, now: tokio::time::Instant) -> Option<u64> {
        self.unsaid += 1;
        self.say(now)
    }

    /// The count no WARN has said yet, if there is one and a WARN is due at
    /// `now`. It starts again from zero.
    fn say(&mut self, now: tokio::time::Instant) -> Option<u64> {
        if self.unsaid == 0 || self.said_at.is_some_and(|at| now < at + DROPS_SAID_EVERY) {
            return None;
        }
        self.said_at = Some(now);
        Some(std::mem::take(&mut self.unsaid))
    }

    /// When a WARN is next due for the drops no WARN has said yet, if any.
    fn due(&self) -> Option<tokio::time::Instant> {
        if self.unsaid == 0 {
            return None;
        }
        self.said_at.map(|at| at + DROPS_SAID_EVERY)
    }
}

/// The pump's WARN for `dropped` messages, when one is due.
fn say_drops(agent_id: ObjectId, dropped: Option<u64>) {
    if let Some(dropped) = dropped {
        warn!(%agent_id, dropped, "agent WS queue full: messages dropped");
    }
}

/// FR-92 — does this agent parse the org's keep-busy policy? Equality on
/// `AgentCaps.input`, never a prefix match.
fn advertises_keep_busy(caps: &roomler_ai_remote_control::models::AgentCaps) -> bool {
    caps.input.iter().any(|w| w == "keep-busy")
}

/// FR-92 — read the org's keep-busy deny and hand it to this connection.
/// A failed read sends nothing: the device keeps the value it persisted,
/// which is the conservative outcome for a deny and an allow alike.
async fn push_keep_busy_policy_on_connect(
    state: &FleetState,
    tenant_id: ObjectId,
    agent_id: ObjectId,
    tx: &mpsc::Sender<ServerMsg>,
) {
    match state.tenants.base.find_by_id(tenant_id).await {
        Ok(t) => {
            let denied = t.settings.keep_busy_denied;
            if tx.try_send(ServerMsg::KeepBusyPolicy { denied }).is_err() {
                debug!(%agent_id, "keep-busy: policy not queued (connection closing)");
            }
        }
        Err(e) => {
            warn!(%agent_id, %e, "keep-busy: tenant read failed — org policy not pushed");
        }
    }
}

/// The persisted `sys` sub-document of a machine sample.
///
/// Hand-built rather than `bson::to_document(&s)` because the shape is NOT
/// the wire shape: the carrier tallies nest under `transports` to match the
/// rollup pipelines' `$sys.transports.*` paths, and `srflx_count` comes from
/// outside the struct.
///
/// The cost of that choice is real and was paid once: a new `AgentSysStats`
/// field is parsed off the wire and then **silently dropped** unless it is
/// also listed here. Wave 3's four volume counters shipped in rc.324, every
/// agent reported them, and every value went in the bin — the traffic chart
/// read "no telemetry" fleet-wide for days, which is indistinguishable from
/// a fleet that simply hasn't updated. `sys_doc_carries_every_counter` below
/// is the guard; extend it when you extend the struct.
fn machine_sys_doc(s: &AgentSysStats, srflx_count: Option<u8>) -> bson::Document {
    bson::doc! {
        "rss_mb": s.rss_mb as i32,
        "cpu_pct": f64::from(s.cpu_pct),
        "net_rx_bytes": s.net_rx_bytes as i64,
        "net_tx_bytes": s.net_tx_bytes as i64,
        "transports": {
            "direct": s.direct as i32,
            "relay": s.relay as i32,
            "derp": s.derp as i32,
        },
        "peer_rtt_ms": s.peer_rtt_ms.map(i64::from),
        // Wave 3 — mesh + tunnel volume.
        "overlay_rx_bytes": s.overlay_rx_bytes as i64,
        "overlay_tx_bytes": s.overlay_tx_bytes as i64,
        "tunnel_rx_bytes": s.tunnel_rx_bytes as i64,
        "tunnel_tx_bytes": s.tunnel_tx_bytes as i64,
        // NAT-traversal coverage. A node reporting 0 cannot hole-punch and
        // reads as UDP-blocked to every peer, so all its pairs degrade to
        // relay/DERP. Counting these across the fleet is the one number that
        // would have surfaced the 2026-08-06 coturn TTL=1 outage on day one
        // instead of after the whole mesh had silently fallen to DERP.
        // `null` = a pre-feature agent, which must stay distinct from a real 0.
        "srflx_count": srflx_count.map(i64::from),
    }
}

/// One mesh edge as persisted into `stats_mesh`. Same hand-built-doc
/// contract as [`machine_sys_doc`] and the same trap: a new `PeerLink`
/// field vanishes silently unless it is listed here.
/// `mesh_link_doc_carries_every_field` below is the guard.
fn mesh_link_doc(l: &roomler_ai_remote_control::signaling::PeerLink) -> bson::Document {
    bson::doc! {
        "node": &l.node,
        "carrier": &l.carrier,
        "rtt_ms": l.rtt_ms.map(i64::from),
        "stalled": l.stalled,
        // Wave 3 per-edge volume.
        "tx": l.tx as i64,
        "rx": l.rx as i64,
        // Wave 4 relay flavour ("turn/udp" / "derp/tcp"); Null on a
        // direct edge or a pre-wave-4 agent.
        "relay": l.relay.clone(),
    }
}

/// The `/ws?role=agent` upgrade (FR-69 P7b, from the host): verify the agent
/// JWT, the affinity key and the row, say why on refusal, then run the loop.
/// The host keeps the `/ws` route and the role gate and hands the token here.
pub async fn ws_upgrade_agent(
    state: FleetState,
    token: String,
    tid: Option<String>,
    ws: WebSocketUpgrade,
) -> Response {
    let claims = match state.auth.verify_agent_token(&token) {
        Ok(c) => c,
        Err(_) => {
            return Response::builder()
                .status(401)
                .body("Unauthorized (device)".into())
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

    let agent_id = match ObjectId::parse_str(&claims.sub) {
        Ok(id) => id,
        Err(_) => {
            return Response::builder()
                .status(400)
                .body("Invalid device ID".into())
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

    // Verify the agent still exists and isn't quarantined/deleted before we
    // pump any signalling. One Mongo read per connect is cheap and gives us a
    // clean revocation story without needing a token blacklist.
    //
    // FR-103 — read BEFORE the upgrade, so a token minted before the device
    // was removed (`generation_refusal`) is answered with the same plain 401
    // as an expired one, which the daemon already treats as "auth rejected".
    // Only a LIVE row is judged here: a deleted or quarantined one still
    // upgrades and hears its typed goodbye below, and a failed read falls
    // through to the same read inside the upgrade, as before. So this can
    // only ADD a refusal, never lose one.
    //
    // #2463 — and NO row at all is refused here too, with the same plain 401
    // `auth_agent` gives the HTTP routes for it ("no such device"). FR-51
    // hard-deletes a reaped ephemeral row, so `NotFound` is Mongo's
    // authoritative answer, not a wobble. Before this, the read inside the
    // upgrade failed the same way and dropped the socket with no frame: the
    // daemon read a network fault and reconnected every minute, forever,
    // never hearing that its credential is dead. On 401 it recovers its token
    // once, then waits out its auth ladder (up to an hour) and raises the
    // re-enrollment sentinel. ⚠️ `NotFound` ONLY: any other error (a Mongo
    // blip) still falls through, never reads as "gone".
    let pre_read = match state.agents.find_any_in_tenant(tenant_id, agent_id).await {
        Ok(row) => Some(row),
        Err(roomler_ai_services::dao::base::DaoError::NotFound) => {
            info!(%agent_id, %tenant_id, "refusing agent WS: row gone (a reaped ephemeral device?)");
            return Response::builder()
                .status(401)
                .body("Unauthorized (device)".into())
                .unwrap();
        }
        Err(_) => None,
    };
    if let Some(row) = &pre_read
        && crate::auth_agent::refusal_reason(row).is_none()
        && let Some(reason) = crate::auth_agent::generation_refusal(
            claims.generation,
            row.token_gen,
            crate::auth_agent::generation_from_rotation(row),
            state.settings.rc.token_generation_check,
        )
    {
        info!(%agent_id, reason, row_gen = row.token_gen, "refusing agent WS: token of another generation");
        return Response::builder()
            .status(401)
            .body("Unauthorized (device)".into())
            .unwrap();
    }
    let token_exp = claims.exp;
    // FR-155 P1b — what the hub keeps for the rotation's sweep and floor.
    let generation = claims.generation;
    // FR-162 — counted from here to the end of the socket's task, and waiting
    // until its hello is read. Taken after every refusal that answers
    // before the upgrade, so a credential turned away there takes no place
    // in the table; a device refused after it holds its place until its
    // goodbye is written. An upgrade that never completes drops the permit
    // with the closure below.
    let permit = state.core.socket_budget.admit(
        roomler_core::ws::budget::Role::Device,
        agent_id,
        roomler_core::ws::budget::Policy::waiting_at_most(
            state.settings.ws.device_waiting_at_most(),
        ),
    );

    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            // ANY, not live (#1821): the tombstone is what this read is FOR.
            // A removed device must reach the `refusal_reason` arm below and
            // get the typed `rc:goodbye AgentDeleted` it exits 7 on; a bare
            // `NotFound` here drops the socket with no frame, and the daemon
            // reads that as a network fault and reconnects forever. (#2463: a
            // row already gone is refused with 401 before the upgrade; this
            // read meets `NotFound` only when the row went in between.)
            let agent = match pre_read {
                Some(a) => a,
                None => match state.agents.find_any_in_tenant(tenant_id, agent_id).await {
                    Ok(a) => a,
                    Err(e) => {
                        warn!(%agent_id, %e, "agent lookup failed on WS connect");
                        return;
                    }
                },
            };
            // One definition of "this agent may still act", shared with the
            // HTTP ingest routes' `AuthAgent` extractor. This path is the
            // original; the extractor exists because two HTTP routes had
            // silently never grown the equivalent.
            if let Some(reason) = crate::auth_agent::refusal_reason(&agent) {
                // rc.53: push a `ServerMsg::Goodbye { reason: AgentDeleted }`
                // text frame + a Close frame BEFORE dropping the socket so
                // the agent can log a useful "your row was deleted, re-enrol"
                // line instead of an opaque `ws read` (the failure mode
                // WINHOST-B wedged on for hours pre-rc.53). The agent's
                // `handle_server_msg::ServerMsg::Goodbye` arm decides this is
                // fatal + exits with `AGENT_DELETED_EXIT_CODE = 7`, which
                // the SCM supervisor's rc.53 code-7 fast-alarm fires on the
                // FIRST exit.
                info!(%agent_id, reason, "refusing WS with rc:goodbye");
                send_goodbye_and_close(
                    socket,
                    &refused_goodbye(),
                    REFUSED_CLOSE_CODE,
                    REFUSED_CLOSE_REASON,
                )
                .await;
                return;
            }
            // FR-103 — what the device list shows as "the credential expires".
            // Best-effort, like the hello write: a failure loses a date, never
            // the connection. FR-162 P1 — a socket the budget ended does not
            // wait for it: its own task, below, hears that end at once and
            // closes it.
            stamp_unless_budget_ended(&state, agent_id, token_exp, permit.as_ref()).await;
            // FR-69 P5c — the socket is the fleet module's; the host keeps
            // the upgrade and the role gate (D7), the module runs the loop.
            handle_agent_socket(
                state.clone(),
                socket,
                agent_id,
                tenant_id,
                agent.owner_user_id,
                tid,
                generation,
                permit,
            )
            .await;
        })
}

/// FR-22 P5a — how long a control socket has to say its hello.
///
/// A device says it right after the upgrade. Before it, it closes only the
/// sessions whose deadline has passed, 5 s each at the most, and its own
/// watchdog calls a setup of 90 s a stall. So this ends no socket a working
/// device is still setting up. What it ends is a socket nothing will speak
/// on, and since P5a a network change can leave one: a hand-over probe whose
/// path went away before its close frame was read. Its end is the warning
/// before a hello, with `cause=no_hello` (`SocketEnd::NoHello`).
pub(crate) const HELLO_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// A control socket's first message, within `wait`. The time is the whole
/// wait's: frames that are no hello do not start it again.
async fn read_hello(
    socket_rx: &mut futures::stream::SplitStream<WebSocket>,
    wait: std::time::Duration,
) -> Result<ClientMsg, SocketEnd> {
    match tokio::time::timeout(wait, read_next_rc(socket_rx)).await {
        Ok(read) => read,
        Err(_) => Err(SocketEnd::NoHello {
            waited_s: wait.as_secs(),
        }),
    }
}

/// #4676 — how often, at most, a connection's read loop writes its WARN for
/// the results the Hub left for their target ([`ExecDelivery::NotTheTarget`]).
const NOT_THE_TARGET_SAID_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// #4676 — what a connection's read loop writes for each `rc:rpc.result` it
/// hands the Hub: nothing for one that resolved its caller, a DEBUG for an
/// unknown request (its caller already gave up), and a WARN for one that did
/// not come from its request's target, one each [`NOT_THE_TARGET_SAID_EVERY`]
/// at most, with the count since the last, as the pump says its drops
/// ([`Drops`]). The loop has no timer arm for it, so the ones a WARN did not
/// say are said with the next. At the end of the file so no anchor above
/// moves.
#[derive(Debug, Default)]
struct ResultLines {
    /// The results left for their target that no WARN has said yet.
    unsaid: u64,
    /// When the last WARN was written.
    said_at: Option<tokio::time::Instant>,
}

impl ResultLines {
    /// What the Hub did with one result from this connection's device.
    fn say(&mut self, agent_id: ObjectId, request_id: &str, delivery: ExecDelivery) {
        match delivery {
            ExecDelivery::Resolved => {}
            ExecDelivery::Unknown => debug!(
                %agent_id, %request_id,
                "rc:rpc.result for an unknown request — caller gave up"
            ),
            ExecDelivery::NotTheTarget => {
                if let Some(results) = self.not_the_target(tokio::time::Instant::now()) {
                    warn!(
                        %agent_id, %request_id, results,
                        "rc:rpc.result not from its request's target — the command waits for its target"
                    );
                }
            }
        }
    }

    /// One more result left for its target, at `now`: the count to say now,
    /// if a WARN is due.
    fn not_the_target(&mut self, now: tokio::time::Instant) -> Option<u64> {
        self.unsaid += 1;
        if self
            .said_at
            .is_some_and(|at| now < at + NOT_THE_TARGET_SAID_EVERY)
        {
            return None;
        }
        self.said_at = Some(now);
        Some(std::mem::take(&mut self.unsaid))
    }
}

/// #4704 — the teardown's last frame on the writer's queue, then the queue
/// closes: a connection that a pod's round ended for its quarantined row
/// closes with the upgrade's close frame (4003 `agent_deleted`), behind the
/// upgrade's goodbye the round queued. Any other end closes the queue with
/// nothing more. Matched by the variant, never by a label. At the end of the
/// file so no anchor above moves.
fn close_queue(sender: WsSender, end: &SocketEnd) {
    if matches!(
        end,
        SocketEnd::Cancelled(Some(crate::hub::CancelReason::Quarantined))
    ) {
        let _ = sender.send(refused_close());
    }
}

/// FR-162 P1 — a control socket's hello ([`read_hello`]), unless the socket
/// budget ends the socket first: its device holds more sockets that have said
/// no hello than its number, and this one is the oldest of them. Such a
/// socket is an attempt its daemon gave up when it dialed again.
///
/// A socket whose hello is read has work to carry from there, and the budget
/// never ends it after. `Permit::working` decides which of the two came
/// first, under the table's lock, so a socket the budget ended registers
/// nothing, whatever it had sent. The hello is looked for first, so a hello
/// that is there to read when the end is heard is read, and `working` counts
/// that socket (`ended_then_worked`): a hello had reached a socket the budget
/// ended. A first frame that is no hello changes nothing for a socket the
/// budget ended: it ends as the budget's, with the budget's line.
///
/// A socket the budget ended is dropped, and nothing is written to it. A
/// daemon that still holds such a socket reads a dropped connection, which
/// every version counts as a failed attempt and answers by its reconnect
/// ladder. A close frame is no failed attempt to a daemon: it reads one as a
/// clean end and dials again at once, so a device whose sockets a pod is
/// ending would dial that pod without a pause.
///
/// `None`: the budget is off, and this is `read_hello`. At the end of the
/// file so no anchor above moves.
async fn hello_under_budget(
    socket_rx: &mut futures::stream::SplitStream<WebSocket>,
    wait: std::time::Duration,
    permit: Option<&roomler_core::ws::budget::Permit>,
) -> Result<ClientMsg, SocketEnd> {
    let Some(permit) = permit else {
        return read_hello(socket_rx, wait).await;
    };
    let first = tokio::select! {
        biased;
        read = read_hello(socket_rx, wait) => read?,
        () = permit.ended() => return Err(SocketEnd::Budget),
    };
    let ended = match first {
        ClientMsg::AgentHello { .. } => !permit.working(),
        _ => permit.is_ended(),
    };
    if ended {
        return Err(SocketEnd::Budget);
    }
    Ok(first)
}

/// FR-162 P1 — `work`, unless the socket budget ended this socket, or ends it
/// while `work` is out.
///
/// The upgrade's task waits on the database before its socket's own task
/// starts, for as long as the database takes. A socket the budget ended must
/// not stay open for that long: while the database is slow is when a daemon
/// gives an attempt up and dials again. So this returns at the socket's end,
/// and the socket's own task then hears that end at once
/// ([`hello_under_budget`]), counts a hello that has reached it, and drops
/// the socket: no other place ends a socket on the budget's word. `work` is
/// not cut off. It goes on to its end on a task of its
/// own, as it would have here, because a database write dropped in the middle
/// costs the pool its connection. A socket that is already ended starts no
/// work at all.
///
/// `None`: the budget is off, and this is `work`.
async fn unless_budget_ended<W>(work: W, permit: Option<&roomler_core::ws::budget::Permit>)
where
    W: std::future::Future<Output = ()> + Send + 'static,
{
    let Some(permit) = permit else {
        work.await;
        return;
    };
    if permit.is_ended() {
        return;
    }
    let mut work = Box::pin(work);
    tokio::select! {
        biased;
        () = &mut work => {}
        () = permit.ended() => {
            tokio::spawn(work);
        }
    }
}

/// FR-162 P1 — the upgrade's stamp of the credential's expiry (FR-103) under
/// [`unless_budget_ended`]. Best-effort as it was: a failed write loses a
/// date, never the connection.
///
/// The read of the device's row in front of it is not under the budget's
/// end, by design. It decides a refusal, and a refused device must hear its
/// typed goodbye: that frame is what stops its dialing, and a socket ended in
/// front of it would only bring the next one. The upgrade reads the row
/// itself only when the read before the upgrade failed.
async fn stamp_unless_budget_ended(
    state: &FleetState,
    agent_id: ObjectId,
    token_exp: i64,
    permit: Option<&roomler_core::ws::budget::Permit>,
) {
    let agents = state.agents.clone();
    // A test's pause in front of the write, inside the work the call below
    // waits for, so a test can end the socket while that wait is on. `None`
    // in every deployment (`rc.token_exp_stamp_pause`).
    let pause = state.settings.rc.token_exp_stamp_pause;
    let stamp = async move {
        if let Some(pause) = pause {
            tokio::time::sleep(pause).await;
        }
        if let Err(e) = agents.stamp_token_exp(agent_id, token_exp).await {
            warn!(%agent_id, %e, "agent token_exp stamp failed");
        }
    };
    unless_budget_ended(stamp, permit).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every numeric counter the agent reports must survive into the
    /// persisted document. This test exists because they did not: the
    /// hand-built doc dropped four wave-3 fields for several releases while
    /// the agents dutifully sent them, and nothing anywhere failed — the
    /// dashboards just showed an empty series, which reads exactly like a
    /// fleet that hasn't upgraded yet.
    #[test]
    fn sys_doc_carries_every_counter() {
        let s = AgentSysStats {
            rss_mb: 87,
            cpu_pct: 1.5,
            net_rx_bytes: 1_000,
            net_tx_bytes: 2_000,
            direct: 3,
            relay: 1,
            derp: 1,
            peer_rtt_ms: Some(42),
            overlay_rx_bytes: 4_096,
            overlay_tx_bytes: 8_192,
            tunnel_rx_bytes: 65_536,
            tunnel_tx_bytes: 1_024,
            links: Vec::new(),
        };
        let d = machine_sys_doc(&s, Some(0));

        // The four that were silently dropped.
        assert_eq!(d.get_i64("overlay_rx_bytes").unwrap(), 4_096);
        assert_eq!(d.get_i64("overlay_tx_bytes").unwrap(), 8_192);
        assert_eq!(d.get_i64("tunnel_rx_bytes").unwrap(), 65_536);
        assert_eq!(d.get_i64("tunnel_tx_bytes").unwrap(), 1_024);

        // …and the ones that already worked, so a refactor can't trade one
        // for another.
        assert_eq!(d.get_i64("net_rx_bytes").unwrap(), 1_000);
        assert_eq!(d.get_i32("rss_mb").unwrap(), 87);
        assert_eq!(
            d.get_document("transports")
                .unwrap()
                .get_i32("direct")
                .unwrap(),
            3
        );
        // A measured zero must persist as 0, never as absent — "can't
        // hole-punch" and "didn't report" are different facts.
        assert_eq!(d.get_i64("srflx_count").unwrap(), 0);
    }

    /// Every `PeerLink` field must survive into the persisted edge — same
    /// silent-drop trap as the sys doc, same guard discipline.
    #[test]
    fn mesh_link_doc_carries_every_field() {
        let l = roomler_ai_remote_control::signaling::PeerLink {
            node: "6a1f00000000000000000001".into(),
            carrier: "relay".into(),
            rtt_ms: Some(87),
            stalled: true,
            tx: 512,
            rx: 0,
            relay: Some("turn/udp".into()),
        };
        let d = mesh_link_doc(&l);
        assert_eq!(d.get_str("node").unwrap(), "6a1f00000000000000000001");
        assert_eq!(d.get_str("carrier").unwrap(), "relay");
        assert_eq!(d.get_i64("rtt_ms").unwrap(), 87);
        assert!(d.get_bool("stalled").unwrap());
        assert_eq!(d.get_i64("tx").unwrap(), 512);
        assert_eq!(d.get_i64("rx").unwrap(), 0);
        assert_eq!(d.get_str("relay").unwrap(), "turn/udp");
    }

    // ─── #3517: how a socket ended, read off a real axum socket ──────

    /// Serve axum WebSockets on loopback, each answering with what its hello
    /// wait returned. The client side is raw TCP, so a test decides exactly
    /// what reaches the server: a close frame with or without a status, or a
    /// FIN with no frame at all.
    async fn hello_wait_on_loopback() -> (
        std::net::SocketAddr,
        mpsc::UnboundedReceiver<Result<ClientMsg, SocketEnd>>,
    ) {
        hello_wait_of(HELLO_WAIT).await
    }

    /// The same, with `wait` as the time a socket has for its hello.
    async fn hello_wait_of(
        wait: std::time::Duration,
    ) -> (
        std::net::SocketAddr,
        mpsc::UnboundedReceiver<Result<ClientMsg, SocketEnd>>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/ws",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let tx = tx.clone();
                async move {
                    ws.on_upgrade(move |socket| async move {
                        let (_sink, mut stream) = socket.split();
                        let _ = tx.send(read_hello(&mut stream, wait).await);
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, rx)
    }

    /// Upgrade a raw TCP connection by hand, reading the 101's head and
    /// nothing past it.
    async fn raw_upgrade(addr: std::net::SocketAddr) -> tokio::net::TcpStream {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n\
              Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
              Sec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            tcp.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        assert!(
            head.starts_with(b"HTTP/1.1 101"),
            "{}",
            String::from_utf8_lossy(&head)
        );
        tcp
    }

    /// A client's close frame: FIN + opcode 8, masked (a server refuses an
    /// unmasked client frame) with an all-zero key, so the payload goes as is.
    fn close_frame(payload: &[u8]) -> Vec<u8> {
        assert!(
            payload.len() < 126,
            "a control frame's payload fits in 7 bits"
        );
        let mut frame = vec![0x88, 0x80 | payload.len() as u8, 0, 0, 0, 0];
        frame.extend_from_slice(payload);
        frame
    }

    async fn next_end(
        ends: &mut mpsc::UnboundedReceiver<Result<ClientMsg, SocketEnd>>,
    ) -> SocketEnd {
        tokio::time::timeout(std::time::Duration::from_secs(5), ends.recv())
            .await
            .expect("the server read nothing within 5 s")
            .expect("the server task is gone")
            .expect_err("no hello was sent, so the socket must end")
    }

    /// The daemon's clean stop: a close frame with no status code.
    #[tokio::test]
    async fn a_close_with_no_status_reads_close_no_frame() {
        use tokio::io::AsyncWriteExt;
        let (addr, mut ends) = hello_wait_on_loopback().await;
        let mut tcp = raw_upgrade(addr).await;
        tcp.write_all(&close_frame(&[])).await.unwrap();
        assert_eq!(next_end(&mut ends).await, SocketEnd::CloseNoFrame);
    }

    #[tokio::test]
    async fn a_close_frame_reads_its_code_and_reason() {
        use tokio::io::AsyncWriteExt;
        let (addr, mut ends) = hello_wait_on_loopback().await;
        let mut tcp = raw_upgrade(addr).await;
        let mut payload = 1001u16.to_be_bytes().to_vec();
        payload.extend_from_slice(b"going away");
        tcp.write_all(&close_frame(&payload)).await.unwrap();
        assert_eq!(
            next_end(&mut ends).await,
            SocketEnd::Close {
                code: 1001,
                reason: "going away".into(),
            }
        );
    }

    /// A process that exits, or a hop that closes its side, ends the TCP leg
    /// with a FIN and no close frame. ⚠️ This is also the guard on
    /// `socket_end::error_kind`'s downcast: if axum moves to a tungstenite
    /// other than the one fleet's `Cargo.toml` pins, this reads `other`.
    #[tokio::test]
    async fn a_dropped_tcp_leg_reads_eof() {
        let (addr, mut ends) = hello_wait_on_loopback().await;
        drop(raw_upgrade(addr).await);
        match next_end(&mut ends).await {
            SocketEnd::Error { kind, detail } => {
                assert_eq!(kind, "eof", "{detail}");
            }
            other => panic!("a FIN with no close frame read {other:?}"),
        }
    }

    /// FR-22 P5a — a socket that upgrades and then says nothing is ended when
    /// its time for a hello runs out, with the cause `no_hello` and the time
    /// it was given.
    #[tokio::test]
    async fn a_socket_that_says_no_hello_is_ended_at_its_wait() {
        let wait = std::time::Duration::from_millis(300);
        let (addr, mut ends) = hello_wait_of(wait).await;
        let asked = std::time::Instant::now();
        let _open = raw_upgrade(addr).await;
        let end = next_end(&mut ends).await;
        assert_eq!(end, SocketEnd::NoHello { waited_s: 0 });
        assert_eq!(end.cause(), "no_hello");
        assert!(asked.elapsed() >= wait, "not before its time");
    }

    /// The time is the whole wait's. A socket that goes on sending frames
    /// that are no hello (pings, and text that parses as no message) is ended
    /// at the same moment as a silent one.
    #[tokio::test]
    async fn frames_that_are_no_hello_do_not_extend_the_wait() {
        use tokio::io::AsyncWriteExt;
        let wait = std::time::Duration::from_millis(400);
        let (addr, mut ends) = hello_wait_of(wait).await;
        let mut tcp = raw_upgrade(addr).await;
        let asked = std::time::Instant::now();
        let chatter = tokio::spawn(async move {
            // A masked ping, then a masked text frame that is no message.
            let ping = [0x89u8, 0x80, 0, 0, 0, 0];
            let text = [0x81u8, 0x82, 0, 0, 0, 0, b'{', b'}'];
            loop {
                if tcp.write_all(&ping).await.is_err() || tcp.write_all(&text).await.is_err() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        });
        let end = next_end(&mut ends).await;
        chatter.abort();
        assert_eq!(end.cause(), "no_hello", "{end:?}");
        assert!(
            asked.elapsed() < std::time::Duration::from_secs(3),
            "ended at its wait, {:?} after the upgrade",
            asked.elapsed()
        );
    }

    /// FR-133 P2b: a removed device's daemon quotes this goodbye to a person
    /// (its server-side-close notice), so the text names the device, never an
    /// "agent". #4685 — the upgrade's refusal, the registration's read after
    /// its admit and the rotation's check all send this one goodbye.
    #[test]
    fn device_deleted_goodbye_names_the_device_not_an_agent() {
        let ServerMsg::Goodbye {
            reason,
            message: text,
        } = refused_goodbye()
        else {
            panic!("the refusal is a goodbye");
        };
        assert_eq!(
            reason,
            roomler_ai_remote_control::signaling::AgentCloseReason::AgentDeleted
        );
        let says_agent = text
            .replace("agent_id", "")
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w.eq_ignore_ascii_case("agent") || w.eq_ignore_ascii_case("agents"));
        assert!(
            !says_agent,
            "a person reads this in the daemon's notice: {text}"
        );
    }

    /// FR-133 P2e: what fleet's handlers send a caller, inline where only a
    /// live row or a socket reaches it, so read from the source (docs anchor
    /// these files' lines). Each names the device or `roomlerd`, and the old
    /// "agent" words are gone. `agent_id` is a route parameter, an identity.
    /// `agent_org.rs` keeps "predates remote org-join": `crates/tests`'
    /// agent_tests match it.
    #[test]
    fn fleet_refusals_say_device_not_agent() {
        fn code(src: &str) -> &str {
            &src[..src.find("#[cfg(test)]").unwrap_or(src.len())]
        }
        let files: [(&str, &str, &[&str], &[&str]); 8] = [
            (
                "socket.rs",
                code(include_str!("socket.rs")),
                &["\"Unauthorized (device)\"", "\"Invalid device ID\""],
                &["Unauthorized (agent)", "Invalid agent ID"],
            ),
            (
                "agent_log.rs",
                code(include_str!("agent_log.rs")),
                &[
                    "tenant_id in route does not match the device credential",
                    "agent_id in route does not match the device credential",
                    "browser source not accepted on a device-authed route",
                ],
                &["match agent JWT", "accepted on agent-authed route"],
            ),
            (
                "agent_org.rs",
                code(include_str!("agent_org.rs")),
                &["runs roomlerd {} which predates remote org-join. Update the device"],
                &["runs agent {}"],
            ),
            (
                "agent_exec.rs",
                code(include_str!("agent_exec.rs")),
                &[
                    "device runs roomlerd {} which predates Fleet RPC",
                    "this device's daemon cannot run commands as the person at its screen",
                ],
                &["runs agent {}", "this device's agent", "update the agent"],
            ),
            (
                "agent.rs",
                code(include_str!("agent.rs")),
                &["\"device missing _id\""],
                &["agent missing _id", "the agent's current"],
            ),
            (
                "removal.rs",
                code(include_str!("removal.rs")),
                &["\"device missing _id\""],
                &["agent missing _id"],
            ),
            (
                "auth_agent.rs",
                code(include_str!("auth_agent.rs")),
                &[
                    "\"device lookup: {other}\"",
                    "\"device has been deleted\"",
                    "\"device is quarantined\"",
                ],
                &[
                    "agent lookup",
                    "agent has been deleted",
                    "agent is quarantined",
                ],
            ),
            (
                "exec_service.rs",
                code(include_str!("exec_service.rs")),
                &["\"device lookup: {other}\""],
                &["agent lookup"],
            ),
        ];
        for (file, code, says, said) in files {
            for words in says {
                assert!(code.contains(words), "{file} no longer says {words}");
            }
            for words in said {
                assert!(!code.contains(words), "{file} says {words} again");
            }
        }
    }

    // ─── #4675: the socket's writer, its queue and its send deadline ─────

    /// What a cell allows the runtime.
    const SLACK: std::time::Duration = std::time::Duration::from_secs(1);
    /// A deadline no cell reaches.
    const HOUR: std::time::Duration = std::time::Duration::from_secs(3600);

    /// A sink whose writes never complete.
    struct NeverWrites;

    impl futures::Sink<Message> for NeverWrites {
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

    /// The agent socket's queue: the Hub channel's 64 messages and 16 MiB,
    /// dropping a message that does not fit.
    fn agent_queue() -> (WsSender, roomler_core::ws::writer::Queue) {
        WsSender::dropping(crate::hub::SERVER_TX_CAPACITY, USER_SOCKET_QUEUE_BYTES)
    }

    /// The next frame the writer wrote.
    async fn next_written(
        written: &mut futures::channel::mpsc::UnboundedReceiver<Message>,
    ) -> Message {
        tokio::time::timeout(SLACK, written.next())
            .await
            .expect("the frame is written")
            .expect("the writer runs")
    }

    /// The Hub's messages to a device go on its socket's queue, serialised
    /// and in order, and the socket's writer sends them. The pump ends with
    /// the Hub's sender.
    #[tokio::test]
    async fn the_pump_puts_the_hubs_messages_on_the_queue_in_order() {
        let (tx, rx) = mpsc::channel(crate::hub::SERVER_TX_CAPACITY);
        let (sender, queue) = agent_queue();
        let (sink, mut written) = futures::channel::mpsc::unbounded::<Message>();
        let _writer = tokio::spawn(write_side(sink, queue, None, SendDeadline::fixed(HOUR)));
        let pump = tokio::spawn(pump_server_messages(rx, sender, ObjectId::new()));

        for id in 1..=3 {
            tx.send(ServerMsg::Pong { id }).await.unwrap();
        }
        for id in 1..=3 {
            let frame = next_written(&mut written).await;
            let Message::Text(text) = &frame else {
                panic!("not a text frame: {frame:?}");
            };
            let want = serde_json::to_string(&ServerMsg::Pong { id }).unwrap();
            assert_eq!(text.as_str(), want);
        }

        drop(tx);
        tokio::time::timeout(SLACK, pump)
            .await
            .expect("the pump ends with the Hub's sender")
            .unwrap();
    }

    /// While a write to the socket is in progress, the pump goes on taking
    /// the Hub's messages off its channel to the device: each goes on the
    /// queue, or is dropped once the queue is full, and the channel always
    /// has room for the next. The socket stays.
    #[tokio::test]
    async fn the_hubs_channel_keeps_draining_while_a_write_is_in_progress() {
        let capacity = crate::hub::SERVER_TX_CAPACITY;
        let (tx, rx) = mpsc::channel(capacity);
        let (sender, queue) = agent_queue();
        let writer = tokio::spawn(write_side(
            NeverWrites,
            queue,
            None,
            SendDeadline::fixed(HOUR),
        ));
        let pump = tokio::spawn(pump_server_messages(rx, sender.clone(), ObjectId::new()));

        // Ten channels' worth: the first message is the write in progress,
        // the next 64 fill the queue, and the rest are dropped.
        for round in 0..10 {
            for n in 0..capacity {
                let id = u32::try_from(round * capacity + n).unwrap();
                assert!(
                    tx.try_send(ServerMsg::Pong { id }).is_ok(),
                    "the Hub's channel takes message {id}"
                );
            }
            tokio::time::timeout(SLACK, async {
                while tx.capacity() < tx.max_capacity() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the pump takes everything on the Hub's channel");
        }

        assert!(!writer.is_finished(), "the write is still in progress");
        assert!(!pump.is_finished(), "the pump still runs");
        assert_eq!(
            sender.send(Message::text("one more")),
            Queued::Dropped,
            "the queue is full, and the socket stays"
        );
    }

    /// The pump's WARN says the drops once a second at most: the first at
    /// once, then the ones since in one WARN a second after the last, with
    /// their count.
    #[test]
    fn the_drops_are_said_once_a_second_at_most_with_the_count_since_the_last() {
        let t0 = tokio::time::Instant::now();
        let at = |ms: u64| t0 + std::time::Duration::from_millis(ms);
        let mut drops = Drops::default();
        assert_eq!(drops.due(), None, "nothing dropped, nothing due");

        assert_eq!(drops.dropped(at(0)), Some(1), "the first is said at once");
        assert_eq!(drops.due(), None, "and nothing is left to say");

        assert_eq!(drops.dropped(at(100)), None);
        assert_eq!(drops.dropped(at(900)), None);
        assert_eq!(drops.due(), Some(at(1000)), "due a second after the last");
        assert_eq!(drops.say(at(999)), None, "and not before");
        assert_eq!(drops.say(at(1000)), Some(2), "both in one WARN");
        assert_eq!(drops.due(), None);
        assert_eq!(drops.say(at(1500)), None, "nothing left to say");

        assert_eq!(drops.dropped(at(1500)), None);
        assert_eq!(drops.dropped(at(2000)), Some(2), "a second after the last");
        assert_eq!(
            drops.dropped(at(5000)),
            Some(1),
            "after a quiet second, at once"
        );
    }

    /// A deployment gives each write to a device's control socket 30 s plus
    /// its bytes at 32 KiB/s. A test's setting replaces the 30 s only.
    #[test]
    fn the_send_deadline_grows_with_the_size_of_the_write() {
        let secs = std::time::Duration::from_secs;
        let mut rc = roomler_ai_config::RcSettings::default();
        let deadline = send_deadline(&rc);
        assert_eq!(deadline.for_len(0), secs(30));
        assert_eq!(deadline.for_len(32 * 1024), secs(31));
        assert_eq!(deadline.for_len(MAX_WS_MESSAGE_BYTES), secs(30 + 256));

        rc.agent_socket_send_deadline = Some(std::time::Duration::from_millis(250));
        let deadline = send_deadline(&rc);
        assert_eq!(deadline.for_len(0), std::time::Duration::from_millis(250));
        assert_eq!(
            deadline.for_len(32 * 1024),
            std::time::Duration::from_millis(1250)
        );
    }

    // ─── #4685: the registration's read of the row after its admit ───────

    /// The verdict is `refusal_reason`'s on the row: a live row admits, a
    /// removed row refuses whatever its status reads (a removal leaves the
    /// status as it was), and a quarantined row refuses. A row that
    /// is gone refuses; a read that fails admits, as the rotation's read does.
    #[test]
    fn the_registrations_read_admits_only_a_row_the_upgrade_admits() {
        use crate::auth_agent::refusal_reason_parts as rule;
        use roomler_ai_remote_control::models::AgentStatus;
        for status in [
            AgentStatus::Online,
            AgentStatus::Offline,
            AgentStatus::Unenrolled,
        ] {
            assert_eq!(
                row_verdict(Ok(rule(false, status))),
                RowVerdict::Admit,
                "a live row that reads {status:?}"
            );
        }
        for status in [
            AgentStatus::Online,
            AgentStatus::Offline,
            AgentStatus::Unenrolled,
            AgentStatus::Quarantined,
        ] {
            assert_eq!(
                row_verdict(Ok(rule(true, status))),
                RowVerdict::Refuse("device has been deleted"),
                "a removed row that reads {status:?}"
            );
        }
        assert_eq!(
            row_verdict(Ok(rule(false, AgentStatus::Quarantined))),
            RowVerdict::Refuse("device is quarantined")
        );
        assert_eq!(
            row_verdict(Err(DaoError::NotFound)),
            RowVerdict::Refuse("no such device")
        );
        assert_eq!(
            row_verdict(Err(DaoError::Validation("unreadable".into()))),
            RowVerdict::Admit,
            "a read that fails admits"
        );
    }

    /// The refusal's two frames, in order: `rc:goodbye` with `agent_deleted`,
    /// then the close frame 4003 `agent_deleted`, and nothing after them.
    async fn the_refusal_is_written(
        written: &mut futures::channel::mpsc::UnboundedReceiver<Message>,
    ) {
        let frame = next_written(written).await;
        let Message::Text(text) = &frame else {
            panic!("the goodbye first, not {frame:?}");
        };
        let goodbye: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
        assert_eq!(goodbye["t"], "rc:goodbye");
        assert_eq!(goodbye["reason"], "agent_deleted");
        let frame = next_written(written).await;
        let Message::Close(Some(close)) = &frame else {
            panic!("then the close frame, not {frame:?}");
        };
        assert_eq!(close.code, 4003);
        assert_eq!(close.reason.as_str(), "agent_deleted");
        let after = tokio::time::timeout(SLACK, written.next())
            .await
            .expect("the write half is dropped after the refusal");
        assert!(after.is_none(), "nothing after the close frame: {after:?}");
    }

    /// A refused registration's answer goes through its writer, which sends
    /// the two frames and ends once the teardown drops the sender.
    #[tokio::test]
    async fn a_refused_registration_hears_the_goodbye_then_the_close_through_its_writer() {
        let (sender, queue) = agent_queue();
        let (sink, mut written) = futures::channel::mpsc::unbounded::<Message>();
        let writer = tokio::spawn(write_side(sink, queue, None, SendDeadline::fixed(HOUR)));
        queue_refusal(&sender);
        drop(sender);
        the_refusal_is_written(&mut written).await;
        let ended = tokio::time::timeout(WRITER_ENDS_WITHIN, writer)
            .await
            .expect("the writer ends within its bound")
            .expect("the writer runs");
        assert_eq!(ended, WriteEnd::QueueClosed);
    }

    /// The rotation's read of a row that is gone answers before any writer
    /// runs: the same two frames, straight on the socket's write half.
    #[tokio::test]
    async fn a_refusal_before_the_writer_runs_writes_the_same_two_frames() {
        let (sink, mut written) = futures::channel::mpsc::unbounded::<Message>();
        tokio::time::timeout(WRITER_ENDS_WITHIN + SLACK, write_refusal(sink))
            .await
            .expect("the refusal is written within its bound");
        the_refusal_is_written(&mut written).await;
    }

    /// A socket that takes no write holds that refusal for its bound, then
    /// the socket is dropped.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_before_the_writer_runs_gives_up_at_its_bound() {
        let started = tokio::time::Instant::now();
        write_refusal(NeverWrites).await;
        let took = started.elapsed();
        assert!(
            took >= WRITER_ENDS_WITHIN
                && took < WRITER_ENDS_WITHIN + std::time::Duration::from_millis(10),
            "gave up after {took:?}"
        );
    }

    /// #4676 — the read loop's WARN for the results left for their target
    /// says them once a second at most: the first at once, then the ones
    /// since with the next WARN a second after the last, with their count. A
    /// result that resolved its caller, or named an unknown request, counts
    /// for nothing here.
    #[test]
    fn the_results_left_for_their_target_are_said_once_a_second_at_most_with_the_count_since_the_last()
     {
        let t0 = tokio::time::Instant::now();
        let at = |ms: u64| t0 + std::time::Duration::from_millis(ms);
        let mut results = ResultLines::default();
        results.say(ObjectId::new(), "req-a", ExecDelivery::Resolved);
        results.say(ObjectId::new(), "req-b", ExecDelivery::Unknown);

        assert_eq!(
            results.not_the_target(at(0)),
            Some(1),
            "the first is said at once"
        );
        assert_eq!(results.not_the_target(at(100)), None);
        assert_eq!(results.not_the_target(at(999)), None);
        assert_eq!(
            results.not_the_target(at(1000)),
            Some(3),
            "a second after the last, with the ones since"
        );
        assert_eq!(results.not_the_target(at(1500)), None);
        assert_eq!(
            results.not_the_target(at(5000)),
            Some(2),
            "after a quiet second, at once, with the one not said yet"
        );
    }

    // ─── FR-162 P1: a waiting socket the socket budget ended ─────────

    /// Serve axum WebSockets on loopback, each one a socket of `device`
    /// under `budget`, going the way `handle_agent_socket` goes before a
    /// hello: the permit is taken before the upgrade answers, then the hello
    /// or the socket's end, and for an end its line and the drop. A
    /// socket whose hello is read is held, permit and all, until its client
    /// goes. A socket's task starts reading when `go` gives it a turn, so a
    /// test decides what has happened by then.
    async fn budgeted_hello_on_loopback(
        budget: roomler_core::ws::budget::SocketBudget,
        device: ObjectId,
        at_most: usize,
        go: std::sync::Arc<tokio::sync::Semaphore>,
    ) -> (
        std::net::SocketAddr,
        mpsc::UnboundedReceiver<Result<ClientMsg, SocketEnd>>,
    ) {
        use roomler_core::ws::budget::{Policy, Role};
        let (tx, rx) = mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/ws",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let (tx, go) = (tx.clone(), go.clone());
                let permit = budget.admit(Role::Device, device, Policy::waiting_at_most(at_most));
                async move {
                    ws.on_upgrade(move |socket| async move {
                        let (sink, mut stream) = socket.split();
                        go.acquire().await.expect("the gate is open").forget();
                        match hello_under_budget(&mut stream, HELLO_WAIT, permit.as_ref()).await {
                            Err(end) => {
                                let _ = tx.send(Err(end.clone()));
                                end.log_before_hello(device);
                            }
                            Ok(first) => {
                                let _ = tx.send(Ok(first));
                                let _held = sink;
                                while stream.next().await.is_some() {}
                            }
                        }
                        drop(permit);
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (addr, rx)
    }

    /// A client's text frame, masked with an all-zero key as `close_frame`
    /// is, for a payload of up to 65 535 bytes.
    fn text_frame(payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0x81];
        match payload.len() {
            n @ 0..=125 => frame.push(0x80 | n as u8),
            n => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&u16::try_from(n).expect("under 64 KiB").to_be_bytes());
            }
        }
        frame.extend_from_slice(&[0, 0, 0, 0]);
        frame.extend_from_slice(payload);
        frame
    }

    /// A hello a device says: the least the wire takes.
    fn hello_frame() -> Vec<u8> {
        let hello = serde_json::json!({
            "t": "rc:agent.hello",
            "machine_name": "budget test box",
            "os": "linux",
            "agent_version": "0.1.0",
            "displays": [],
            "caps": {
                "hw_encoders": ["openh264"],
                "codecs": ["h264"],
                "has_input_permission": true,
                "supports_clipboard": true,
                "supports_file_transfer": true,
                "max_simultaneous_sessions": 1,
            }
        });
        text_frame(hello.to_string().as_bytes())
    }

    /// The server's side of a socket the budget ended, read off the wire:
    /// the stream ends, or is reset, and no byte comes before that. The
    /// server writes nothing to such a socket. One it drops with the device's
    /// bytes unread is reset where another is closed.
    async fn read_budget_drop(tcp: &mut tokio::net::TcpStream) {
        use std::io::ErrorKind::{ConnectionAborted, ConnectionReset};
        use tokio::io::AsyncReadExt;
        let mut all = Vec::new();
        let end =
            tokio::time::timeout(std::time::Duration::from_secs(5), tcp.read_to_end(&mut all))
                .await
                .expect("the server did not drop the socket within 5 s");
        assert!(all.is_empty(), "the server wrote to the socket: {all:?}");
        if let Err(e) = end {
            assert!(
                matches!(e.kind(), ConnectionReset | ConnectionAborted),
                "the socket ended with {e}"
            );
        }
    }

    /// Nothing reaches `tcp` for 200 ms: no frame, and no end of the stream.
    async fn stays_open_and_quiet(tcp: &mut tokio::net::TcpStream) -> bool {
        use tokio::io::AsyncReadExt;
        let mut byte = [0u8; 1];
        tokio::time::timeout(std::time::Duration::from_millis(200), tcp.read(&mut byte))
            .await
            .is_err()
    }

    /// Over its number, a device's oldest socket that has said no hello is
    /// dropped with nothing written to it, and the newest stays.
    #[tokio::test]
    async fn the_budget_closes_a_devices_oldest_waiting_socket_and_the_newest_stays() {
        use roomler_core::ws::budget::{Level, Role, SocketBudget};
        let budget = SocketBudget::new(Level::Act);
        let go = std::sync::Arc::new(tokio::sync::Semaphore::new(64));
        let (addr, mut ends) =
            budgeted_hello_on_loopback(budget.clone(), ObjectId::new(), 1, go).await;

        let mut oldest = raw_upgrade(addr).await;
        let mut newest = raw_upgrade(addr).await;
        let end = next_end(&mut ends).await;
        assert_eq!(end, SocketEnd::Budget);
        assert_eq!(end.cause(), "budget");
        read_budget_drop(&mut oldest).await;
        assert!(stays_open_and_quiet(&mut newest).await);

        let now = budget.gauges(Role::Device);
        assert_eq!(
            (now.sockets, now.waiting, now.ending),
            (1, 1, 0),
            "the ended socket's task gave its place back: {now:?}"
        );
        assert_eq!((now.ended_total, now.ended_then_worked_total), (1, 0));
    }

    /// At `shadow` the same device holds every socket: the table marks the
    /// one `act` would have ended, and nothing is written to it.
    #[tokio::test]
    async fn at_shadow_a_device_over_its_number_keeps_every_socket() {
        use roomler_core::ws::budget::{Level, Role, SocketBudget};
        let budget = SocketBudget::new(Level::Shadow);
        let go = std::sync::Arc::new(tokio::sync::Semaphore::new(64));
        let (addr, _ends) =
            budgeted_hello_on_loopback(budget.clone(), ObjectId::new(), 1, go).await;

        let mut oldest = raw_upgrade(addr).await;
        let mut newest = raw_upgrade(addr).await;
        assert!(stays_open_and_quiet(&mut oldest).await);
        assert!(stays_open_and_quiet(&mut newest).await);
        let now = budget.gauges(Role::Device);
        assert_eq!(
            (now.sockets, now.would_end_total, now.ended_total),
            (2, 1, 0),
            "{now:?}"
        );
    }

    /// A socket whose hello is read carries work. However many newer sockets
    /// its device opens, the budget ends a waiting one and never it.
    #[tokio::test]
    async fn a_socket_whose_hello_is_read_is_never_the_one_the_budget_ends() {
        use roomler_core::ws::budget::{Level, Role, SocketBudget};
        use tokio::io::AsyncWriteExt;
        let budget = SocketBudget::new(Level::Act);
        let go = std::sync::Arc::new(tokio::sync::Semaphore::new(64));
        let (addr, mut ends) =
            budgeted_hello_on_loopback(budget.clone(), ObjectId::new(), 1, go).await;

        let mut first = raw_upgrade(addr).await;
        first.write_all(&hello_frame()).await.unwrap();
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), ends.recv())
            .await
            .expect("the server read nothing within 5 s")
            .expect("the server task is gone");
        assert!(matches!(read, Ok(ClientMsg::AgentHello { .. })), "{read:?}");

        // Two more of the same device. The second is the oldest that waits.
        let mut second = raw_upgrade(addr).await;
        let mut third = raw_upgrade(addr).await;
        assert_eq!(next_end(&mut ends).await, SocketEnd::Budget);
        read_budget_drop(&mut second).await;
        assert!(stays_open_and_quiet(&mut first).await);
        assert!(stays_open_and_quiet(&mut third).await);

        let now = budget.gauges(Role::Device);
        assert_eq!((now.sockets, now.waiting), (2, 1), "{now:?}");
        assert_eq!((now.ended_total, now.ended_then_worked_total), (1, 0));
    }

    /// A socket the budget ended closes whatever it had sent. Here its hello
    /// is already in the socket when its task first reads, and a newer socket
    /// of its device was let in before that: it registers nothing, it is
    /// dropped as the budget's, and the table counts it: a hello had reached
    /// a socket the budget ended.
    #[tokio::test]
    async fn a_socket_told_to_end_closes_with_its_hello_already_sent_and_is_counted() {
        use roomler_core::ws::budget::{Level, Role, SocketBudget};
        use tokio::io::AsyncWriteExt;
        let budget = SocketBudget::new(Level::Act);
        let go = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let (addr, mut ends) =
            budgeted_hello_on_loopback(budget.clone(), ObjectId::new(), 1, go.clone()).await;

        let mut first = raw_upgrade(addr).await;
        first.write_all(&hello_frame()).await.unwrap();
        let mut second = raw_upgrade(addr).await;
        assert_eq!(
            budget.gauges(Role::Device).ended_total,
            1,
            "the newer socket's upgrade told the first to end"
        );
        // The hello has reached the server's socket before its task reads.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        go.add_permits(2);

        assert_eq!(next_end(&mut ends).await, SocketEnd::Budget);
        read_budget_drop(&mut first).await;
        assert!(stays_open_and_quiet(&mut second).await);
        let now = budget.gauges(Role::Device);
        assert_eq!((now.ended_total, now.ended_then_worked_total), (1, 1));
        assert_eq!((now.sockets, now.waiting), (1, 1), "{now:?}");
    }

    /// A socket the budget ended ends as the budget's whatever its first
    /// frame was. Here that frame is no hello: the socket still ends as the
    /// budget's, with nothing written to it and the budget's line in place of
    /// a warning, and it is not counted.
    #[tokio::test]
    async fn an_ended_socket_whose_first_frame_is_no_hello_ends_as_the_budgets() {
        use roomler_core::ws::budget::{Level, Role, SocketBudget};
        use tokio::io::AsyncWriteExt;
        let heartbeat =
            r#"{"t":"rc:agent.heartbeat","rss_mb":1,"cpu_pct":0.0,"active_sessions":0}"#;
        assert!(
            matches!(
                serde_json::from_str::<ClientMsg>(heartbeat),
                Ok(ClientMsg::AgentHeartbeat { .. })
            ),
            "the frame is one the server parses, and no hello"
        );
        let budget = SocketBudget::new(Level::Act);
        let go = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let (addr, mut ends) =
            budgeted_hello_on_loopback(budget.clone(), ObjectId::new(), 1, go.clone()).await;

        let mut first = raw_upgrade(addr).await;
        first
            .write_all(&text_frame(heartbeat.as_bytes()))
            .await
            .unwrap();
        let mut second = raw_upgrade(addr).await;
        // The frame has reached the server's socket before its task reads.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        go.add_permits(2);

        assert_eq!(next_end(&mut ends).await, SocketEnd::Budget);
        read_budget_drop(&mut first).await;
        assert!(stays_open_and_quiet(&mut second).await);
        let now = budget.gauges(Role::Device);
        assert_eq!((now.ended_total, now.ended_then_worked_total), (1, 0));
    }

    /// A first frame that is no hello ends a socket as the budget's only when
    /// the budget ended that socket. One that is marked at `shadow`, or let in
    /// within its number at `act`, gives the frame to its caller as it did
    /// before there was a budget, and nothing is written to it.
    #[tokio::test]
    async fn a_first_frame_that_is_no_hello_is_the_callers_while_the_socket_is_not_ended() {
        use roomler_core::ws::budget::{Level, Role, SocketBudget};
        use tokio::io::AsyncWriteExt;
        let heartbeat =
            r#"{"t":"rc:agent.heartbeat","rss_mb":1,"cpu_pct":0.0,"active_sessions":0}"#;
        // At `shadow` a second socket marks the first. At `act` the one
        // socket is within its number.
        for (level, opened, would_end) in [(Level::Shadow, 2, 1), (Level::Act, 1, 0)] {
            let budget = SocketBudget::new(level);
            let go = std::sync::Arc::new(tokio::sync::Semaphore::new(64));
            let (addr, mut ends) =
                budgeted_hello_on_loopback(budget.clone(), ObjectId::new(), 1, go).await;

            let mut first = raw_upgrade(addr).await;
            let mut newer = Vec::new();
            for _ in 1..opened {
                newer.push(raw_upgrade(addr).await);
            }
            first
                .write_all(&text_frame(heartbeat.as_bytes()))
                .await
                .unwrap();
            let read = tokio::time::timeout(std::time::Duration::from_secs(5), ends.recv())
                .await
                .expect("the server read nothing within 5 s")
                .expect("the server task is gone");
            assert!(
                matches!(read, Ok(ClientMsg::AgentHeartbeat { .. })),
                "{level:?}: {read:?}"
            );
            assert!(stays_open_and_quiet(&mut first).await, "{level:?}");
            let now = budget.gauges(Role::Device);
            assert_eq!(
                (
                    now.would_end_total,
                    now.ended_total,
                    now.ended_then_worked_total
                ),
                (would_end, 0, 0),
                "{level:?}: {now:?}"
            );
        }
    }

    /// The upgrade's wait on the database does not hold a socket the budget
    /// ended: the wait is over at the socket's end, while the work is out.
    /// The work is not cut off, and goes on to its end when its answer comes.
    #[tokio::test]
    async fn the_budgets_end_is_heard_while_the_upgrades_work_is_out_and_the_work_goes_on() {
        use roomler_core::ws::budget::{Level, Policy, Role, SocketBudget};
        let budget = SocketBudget::new(Level::Act);
        let (device, policy) = (ObjectId::new(), Policy::waiting_at_most(1));
        let oldest = budget.admit(Role::Device, device, policy).unwrap();
        let (begun, has_begun) = tokio::sync::oneshot::channel::<()>();
        let (answer, answered) = tokio::sync::oneshot::channel::<()>();
        let (done, mut is_done) = tokio::sync::oneshot::channel::<()>();
        let work = async move {
            let _ = begun.send(());
            let _ = answered.await;
            let _ = done.send(());
        };
        let waited = tokio::spawn(async move {
            unless_budget_ended(work, Some(&oldest)).await;
            oldest.is_ended()
        });
        has_begun.await.expect("the work began");

        let _newest = budget.admit(Role::Device, device, policy).unwrap();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), waited)
            .await
            .expect("the end was not heard within 5 s: the socket waits for its work")
            .unwrap();
        assert!(
            ended,
            "the wait was over because the budget ended the socket"
        );
        assert!(is_done.try_recv().is_err(), "the work is still out");
        answer.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), is_done)
            .await
            .expect("the work was cut off: it never ended")
            .unwrap();
    }

    /// A socket that is already ended starts no work, work that ends first
    /// is waited for, and with the budget off the work is all there is.
    #[tokio::test]
    async fn the_upgrades_work_starts_only_for_a_socket_that_is_not_ended() {
        use roomler_core::ws::budget::{Level, Policy, Role, SocketBudget};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let ran = std::sync::Arc::new(AtomicUsize::new(0));
        let work = |ran: &std::sync::Arc<AtomicUsize>| {
            let ran = ran.clone();
            async move {
                ran.fetch_add(1, Ordering::SeqCst);
            }
        };
        let budget = SocketBudget::new(Level::Act);
        let (device, policy) = (ObjectId::new(), Policy::waiting_at_most(1));
        let oldest = budget.admit(Role::Device, device, policy).unwrap();
        let newest = budget.admit(Role::Device, device, policy).unwrap();

        assert!(oldest.is_ended() && !newest.is_ended());
        unless_budget_ended(work(&ran), Some(&oldest)).await;
        assert_eq!(ran.load(Ordering::SeqCst), 0, "an ended socket starts none");
        unless_budget_ended(work(&ran), Some(&newest)).await;
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        unless_budget_ended(work(&ran), None).await;
        assert_eq!(ran.load(Ordering::SeqCst), 2);
    }
}

#[cfg(test)]
mod update_wait_word_tests {
    //! FR-156 P2a — a device reports a push as a word on its caps,
    //! `update_wait` (Decision 15). The socket keeps it as it keeps the rest
    //! of the caps: the hello's caps and every beat's replace the row's, with
    //! no field, writer or filter of the word's own. Only the primary
    //! enrollment's caps carry it, which is the device's rule (P2b's W17), so
    //! the row a secondary's socket writes carries none.
    use roomler_ai_remote_control::models::AgentCaps;
    use roomler_ai_remote_control::signaling::ClientMsg;
    use serde_json::{Value, json};

    /// The caps a device sends, with `update_wait` written in when given:
    /// every other key as `AgentCaps::default()` serialises it.
    fn caps_with(word: Option<Value>) -> Value {
        let mut caps = serde_json::to_value(AgentCaps::default()).unwrap();
        if let Some(word) = word {
            caps["update_wait"] = word;
        }
        caps
    }

    /// The row's caps after a write, as the devices page is served them:
    /// the BSON that `AgentDao::update_hello` and `update_capabilities` store
    /// (the whole blob, `bson::to_bson`), read back into the row's model.
    fn row_after(caps: &AgentCaps) -> Value {
        let stored = bson::to_bson(caps).unwrap();
        let read: AgentCaps = bson::from_bson(stored).unwrap();
        serde_json::to_value(read).unwrap()
    }

    /// The caps of a device's hello, as the socket takes them.
    fn hello(caps: Value) -> AgentCaps {
        let msg: ClientMsg = serde_json::from_value(json!({
            "t": "rc:agent.hello",
            "machine_name": "host",
            "os": "windows",
            "agent_version": "0.4.243",
            "displays": [],
            "caps": caps,
        }))
        .unwrap();
        match msg {
            ClientMsg::AgentHello { caps, .. } => *caps,
            other => panic!("expected a hello, got {other:?}"),
        }
    }

    /// The caps of a beat, as the socket takes them: `None` is no news, and
    /// the socket then writes nothing.
    fn beat(caps: Option<Value>) -> Option<AgentCaps> {
        let mut beat = json!({
            "t": "rc:agent.heartbeat",
            "rss_mb": 0,
            "cpu_pct": 0.0,
            "active_sessions": 1,
        });
        if let Some(caps) = caps {
            beat["caps"] = caps;
        }
        match serde_json::from_value::<ClientMsg>(beat).unwrap() {
            ClientMsg::AgentHeartbeat { caps, .. } => caps.map(|caps| *caps),
            other => panic!("expected a beat, got {other:?}"),
        }
    }

    /// W12 — a hello's and a beat's caps carry the word to the row, and the
    /// next caps replace it, as `last_install`'s do.
    #[test]
    fn the_update_wait_word_reaches_the_row_from_the_caps() {
        let waiting = json!({
            "push_id": "6750a1b2c3d4e5f6a7b8c9d0",
            "state": "waiting",
            "waits_for": ["1 remote-control session(s)", "1 SSH connection(s)"],
            "until_unix": 1_796_000_900u64,
            "version": "0.4.243",
        });
        let row = row_after(&hello(caps_with(Some(waiting.clone()))));
        assert_eq!(row["update_wait"], waiting, "the hello's word: {row}");

        // A beat's caps replace the row's, the word with them.
        let installing = json!({
            "push_id": "6750a1b2c3d4e5f6a7b8c9d0",
            "state": "installing",
            "version": "0.4.243",
        });
        let caps = beat(Some(caps_with(Some(installing.clone())))).expect("the beat's caps");
        assert_eq!(
            row_after(&caps)["update_wait"],
            installing,
            "the beat's word"
        );

        // A beat without caps is no news: nothing is written, so the row
        // keeps the word it has.
        assert!(beat(None).is_none());

        // Caps without the word replace a word the row had.
        let caps = beat(Some(caps_with(None))).expect("the beat's caps");
        let row = row_after(&caps);
        assert!(row.get("update_wait").is_none(), "no word now: {row}");

        // A state this build has never heard of reaches the row as a word,
        // not as a parse failure: a newer device's.
        let newer = json!({ "push_id": "6750a1b2c3d4e5f6a7b8c9d1", "state": "noticed" });
        let row = row_after(&hello(caps_with(Some(newer.clone()))));
        assert_eq!(row["update_wait"], newer, "a newer word: {row}");
    }
}
