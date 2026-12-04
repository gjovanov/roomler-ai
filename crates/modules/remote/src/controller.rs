// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! The controller's side of remote desktop (FR-69 P6): the `rc:*` frames a
//! browser tab sends over the user socket — the authz + consent-mode gate
//! for `rc:session.request`, the dispatch into the Hub, and the cross-pod
//! paths when the agent is homed on another pod (relay first, rehome
//! second). The host's user socket keeps the upgrade, the Hub registration
//! of the controller's sender and the pump; it hands each `rc:*` text frame
//! to [`handle_controller_frame`] with that sender, and treats a `false` as
//! "not ours".

use bson::oid::ObjectId;
use roomler_ai_mod_fleet::hub::{DispatchCtx, OrgPolicy, bounded_relays, named_devices};
use roomler_ai_mod_fleet::nudge::{note_agent_offline_evidence, spawn_agent_nudge};
use roomler_ai_remote_control::{
    models::{ConsentMode, RcOverlayMode},
    signaling::{ClientMsg, LocalRelayDescriptor, Role, ServerMsg},
};
use tracing::{debug, info, warn};

use crate::RemoteState;

/// One controller frame, with what the socket knows about the connection
/// that sent it.
pub struct ControllerFrame<'a> {
    pub user_id: ObjectId,
    /// The controller's display name (what the host's consent prompt shows).
    pub controller_name: &'a str,
    /// The Hub-registered sender for this browser connection: how replies
    /// and errors reach the tab.
    pub controller_tx: &'a roomler_ai_remote_control::session::ClientTx,
    /// The raw text frame (parsed here, not by the socket).
    pub text: &'a str,
    /// PR-1 rehome — the affinity key this connection dialed with (`None` =
    /// a key-less dial) and when it established.
    pub dialed_tid: Option<&'a str>,
    pub conn_established_ms: i64,
    /// PR-2 relay — the connection id the owner pod's proxy routes replies to.
    pub connection_id: &'a str,
}

/// FR-101 P4a — how many session requests one caller may send one device in a
/// minute. No legitimate client comes near it. The viewer's reconnect ladder
/// (250 ms doubling to a steady 8 s, `RC_RECONNECT_LADDER_MS`) asks about a
/// dozen times in its first minute, so this leaves room for several tabs at
/// once. A refusal still spends a slot (`RateLimiter::check`), so a caller who
/// keeps hammering stays refused for the window, and `rate_limited` is not a
/// code the viewer retries.
pub const SESSION_REQUESTS_PER_MINUTE: u32 = 60;

/// The whole controller path for one `rc:*` frame: the authz gate, the
/// session-request ceiling, then the dispatch. Returns `false` when the frame
/// was not an `rc:*` message at all
/// (the socket then runs its other arms); a denial is answered on the
/// controller's sender and counts as handled.
pub async fn handle_controller_frame(state: &RemoteState, frame: ControllerFrame<'_>) -> bool {
    // FR-52 P3c — an external-access login is not a session: it has its own
    // gates and never reaches the Hub. Before the authz gate below, which
    // would judge an outsider by a membership they do not have.
    if let Some(handled) = crate::extauth::intercept(state, &frame) {
        return handled;
    }
    // Authorization + consent-mode gate for `rc:session.request`
    // (self-control / admin / REMOTE_CONTROL + per-device allowlist +
    // quarantine). A non-request rc:* message resolves to `Ok(Prompt)` and
    // falls straight through to dispatch (the mode is unused for it). A
    // refusal answers with its own code ([`GateRefusal::frame`]).
    let authz = match resolve_session_authz(state, frame.user_id, frame.text).await {
        Ok(a) => a,
        Err(refusal) => {
            warn!(user_id = ?frame.user_id, reason = %refusal, "rc:session.request denied by authz gate");
            let _ = frame.controller_tx.try_send(refusal.frame());
            return true;
        }
    };
    // FR-101 P4a — the ceiling, checked AFTER the authz gate, as exec's is.
    // A refusal then names a caller who was allowed to ask at all, and a
    // caller who was not never spends a slot. Session requests ride the
    // control WS, which the per-IP HTTP governor never sees: without this a
    // signed-in caller could ask one device for sessions as fast as the socket
    // carries them, each a consent prompt in front of the person there.
    if let Ok(ClientMsg::SessionRequest { agent_id, .. }) =
        serde_json::from_str::<ClientMsg>(frame.text)
        && !state.session_request_limiter.check(
            frame.user_id,
            agent_id,
            SESSION_REQUESTS_PER_MINUTE,
        )
    {
        warn!(
            user_id = %frame.user_id,
            %agent_id,
            limit = SESSION_REQUESTS_PER_MINUTE,
            "rc:session.request refused: over the per-device ceiling"
        );
        let _ = frame.controller_tx.try_send(ServerMsg::Error {
            session_id: None,
            code: "rate_limited".to_string(),
            message: format!(
                "Too many session requests to this device: at most {SESSION_REQUESTS_PER_MINUTE} a \
                 minute. Wait a minute and connect again."
            ),
            open_nonce: None,
        });
        return true;
    }
    dispatch_controller_rc(
        state,
        frame.user_id,
        frame.controller_name,
        frame.controller_tx,
        frame.text,
        authz.mode,
        authz.override_reason,
        authz.input_mode,
        authz.tenant_name,
        authz.may_record,
        authz.rc_overlay,
        authz.session_policy,
        authz.max_duration,
        authz.idle_secs,
        authz.lock_on_end,
        authz.org_session_cap,
        frame.dialed_tid,
        frame.conn_established_ms,
        frame.connection_id,
    )
    .await
}

/// Route a parsed `rc:*` message coming from a controller browser tab.
/// Returns `true` if the message was handled, `false` if it wasn't rc:*.
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_controller_rc(
    state: &RemoteState,
    user_id: ObjectId,
    controller_name: &str,
    controller_tx: &roomler_ai_remote_control::session::ClientTx,
    text: &str,
    consent_mode: ConsentMode,
    override_reason: Option<String>,
    // P6 — the device's `AccessPolicy.input_mode` (resolved by the authz
    // gate alongside `consent_mode`); forwarded to the agent's arbiter.
    input_mode: Option<roomler_ai_remote_control::models::InputMode>,
    // Multi-org — the org name the host's consent prompt should name
    // (resolved by the same gate).
    tenant_name: Option<String>,
    // FR-85 P3 — may this controller record (resolved by the same gate)?
    may_record: bool,
    // #1882 — may the session use the overlay (the device's policy, resolved
    // by the same gate)? FR-128 — `auto` carries the gate's far-TURN hint.
    rc_overlay: RcOverlayMode,
    // FR-101 P2 — the org's session policy (resolved by the same gate).
    session_policy: OrgPolicy,
    // FR-101 P4b — the org's maximum session length (the same gate).
    max_duration: Option<std::time::Duration>,
    // P4b-2 — the idle limit, org's and device's (the same gate).
    idle_secs: Option<u32>,
    // FR-99 P3b — the device's lock ask (the same gate).
    lock_on_end: Option<roomler_ai_remote_control::models::LockOnEnd>,
    // FR-115 P3 — the device org's concurrent-session cap (the same gate).
    org_session_cap: Option<u32>,
    // PR-1 rehome direction inputs: the affinity key this conn DIALED
    // with (None = key-less legacy/racy dial) and when it established.
    dialed_tid: Option<&str>,
    conn_established_ms: i64,
    // PR-2 relay: this browser socket's connection id - the address the
    // owner pod's proxy pump routes replies back to.
    connection_id: &str,
) -> bool {
    let hub = &state.fleet.rc_hub;
    let Ok(parsed) = serde_json::from_str::<ClientMsg>(text) else {
        return false;
    };
    let is_session_request = matches!(&parsed, ClientMsg::SessionRequest { .. });
    // FR-162 P2 — a request marks its connection's seat before anything of it
    // is done, and the session it makes keeps the mark (`crate::seat`). On a
    // connection the budget ended first nothing is done and nothing answered:
    // its socket is closing. Until a session keeps it, the mark is held here,
    // through the probe and the relay below, and a refusal drops it as this
    // function returns.
    let mut mark = None;
    if is_session_request {
        match crate::seat::take(&state.core.socket_budget, user_id, connection_id) {
            crate::seat::Seat::Busy(m) => mark = m,
            crate::seat::Seat::Ended => {
                debug!(%user_id, connection_id, "rc:session.request not taken: the socket budget ended its connection");
                return true;
            }
        }
    }
    // FR-138 P1b-2 — the viewer's half of a held session, all of it inert at
    // window 0. Its rejoin is answered here, on the pod its socket reached
    // (`crate::rejoin`). A request first ends what it `replaces` and what is
    // held for this person on that device, before the org's slot below is
    // claimed. And an end the controller asks for of a session no hub here
    // holds is written to the row (`crate::row_end`); the hub's own dispatch
    // then finds nothing of it to end, as before.
    match &parsed {
        ClientMsg::SessionRejoin { session_id } => {
            let viewer = crate::rejoin::Viewer {
                user_id,
                name: controller_name,
                tx: controller_tx,
                connection_id,
            };
            crate::rejoin::rejoin(state, viewer, *session_id).await;
            return true;
        }
        ClientMsg::SessionRequest {
            agent_id, replaces, ..
        } => {
            crate::row_end::before_request(state, user_id, *agent_id, *replaces, controller_tx)
                .await;
        }
        ClientMsg::Terminate {
            session_id, reason, ..
        } => {
            crate::row_end::controller_end(state, user_id, *session_id, *reason).await;
        }
        _ => {}
    }
    // FR-115 P3b — on the pod that owns the device, the org's cap is a
    // cluster-wide slot, claimed here because the hub is synchronous: the
    // org's own sessions and the external ones run for it share one count.
    // A device on another pod is claimed for there, when the relay lands.
    let mut org_session_cap = org_session_cap;
    let mut slot = None;
    if let ClientMsg::SessionRequest { agent_id, .. } = &parsed
        && let Some(cap) = org_session_cap
        && crate::slots::enabled(state)
        && let Some(org) = hub.agent_org(*agent_id)
    {
        use crate::slots::SlotDecision;
        use roomler_core::cluster::session_slots::SlotScope;
        match crate::slots::claim(state, SlotScope::Org(org), user_id, *agent_id, cap).await {
            SlotDecision::Claimed(lease) => {
                slot = Some(lease);
                org_session_cap = None; // the slot IS the count
            }
            SlotDecision::Fallback => {}
            SlotDecision::Full {
                cap,
                holder_user,
                holder_agent,
            } => {
                let e = roomler_ai_remote_control::Error::OrgSessionLimit {
                    cap,
                    holder_user,
                    holder_agent,
                };
                let _ = controller_tx.try_send(ServerMsg::Error {
                    session_id: None,
                    code: error_code(&e).to_string(),
                    message: refusal_message(state, &e).await,
                    open_nonce: None,
                });
                return true;
            }
        }
    }
    let ctx = DispatchCtx {
        role: Role::Controller,
        user_id: Some(user_id),
        agent_id: None,
        controller_name: Some(controller_name.to_string()),
        controller_tx: Some(controller_tx.clone()),
        consent_mode,
        // PR-2: the relay needs its own copy after ctx takes this one.
        override_reason: override_reason.clone(),
        input_mode,
        tenant_name: tenant_name.clone(),
        may_record,
        rc_overlay,
        session_policy,
        max_duration,
        idle_secs,
        lock_on_end,
        org_session_cap,
        slot: slot.clone(),
    };
    // …and so does the cross-pod relay, for the same reason.
    let relay_tenant_name = tenant_name;
    let dispatched =
        crate::relay::dispatch(state, &ctx, parsed, text, connection_id, &mut mark).await;
    // FR-115 P3b — a slot the hub did not take (it refused, or coalesced the
    // request into a session that already exists) goes back now.
    if let Some(lease) = &slot {
        let created = hub.session_snapshot(lease.session).map(|_| lease.session);
        crate::slots::release_unused(state, lease, created).await;
    }
    if let Err(e) = dispatched {
        warn!(%user_id, %e, "rc:* dispatch failed (controller)");
        // C-2 rehome: a SessionRequest that missed the LOCAL hub while a
        // FOREIGN pod holds a fresh presence record is a cross-pod split,
        // not a real offline. Tell the controller which state it's in
        // (`agent_on_other_pod` → the UI force-redials its WS and retries
        // once) and nudge the owning pod to cycle the agent's WS if idle —
        // both ends then re-land at the current LB hash. Probe budget
        // 250 ms; on any probe failure fall through to the honest
        // `agent_offline`.
        if is_session_request
            && let roomler_ai_remote_control::error::Error::AgentOffline(agent_hex) = &e
            && let Some(redis) = &state.redis_pubsub
            && let Ok(Ok(Some(owner))) = tokio::time::timeout(
                std::time::Duration::from_millis(250),
                redis.agent_presence_foreign(agent_hex),
            )
            .await
        {
            note_agent_offline_evidence(state, agent_hex.clone(), "controller_session");
            roomler_core::cluster::metrics::bump(&roomler_core::cluster::metrics::RC_REHOME_TOTAL);
            let record = roomler_core::cluster::directory::OwnerRecord::parse(&owner);
            let owner_pod = record
                .as_ref()
                .map(|r| r.pod_id.clone())
                .unwrap_or_default();
            let agent_since_ms = record.map(|r| r.since_ms).unwrap_or(0);
            // PR-2 relay FIRST: make the cross-pod session WORK now;
            // convergence (controller re-key, or the agent's own next
            // natural reconnect) proceeds without user-visible errors.
            // No nudge on the relay path - an idle-nudge racing the
            // relayed create would tear the session it just built.
            if let Ok(frame_val) = serde_json::from_str::<serde_json::Value>(text) {
                // FR-162 P2 — the session is made on that pod: the mark this
                // request set is kept for the connection until its socket
                // ends (`crate::seat`).
                match crate::relay::relay_rc_frame(
                    state,
                    &owner_pod,
                    connection_id,
                    user_id,
                    controller_name,
                    consent_mode,
                    &override_reason,
                    input_mode,
                    &relay_tenant_name,
                    may_record,
                    rc_overlay,
                    session_policy,
                    max_duration,
                    idle_secs,
                    lock_on_end,
                    org_session_cap,
                    &frame_val,
                )
                .await
                {
                    Ok(None) => {
                        if let Some(mark) = mark.take() {
                            crate::seat::keep_relayed(
                                &state.rc_relay_marks,
                                connection_id,
                                controller_tx,
                                mark,
                            );
                        }
                        info!(
                            %user_id,
                            agent = %agent_hex,
                            %owner_pod,
                            "cross-pod rc miss: relayed to owner pod"
                        );
                        return true;
                    }
                    Ok(Some((code, message))) => {
                        // The owner's Hub answered authoritatively
                        // (agent_busy, permission_denied, ...) - same
                        // surface as a local dispatch failure.
                        let _ = controller_tx.try_send(ServerMsg::Error {
                            session_id: None,
                            code,
                            message,
                            open_nonce: None,
                        });
                        return true;
                    }
                    Err(failed) => {
                        // Relay unavailable - PR-1 path below. FR-162 P2 —
                        // with no answer from the owner, or a publish Redis
                        // failed, the owner may have made the session for
                        // this connection: the mark stays with it.
                        if failed != crate::relay::RelayFailed::NotSent
                            && let Some(mark) = mark.take()
                        {
                            crate::seat::keep_relayed(
                                &state.rc_relay_marks,
                                connection_id,
                                controller_tx,
                                mark,
                            );
                        }
                    }
                }
            }
            // PR-1 direction rule: only a correctly-keyed conn that is
            // provably NEWER than the agent's registration justifies
            // nudging the agent; every other shape means the CONTROLLER
            // is the mis-placed party (the 2026-08-04 incident) and a
            // nudge would bounce a correctly-homed, possibly busy agent.
            // One agent lookup for its tenant; on failure the helper
            // falls back to controller-moves (never nudge on doubt).
            let agent_tenant_hex = match ObjectId::parse_str(agent_hex) {
                Ok(aid) => state
                    .fleet
                    .agents
                    .base
                    .find_by_id(aid)
                    .await
                    .map(|a| a.tenant_id.to_hex())
                    .unwrap_or_default(),
                Err(_) => String::new(),
            };
            let direction = roomler_ai_mod_fleet::nudge::rehome_direction(
                dialed_tid,
                &agent_tenant_hex,
                conn_established_ms,
                agent_since_ms,
                state.settings.rc.rehome_direction_guard_ms,
            );
            match direction {
                roomler_ai_mod_fleet::nudge::RehomeDirection::ControllerMove { reason } => {
                    roomler_core::cluster::metrics::bump(
                        &roomler_core::cluster::metrics::RC_REHOME_CONTROLLER_TOTAL,
                    );
                    info!(
                        %user_id,
                        agent = %agent_hex,
                        %owner_pod,
                        ?dialed_tid,
                        reason,
                        "cross-pod rc miss: controller re-dials (nudge suppressed)"
                    );
                }
                roomler_ai_mod_fleet::nudge::RehomeDirection::NudgeAgent => {
                    info!(
                        %user_id,
                        agent = %agent_hex,
                        %owner_pod,
                        "cross-pod rc miss: agent judged parked; nudging owner pod"
                    );
                    spawn_agent_nudge(&state.fleet, owner_pod, agent_hex.clone());
                }
            }
            // Pod identity stays in server logs; the wire carries only
            // the actionable fact (the UI re-keys + redials on it).
            let _ = controller_tx.try_send(ServerMsg::Error {
                session_id: None,
                code: "agent_on_other_pod".to_string(),
                message: "device is homed on another pod; re-dial and retry".to_string(),
                open_nonce: None,
            });
            return true;
        }
        // PR-2: a session-scoped frame (answer / ice) whose session lives
        // on another pod - this conn relayed its create there. Forward it:
        // the owner holding the session dispatches; an owner that lost it
        // answers session_not_found, the honest surface either way. A
        // hang-up never errs here: `crate::relay::dispatch` relays it.
        if matches!(
            &e,
            roomler_ai_remote_control::error::Error::SessionNotFound(_)
        ) {
            let owners: Vec<String> = state
                .remote_rc_conns
                .get(connection_id)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default();
            if !owners.is_empty()
                && let Ok(frame_val) = serde_json::from_str::<serde_json::Value>(text)
            {
                let mut said = crate::relay::Scoped::default();
                for owner in owners {
                    match crate::relay::relay_rc_frame(
                        state,
                        &owner,
                        connection_id,
                        user_id,
                        controller_name,
                        consent_mode,
                        &override_reason,
                        input_mode,
                        &relay_tenant_name,
                        may_record,
                        rc_overlay,
                        session_policy,
                        max_duration,
                        idle_secs,
                        lock_on_end,
                        org_session_cap,
                        &frame_val,
                    )
                    .await
                    {
                        Ok(None) => return true,
                        Ok(Some(cm)) => said.refused(cm),
                        Err(failed) => said.failed(failed),
                    }
                }
                if let Some(refusal) = said.refusal(error_session_id(&e)) {
                    let _ = controller_tx.try_send(refusal);
                    return true;
                }
                // #3840: Redis lost it on the way and no owner refused it: no
                // word to the controller, whose timers recover a setup.
                if said.dropped(&frame_val) {
                    return true;
                }
            }
        }
        // Phase A-1 split-evidence probe for the remaining offline paths
        // (non-session-request messages, probe timeouts).
        if let roomler_ai_remote_control::error::Error::AgentOffline(agent_hex) = &e {
            note_agent_offline_evidence(state, agent_hex.clone(), "controller_session");
        }
        // Surface the failure to the controller so the UI can exit its
        // "Requesting session…" spinner instead of hanging. Best-effort —
        // the controller may already be closing.
        let message = refusal_message(state, &e).await;
        let _ = controller_tx.try_send(ServerMsg::Error {
            session_id: error_session_id(&e),
            code: error_code(&e).to_string(),
            message,
            open_nonce: None,
        });
    }
    true
}

/// The message a refused controller reads. `e.to_string()` for every error
/// but FR-115's session cap, where the hub hands over only ids: those become
/// who holds the slot and on which device, so the person asking can end
/// that session or upgrade. A lookup that fails falls back to the plain
/// sentence, never to an error of its own.
pub(crate) async fn refusal_message(
    state: &RemoteState,
    e: &roomler_ai_remote_control::Error,
) -> String {
    let roomler_ai_remote_control::Error::OrgSessionLimit {
        cap,
        holder_user,
        holder_agent,
    } = e
    else {
        return e.to_string();
    };
    let who = match ObjectId::parse_str(holder_user) {
        Ok(uid) => state
            .users
            .base
            .find_by_id(uid)
            .await
            .ok()
            .map(|u| u.display_name)
            .filter(|n| !n.trim().is_empty()),
        Err(_) => None,
    };
    let device = match ObjectId::parse_str(holder_agent) {
        Ok(aid) => state
            .fleet
            .agents
            .base
            .find_by_id(aid)
            .await
            .ok()
            .map(|a| a.display_name.unwrap_or(a.name))
            .filter(|n| !n.trim().is_empty()),
        Err(_) => None,
    };
    let at_a_time = if *cap == 1 {
        "one remote session at a time".to_string()
    } else {
        format!("{cap} remote sessions at a time")
    };
    let holder = match (who, device) {
        (Some(w), Some(d)) => format!("{w} is connected to {d} right now"),
        (Some(w), None) => format!("{w} is in a session right now"),
        (None, Some(d)) => format!("a session to {d} is open right now"),
        (None, None) => "a session is open right now".to_string(),
    };
    // A cap above one is Pro's, one per billed seat: it already has "one per
    // user", so the way past it is a session ending or Business.
    let way_out = if *cap == 1 {
        "End that session, or upgrade the plan for one remote session per user."
    } else {
        "End a session, or move to Business for sessions without a cap."
    };
    format!("Your organization's plan runs {at_a_time}, and {holder}. {way_out}")
}

/// Result of the session authz gate: the effective consent mode plus a VALIDATED
/// admin break-glass reason (Phase 5). `override_reason` is `Some` only when an
/// `ADMINISTRATOR` force-started a device they don't own with a non-empty reason
/// — in which case `mode` is `Auto` (consent skipped) and the Hub records an
/// `AdminOverride` audit.
pub struct SessionAuthz {
    pub mode: ConsentMode,
    pub override_reason: Option<String>,
    /// P6 — the device's `AccessPolicy.input_mode` (None = free default).
    pub input_mode: Option<roomler_ai_remote_control::models::InputMode>,
    /// Multi-org — display name of the organization this session happens in,
    /// so the host's consent prompt can say WHICH org is asking. Resolved
    /// from the agent row the gate already loads. `None` on the early-out
    /// paths (non-session-request, unknown agent) where no prompt follows.
    pub tenant_name: Option<String>,
    /// FR-85 P3 — may this controller RECORD the device's screen? The
    /// device's owner, an ADMINISTRATOR, or a holder of
    /// `RECORD_REMOTE_SCREEN` — and ⚠️ never under break-glass: that path
    /// forces `ConsentMode::Auto`, and a forced, unconsented session that
    /// could also record would be covert monitoring (docs §11.4). The hub
    /// strips `Permissions::RECORD` from the grant when this is false.
    pub may_record: bool,
    /// #1882 — the device's `AccessPolicy.rc_overlay`, resolved: may the
    /// session's ICE use the WireGuard overlay? Like `input_mode` it is the
    /// DEVICE's setting and rides every allowed outcome; `off` on the
    /// early-out paths, which never build a session. FR-128 — `auto` with the
    /// far-TURN hint for the device and the browser's own device, when the
    /// request names the latter.
    pub rc_overlay: RcOverlayMode,
    /// FR-101 P2 — the org's session policy for clipboard, files and audio,
    /// from the tenant row this gate already reads. It binds every
    /// controller, the owner and break-glass included (the hub decides what
    /// `ask` means for each). [`OrgPolicy::Unavailable`] on the early-out
    /// paths and when the row could not be read, so a database blip refuses
    /// the features instead of granting them on a guess.
    pub session_policy: OrgPolicy,
    /// FR-101 P4b — the org's maximum session length, from the same tenant
    /// row; every controller is bound by it. `None` when unset, on the
    /// early-out paths, and when the row could not be read: no limit, the
    /// behaviour from before it, rather than ending sessions on a guess.
    pub max_duration: Option<std::time::Duration>,
    /// FR-101 P4b-2 — the idle limit in seconds: the shorter of the org's
    /// (the same tenant row) and the device's own
    /// (`AccessPolicy::auto_terminate_idle_minutes`). The device keeps it.
    /// `None` when neither sets one and on the early-out paths; an unreadable
    /// tenant row leaves the device's own, never a guess at the org's.
    pub idle_secs: Option<u32>,
    /// FR-99 P3b — what the device's access policy asks of the session's end
    /// (`AccessPolicy::lock_on_end_ask`). It binds every controller, the
    /// owner and break-glass included: it describes the device, not who is
    /// asking. `None` when nothing is asked and on the early-out paths.
    pub lock_on_end: Option<roomler_ai_remote_control::models::LockOnEnd>,
    /// FR-115 P3 — how many remote sessions the device's org may run at once
    /// ([`org_session_cap_of`]), counted by the hub that owns the device. It
    /// binds every controller, the owner and break-glass included. `None`
    /// for an unlimited plan, with the kill switch off, on the early-out
    /// paths, and when the tenant row could not be read.
    pub org_session_cap: Option<u32>,
}

impl SessionAuthz {
    fn allow(mode: ConsentMode) -> Self {
        Self {
            mode,
            override_reason: None,
            input_mode: None,
            tenant_name: None,
            may_record: false,
            rc_overlay: RcOverlayMode::Off,
            session_policy: OrgPolicy::Unavailable,
            max_duration: None,
            idle_secs: None,
            lock_on_end: None,
            org_session_cap: None,
        }
    }
    fn allow_with_input(
        mode: ConsentMode,
        input_mode: Option<roomler_ai_remote_control::models::InputMode>,
        tenant_name: Option<String>,
        rc_overlay: RcOverlayMode,
        session_policy: OrgPolicy,
    ) -> Self {
        Self {
            mode,
            override_reason: None,
            input_mode,
            tenant_name,
            may_record: false,
            rc_overlay,
            session_policy,
            max_duration: None,
            idle_secs: None,
            lock_on_end: None,
            org_session_cap: None,
        }
    }
    /// FR-85 P3 — set whether this allowed controller may record.
    fn recording(mut self, may_record: bool) -> Self {
        self.may_record = may_record;
        self
    }
    /// FR-101 P4b — set the org's maximum session length and (P4b-2) the
    /// idle limit.
    fn limited(
        mut self,
        max_duration: Option<std::time::Duration>,
        idle_secs: Option<u32>,
    ) -> Self {
        self.max_duration = max_duration;
        self.idle_secs = idle_secs;
        self
    }
    /// FR-99 P3b — set the device's lock ask.
    fn lock_ask(
        mut self,
        lock_on_end: Option<roomler_ai_remote_control::models::LockOnEnd>,
    ) -> Self {
        self.lock_on_end = lock_on_end;
        self
    }
    /// FR-115 P3 — set the org's concurrent-session cap.
    fn capped(mut self, org_session_cap: Option<u32>) -> Self {
        self.org_session_cap = org_session_cap;
        self
    }
}

/// FR-115 P3 — an org's concurrent-session cap from its plan and billed seats
/// (Free: one; Pro: one per seat); `None` for an unlimited plan.
/// ESTABLISHED like the device cap: `plan_enforcement` does not soften it.
/// It landed with no org over it (the FR-115 census: peaks of four and three,
/// both on unlimited plans), so no grandfathering arises.
pub(crate) fn org_session_cap_of(t: &roomler_ai_db::models::Tenant) -> Option<u32> {
    let n = t.limits().max_concurrent_sessions;
    (n != u32::MAX).then_some(n)
}

/// FR-128 — the devices the browser runs on, by the hub's own precedence
/// (FR-121): probed descriptors win and name their devices, otherwise the
/// devices the request named. D8: every one whose relay the hub hands out
/// (P3b: one per agent on the browser's computer), not only the first. A
/// probe from an agent too old to say its id, or one that says garbage,
/// names nobody. Empty when nothing says, which leaves `auto` with no
/// far-TURN hint.
fn viewer_devices_of(
    probed: Option<LocalRelayDescriptor>,
    probed_also: Vec<LocalRelayDescriptor>,
    named: Option<ObjectId>,
    named_also: Vec<ObjectId>,
) -> Vec<ObjectId> {
    match (probed, named) {
        (Some(first), _) => {
            let mut devices: Vec<ObjectId> = Vec::new();
            for relay in bounded_relays(std::iter::once(first).chain(probed_also)) {
                if let Some(device) = relay
                    .agent_id
                    .as_deref()
                    .and_then(|hex| ObjectId::parse_str(hex).ok())
                    && !devices.contains(&device)
                {
                    devices.push(device);
                }
            }
            devices
        }
        (None, Some(first)) => named_devices(first, named_also),
        (None, None) => Vec::new(),
    }
}

/// FR-128 — how long the authz gate waits for the far-TURN hint. Past it the
/// hint is "not measured", which the agent reads as "it works": a slow read
/// costs the hint, never the session.
const FAR_TURN_HINT_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);

/// FR-128 — do both ends reach the far TURN over UDP, by their last
/// netcheck: the target, and the browser through its best device (D8)?
/// Asked of the hook registry, which `network` answers; `None` when nothing
/// is measured or no `network` is mounted.
async fn far_turn_hint(
    state: &RemoteState,
    tenant_id: ObjectId,
    target: ObjectId,
    viewers: &[ObjectId],
) -> Option<bool> {
    tokio::time::timeout(
        FAR_TURN_HINT_BUDGET,
        state.hooks.far_turn_udp(tenant_id, target, viewers),
    )
    .await
    .ok()
    .flatten()
}

/// Authorization + consent-mode gate for `rc:session.request` — the Hub can't
/// do this because the `remote_control` crate sits below `services` in the dep
/// graph and has no access to tenant roles. Returns `Ok(SessionAuthz)` for an
/// allowed request, or `Err(GateRefusal)` to DENY. A non-`SessionRequest` rc:* message
/// returns `Ok(allow(Prompt))` — those are intra-session and the mode is unused.
///
/// Layers (coarse→fine authz): quarantine → self-control → tenant capability
/// (`ADMINISTRATOR` / `REMOTE_CONTROL`) → per-agent allowlist (empty = no
/// per-device restriction). Consent mode: self-control → `Auto`; else the
/// device's `effective_consent_mode()`. **Break-glass (Phase 5):** an
/// `ADMINISTRATOR` who sends a non-empty `override_reason` for a device they
/// don't own gets `Auto` (consent skipped) + the reason carried through for the
/// `AdminOverride` audit.
pub async fn resolve_session_authz(
    state: &RemoteState,
    controller_user_id: ObjectId,
    text: &str,
) -> Result<SessionAuthz, GateRefusal> {
    use roomler_ai_db::models::role::permissions;
    use roomler_ai_remote_control::models::AgentStatus;

    let (agent_id, override_reason, viewer_devices) = match serde_json::from_str::<ClientMsg>(text)
    {
        Ok(ClientMsg::SessionRequest {
            agent_id,
            override_reason,
            local_relay,
            local_relay_from,
            local_relay_also,
            local_relay_from_also,
            ..
        }) => (
            agent_id,
            override_reason,
            viewer_devices_of(
                local_relay,
                local_relay_also,
                local_relay_from,
                local_relay_from_also,
            ),
        ),
        // Not a session request → the mode is unused; allow through.
        _ => return Ok(SessionAuthz::allow(ConsentMode::Prompt)),
    };

    // FR-163 — a session request is refused when its device's row is gone or
    // cannot be read; a read that fails decides nothing ([`device_read`]).
    let agent = device_read(
        state.fleet.agents.base.find_by_id(agent_id).await,
        |a| a.deleted_at.is_none(),
        agent_id,
    )?;

    if agent.status == AgentStatus::Quarantined {
        return Err(denied("device is quarantined; new sessions are blocked"));
    }

    // P6 — the device's input arbitration mode rides every allowed outcome.
    let input_mode = agent.access_policy.input_mode;
    // #1882 — and so does whether its sessions may use the overlay. FR-128 —
    // under `auto`, with the hint the agent decides a relayed mesh by.
    let rc_overlay = match agent.access_policy.rc_overlay_mode() {
        RcOverlayMode::Auto { .. } if !viewer_devices.is_empty() => RcOverlayMode::Auto {
            far_turn: far_turn_hint(state, agent.tenant_id, agent_id, &viewer_devices).await,
        },
        mode => mode,
    };
    // FR-99 P3b — and what its sessions ask of their end. The device takes
    // the stricter of this and its own setting, so it can only tighten.
    let lock_on_end = agent.access_policy.lock_on_end_ask();

    // Multi-org — the organization name the host's consent prompt will show.
    // One extra read, and only on a real session request (the early-outs above
    // never reach here). A failed lookup degrades the prompt to the agent's own
    // org label rather than failing the session.
    // The SAME read answers "is this org archived?", which must refuse the
    // session: an archived org stops acting (`routes::tenant::archive`).
    // A failed lookup degrades the prompt to the agent's own org label
    // rather than failing the session — it must not, however, be read as
    // "not archived" on a row we could not see, so only a successful read
    // can refuse.
    let tenant = state.tenants.base.find_by_id(agent.tenant_id).await.ok();
    if tenant.as_ref().is_some_and(|t| t.is_archived) {
        return Err(denied(
            "this organization is archived; new sessions are blocked",
        ));
    }
    // FR-101 P2 — the org's session policy, from the same read. A row we
    // could not see refuses the features rather than guessing they are on.
    let session_policy = match tenant.as_ref() {
        Some(t) => OrgPolicy::Read(crate::session_policy::wire(&t.settings.rc_session)),
        None => OrgPolicy::Unavailable,
    };
    // FR-101 P4b — and its maximum session length, if it set one.
    let max_duration = tenant
        .as_ref()
        .and_then(|t| t.settings.rc_limits.max_secs)
        .map(|secs| std::time::Duration::from_secs(u64::from(secs)));
    // P4b-2 — and its idle limit, held to the device's own when that one is
    // shorter: a device may tighten its org's limit, never loosen it. A row
    // we could not see leaves the device's own, never a guess at the org's.
    let idle_secs = roomler_ai_remote_control::models::stricter_idle_limit(
        tenant.as_ref().and_then(|t| t.settings.rc_limits.idle_secs),
        agent.access_policy.idle_limit_secs(),
    );
    // FR-115 P3 — the org's concurrent-session cap, from its plan and billed
    // seats; the hub that owns the device counts against it. A row we could
    // not see is no cap (never refuse on a guess), and `rc.org_session_cap`
    // is the kill switch. A server that sells no plans caps nobody
    // (`Core::plans_sold`: self-hosting is unlimited).
    let org_session_cap = if state.settings.rc.org_session_cap && state.plans_sold {
        tenant.as_ref().and_then(org_session_cap_of)
    } else {
        None
    };
    let tenant_name = tenant.map(|t| t.name);

    // Controlling your OWN device is always allowed. Whether it also
    // auto-consents is now the DEVICE's call (FR-27): `prompt_owner` unset —
    // every pre-FR-27 row, and the default — keeps the historical shortcut,
    // because unattended access to your own headless boxes is the common case
    // and prompting them asks a machine nobody is sitting at.
    //
    // ⚠️ This shortcut is why the consent picker looked broken. It short-circuits
    // BEFORE `effective_consent_mode()` is ever read, so on a fleet where one
    // person owns every device the setting had no observable effect at all —
    // and nothing on screen said so. The UI now labels it, and this flag is how
    // an owner opts into being asked (a shared workstation, or field-testing the
    // attended modes without a second account).
    //
    // FR-163 — owning the device admits its owner only while the owner is a
    // member of the device's org. An owner who is not one is answered as any
    // non-member is.
    let member = state
        .tenants
        .get_member_permissions(agent.tenant_id, controller_user_id)
        .await;
    let is_owner = agent.owner_user_id == controller_user_id;
    if crate::access::owner_admitted(is_owner, &member) {
        // FR-85 P3 — the owner may record their own device.
        return Ok(SessionAuthz::allow_with_input(
            agent.access_policy.owner_consent_mode(),
            input_mode,
            tenant_name,
            rc_overlay,
            session_policy,
        )
        .recording(true)
        .limited(max_duration, idle_secs)
        .lock_ask(lock_on_end)
        .capped(org_session_cap));
    }
    if is_owner
        && matches!(
            member,
            Err(roomler_ai_services::dao::base::DaoError::NotAMember)
        )
    {
        crate::access::refused(
            controller_user_id,
            agent_id,
            None,
            crate::access::Cause::MemberRemoved,
            "the device's owner is not a member of its organization",
        );
    }

    // The effective mode for an allowed non-owner controller (attended default).
    // FR-163 — a mode that asks the device's owner asks them only while they
    // are a member of the device's org (`access::consent_mode_for`).
    let mode = crate::access::consent_mode_for(
        state,
        agent.tenant_id,
        agent_id,
        agent.owner_user_id,
        agent.access_policy.effective_consent_mode(),
    )
    .await;

    // FR-163 — a membership read that fails decides nothing: the request is
    // refused as one whose access could not be checked ([`member_bits`]).
    let perms = member_bits(&member)?;
    if permissions::has(perms, permissions::ADMINISTRATOR) {
        // Phase 5 break-glass: an ADMINISTRATOR may SKIP consent, but only with a
        // non-empty reason. A blank/absent reason ⇒ the admin gets the device's
        // normal consent mode (no forced override).
        if let Some(reason) = override_reason.filter(|r| !r.trim().is_empty()) {
            return Ok(SessionAuthz {
                mode: ConsentMode::Auto,
                override_reason: Some(reason),
                input_mode,
                tenant_name,
                // ⚠️ FR-85 P3 — never record under break-glass (§11.4): the
                // consent was skipped, so recording would be covert.
                may_record: false,
                rc_overlay,
                // FR-101 P2 — the org's policy binds break-glass too; its
                // `Auto` keeps no `ask` feature, since nobody was asked.
                session_policy,
                // FR-101 P4b — and so does its maximum session length.
                max_duration,
                // P4b-2 — and the idle limit: an unattended forced session
                // left open is the forgotten session the limit exists for.
                idle_secs,
                // FR-99 P3b — and the lock ask: a forced session is the one
                // whose end most needs the screen locked behind it.
                lock_on_end,
                // FR-115 P3 — and the org's session cap: break-glass is a
                // session like any other, and the refusal names the session
                // holding the slot, which an ADMINISTRATOR can end.
                org_session_cap,
            });
        }
        return Ok(SessionAuthz::allow_with_input(
            mode,
            input_mode,
            tenant_name.clone(),
            rc_overlay,
            session_policy,
        )
        .recording(true)
        .limited(max_duration, idle_secs)
        .lock_ask(lock_on_end)
        .capped(org_session_cap));
    }
    if !permissions::has(perms, permissions::REMOTE_CONTROL) {
        return Err(denied(
            "you don't have permission to control others' devices",
        ));
    }
    // FR-85 P3 — past the ADMINISTRATOR branch, recording is its own grant.
    let may_record = permissions::has(perms, permissions::RECORD_REMOTE_SCREEN);

    // Per-agent allowlist. Empty ⇒ no per-device restriction (any operator may
    // request; consent is the real gate). Non-empty ⇒ user or a role must match.
    let policy = &agent.access_policy;
    if policy.allowed_user_ids.is_empty() && policy.allowed_role_ids.is_empty() {
        return Ok(SessionAuthz::allow_with_input(
            mode,
            input_mode,
            tenant_name.clone(),
            rc_overlay,
            session_policy,
        )
        .recording(may_record)
        .limited(max_duration, idle_secs)
        .lock_ask(lock_on_end)
        .capped(org_session_cap));
    }
    if policy.allowed_user_ids.contains(&controller_user_id) {
        return Ok(SessionAuthz::allow_with_input(
            mode,
            input_mode,
            tenant_name.clone(),
            rc_overlay,
            session_policy,
        )
        .recording(may_record)
        .limited(max_duration, idle_secs)
        .lock_ask(lock_on_end)
        .capped(org_session_cap));
    }
    // The roles the controller holds in the device's org NOW, as that org has
    // them: an id their row still lists for a role deleted since, or one of
    // another org, matches no allow-list entry. FR-163 — a read that fails
    // decides nothing: the request is refused as one whose access could not
    // be checked, never as a person off the allow-list.
    let role_ids = state
        .tenants
        .member_live_role_ids(agent.tenant_id, controller_user_id)
        .await
        .map_err(|e| GateRefusal::Unread(format!("the member's roles could not be read: {e}")))?;
    if policy.allowed_role_ids.iter().any(|r| role_ids.contains(r)) {
        return Ok(SessionAuthz::allow_with_input(
            mode,
            input_mode,
            tenant_name.clone(),
            rc_overlay,
            session_policy,
        )
        .recording(may_record)
        .limited(max_duration, idle_secs)
        .lock_ask(lock_on_end)
        .capped(org_session_cap));
    }
    Err(denied("you're not on this device's control allowlist"))
}
/// Stable short code for the wire. Exhaustive match so a new
/// `remote_control::Error` variant triggers a compile error here rather
/// than silently being reported as "internal".
pub fn error_code(e: &roomler_ai_remote_control::Error) -> &'static str {
    use roomler_ai_remote_control::Error::*;
    match e {
        AgentOffline(_) => "agent_offline",
        AgentNotFound(_) => "agent_not_found",
        AgentBusy => "agent_busy",
        // FR-115 P3 — a code of its own: the action is "end a session or
        // upgrade", not "the device is busy", and the viewer must not retry.
        OrgSessionLimit { .. } => "org_session_limit",
        SessionNotFound(_) => "session_not_found",
        BadPhase(_, _) => "bad_phase",
        ConsentDenied => "consent_denied",
        ConsentTimeout => "consent_timeout",
        PermissionDenied(_) => "permission_denied",
        BadMessage(_) => "bad_message",
        SendFailed => "send_failed",
        // Fleet RPC. Distinct codes because the operator actions differ:
        // "update the agent" vs "the device stopped answering".
        ExecUnsupported(_) => "exec_unsupported",
        ExecTimeout(_) => "exec_timeout",
        // FR-163 P2 — a Fleet RPC caller whose access ended.
        AccessEnded(_) => "permission_denied",
        Mongo(_) => "internal",
        Bson(_) => "internal",
        Json(_) => "internal",
    }
}

/// If the underlying error references a specific session, extract its id
/// so the controller UI can route the error to the right spinner instead
/// of assuming it's about the most recently attempted session.
fn error_session_id(e: &roomler_ai_remote_control::Error) -> Option<bson::oid::ObjectId> {
    use roomler_ai_remote_control::Error::*;
    match e {
        SessionNotFound(hex) => bson::oid::ObjectId::parse_str(hex).ok(),
        BadPhase(hex, _) => bson::oid::ObjectId::parse_str(hex).ok(),
        _ => None,
    }
}

/// FR-138 — what the gate a request runs says, run again at a resume: the
/// device's claim and the viewer's rejoin (spec §4.4). Three ways, so a read
/// that fails is never taken for a yes or a no (P1b-1's review, H1): a
/// session that is already running is neither resumed nor ended on a read
/// that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumeGate {
    /// Allowed, with what a claim arms again: the org's maximum length and
    /// its session cap.
    Allow {
        max_duration: Option<std::time::Duration>,
        org_session_cap: Option<u32>,
    },
    /// Refused: the device or its org is gone, quarantined or archived, or
    /// the person may no longer control the device.
    /// FR-163 — the cause, when the refusal is the person's: not a member of
    /// the device's org, or a member without the right
    /// ([`crate::access::Cause`]).
    Deny(String, Option<crate::access::Cause>),
    /// A read failed, so the gate decided nothing. The caller refuses the
    /// resume as `agent_disconnect` and writes nothing: the viewer's redial
    /// then runs the whole gate, consent included.
    Unknown(String),
}

/// One read the resume gate makes: a missing row (the device removed, the
/// org gone, the person no longer a member) is a refusal; any other failure
/// is no answer.
fn gate_read<T>(
    read: Result<T, roomler_ai_services::dao::base::DaoError>,
    missing: &str,
    what: &str,
) -> Result<T, ResumeGate> {
    use roomler_ai_services::dao::base::DaoError;
    match read {
        Ok(v) => Ok(v),
        Err(DaoError::NotFound | DaoError::NotAMember) => {
            Err(ResumeGate::Deny(missing.to_string(), None))
        }
        Err(e) => Err(ResumeGate::Unknown(format!("{what}: {e}"))),
    }
}

impl ResumeGate {
    /// FR-163 — the same answer, a refusal naming `cause`. Any other answer
    /// is left as it is.
    fn because(self, cause: crate::access::Cause) -> Self {
        match self {
            ResumeGate::Deny(why, _) => ResumeGate::Deny(why, Some(cause)),
            other => other,
        }
    }
}

/// FR-138 — the gate a new `rc:session.request` runs, run again for a
/// session `controller_user_id` already had on `agent_id`, a device of
/// `tenant_id` (spec §4.4, "The claim"; the rejoin, §4.5): the device live
/// in its org and not quarantined, the org there and not archived, and the
/// person a member of the device's org who owns the device, is an
/// ADMINISTRATOR, or holds `REMOTE_CONTROL` and is on the device's
/// allowlist (FR-163: owning it counts only for a member). The same decisions
/// as [`resolve_session_authz`] makes for a request. Consent is the one check
/// not re-run: the session is the one the device decided on.
pub(crate) async fn resume_gate(
    state: &RemoteState,
    controller_user_id: ObjectId,
    tenant_id: ObjectId,
    agent_id: ObjectId,
) -> ResumeGate {
    state
        .resume_gate_runs
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    access_decision(state, controller_user_id, tenant_id, agent_id).await
}

/// FR-163 — [`resume_gate`]'s decision, which each pod's access re-check and
/// the membership hooks also run (`crate::access`), uncounted. A refusal that
/// is the person's names its cause.
pub(crate) async fn access_decision(
    state: &RemoteState,
    controller_user_id: ObjectId,
    tenant_id: ObjectId,
    agent_id: ObjectId,
) -> ResumeGate {
    use crate::access::Cause;
    use roomler_ai_db::models::role::permissions;
    use roomler_ai_remote_control::models::AgentStatus;

    let agent = match gate_read(
        state
            .fleet
            .agents
            .find_live_in_tenant(tenant_id, agent_id)
            .await,
        "the device was removed",
        "the device could not be read",
    ) {
        Ok(a) => a,
        Err(gate) => return gate,
    };
    if agent.status == AgentStatus::Quarantined {
        return ResumeGate::Deny("the device is quarantined".to_string(), None);
    }
    let tenant = match gate_read(
        state.tenants.base.find_by_id(agent.tenant_id).await,
        "the organization is gone",
        "the organization could not be read",
    ) {
        Ok(t) => t,
        Err(gate) => return gate,
    };
    if tenant.is_archived {
        return ResumeGate::Deny("the organization is archived".to_string(), None);
    }
    let allow = ResumeGate::Allow {
        max_duration: tenant
            .settings
            .rc_limits
            .max_secs
            .map(|secs| std::time::Duration::from_secs(u64::from(secs))),
        org_session_cap: if state.settings.rc.org_session_cap && state.plans_sold {
            org_session_cap_of(&tenant)
        } else {
            None
        },
    };
    // FR-163 — owning the device counts only for a member of its org.
    let member = state
        .tenants
        .get_member_permissions(agent.tenant_id, controller_user_id)
        .await;
    if crate::access::owner_admitted(agent.owner_user_id == controller_user_id, &member) {
        return allow;
    }
    let perms = match gate_read(
        member,
        "no longer a member of the device's organization",
        "the membership could not be read",
    ) {
        Ok(p) => p,
        Err(gate) => return gate.because(Cause::MemberRemoved),
    };
    if permissions::has(perms, permissions::ADMINISTRATOR) {
        return allow;
    }
    if !permissions::has(perms, permissions::REMOTE_CONTROL) {
        return ResumeGate::Deny(
            "not allowed to control others' devices".to_string(),
            Some(Cause::RightRemoved),
        );
    }
    let policy = &agent.access_policy;
    if (policy.allowed_user_ids.is_empty() && policy.allowed_role_ids.is_empty())
        || policy.allowed_user_ids.contains(&controller_user_id)
    {
        return allow;
    }
    match gate_read(
        state
            .tenants
            .member_live_role_ids(agent.tenant_id, controller_user_id)
            .await,
        "no longer a member of the device's organization",
        "the member's roles could not be read",
    ) {
        Ok(roles) if policy.allowed_role_ids.iter().any(|r| roles.contains(r)) => allow,
        Ok(_) => ResumeGate::Deny(
            "not on the device's control allowlist".to_string(),
            Some(Cause::RightRemoved),
        ),
        Err(gate) => gate.because(Cause::MemberRemoved),
    }
}

/// Why [`resolve_session_authz`] refused a session request. Each refusal
/// answers the controller with its own code ([`GateRefusal::frame`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateRefusal {
    /// The person may not control the device: `permission_denied`, with the
    /// sentence they read.
    Denied(String),
    /// FR-163 — the device's row is gone, or was never there: the answer a
    /// device the hub does not hold gets (`agent_offline`).
    NoDevice(ObjectId),
    /// FR-163 — a read the gate needs failed: `internal`, with
    /// [`ACCESS_UNCHECKED`]. The read decides nothing. What failed, and the
    /// database's words, go to the server's line only.
    Unread(String),
}

/// FR-163 — what a controller reads when a read its request needs failed.
pub const ACCESS_UNCHECKED: &str =
    "Your access to this device could not be checked just now. Try again in a moment.";

impl GateRefusal {
    /// The `rc:error` the controller reads.
    pub fn frame(&self) -> ServerMsg {
        let (code, message) = match self {
            GateRefusal::Denied(why) => ("permission_denied", why.clone()),
            GateRefusal::NoDevice(agent_id) => {
                let e = roomler_ai_remote_control::Error::AgentOffline(agent_id.to_hex());
                (error_code(&e), e.to_string())
            }
            GateRefusal::Unread(_) => ("internal", ACCESS_UNCHECKED.to_string()),
        };
        ServerMsg::Error {
            session_id: None,
            code: code.to_string(),
            message,
            open_nonce: None,
        }
    }
}

/// The server's line for a refusal.
impl std::fmt::Display for GateRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GateRefusal::Denied(why) => f.write_str(why),
            GateRefusal::NoDevice(agent_id) => write!(f, "device {agent_id} has no live row"),
            GateRefusal::Unread(what) => f.write_str(what),
        }
    }
}

fn denied(why: &str) -> GateRefusal {
    GateRefusal::Denied(why.to_string())
}

/// FR-163 — the request gate's read of the device row. A live row is read
/// on. A row that is gone, never there or removed, is refused with the answer
/// a device the hub does not hold gets. A read that fails is refused as one
/// whose access could not be checked, and decides nothing. Pure: the unit
/// cells hand it any answer.
fn device_read<T>(
    read: Result<T, roomler_ai_services::dao::base::DaoError>,
    live: impl Fn(&T) -> bool,
    agent_id: ObjectId,
) -> Result<T, GateRefusal> {
    use roomler_ai_services::dao::base::DaoError;
    match read {
        Ok(row) if live(&row) => Ok(row),
        Ok(_) | Err(DaoError::NotFound) => Err(GateRefusal::NoDevice(agent_id)),
        Err(e) => Err(GateRefusal::Unread(format!(
            "the device could not be read: {e}"
        ))),
    }
}

/// FR-163 — a controller's permissions in the device's org, from the
/// membership read. A person who is not a member holds none. A read that
/// fails decides nothing: it is refused as one whose access could not be
/// checked, never as a person without the right. Pure: the unit cells hand
/// it any answer.
fn member_bits(
    member: &Result<u64, roomler_ai_services::dao::base::DaoError>,
) -> Result<u64, GateRefusal> {
    use roomler_ai_services::dao::base::DaoError;
    match member {
        Ok(bits) => Ok(*bits),
        Err(DaoError::NotAMember) => Ok(0),
        Err(e) => Err(GateRefusal::Unread(format!(
            "the membership could not be read: {e}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomler_ai_remote_control::signaling::LOCAL_RELAYS_MAX;

    /// FR-138 (P1b-1's review, H1) — the resume gate's reads: a row that is
    /// not there (the device removed, the org gone, the person not a member)
    /// refuses; any other failure decides nothing, so a database that cannot
    /// answer neither resumes a session nor ends a healthy one.
    #[test]
    fn a_resume_gate_read_refuses_a_missing_row_and_decides_nothing_on_a_failure() {
        use roomler_ai_services::dao::base::DaoError;
        assert_eq!(gate_read(Ok::<u8, DaoError>(7), "gone", "read"), Ok(7));
        for missing in [DaoError::NotFound, DaoError::NotAMember] {
            assert_eq!(
                gate_read::<u8>(Err(missing), "gone", "read"),
                Err(ResumeGate::Deny("gone".to_string(), None))
            );
        }
        // FR-163 — a refusal that is the person's names its cause; an answer
        // that decided nothing stays one.
        assert_eq!(
            ResumeGate::Deny("gone".to_string(), None).because(crate::access::Cause::MemberRemoved),
            ResumeGate::Deny(
                "gone".to_string(),
                Some(crate::access::Cause::MemberRemoved)
            )
        );
        assert_eq!(
            ResumeGate::Unknown("read".to_string()).because(crate::access::Cause::RightRemoved),
            ResumeGate::Unknown("read".to_string())
        );
        for failed in [
            DaoError::Validation("x".into()),
            DaoError::Forbidden("x".into()),
            DaoError::Conflict("x".into()),
        ] {
            assert!(matches!(
                gate_read::<u8>(Err(failed), "gone", "read"),
                Err(ResumeGate::Unknown(_))
            ));
        }
    }

    /// FR-163 — a session request is refused when its device's row is gone
    /// or cannot be read; a read that fails decides nothing. A row here is
    /// whether it was removed.
    #[test]
    fn a_request_is_refused_when_its_device_row_is_gone_or_cannot_be_read() {
        use roomler_ai_services::dao::base::DaoError;
        let live = |removed: &bool| !*removed;
        let id = ObjectId::new();
        assert_eq!(
            device_read(Ok::<bool, DaoError>(false), live, id),
            Ok(false)
        );

        // Gone, removed or never there: the answer a device the hub does not
        // hold gets, word for word.
        let offline = roomler_ai_remote_control::Error::AgentOffline(id.to_hex());
        for gone in [Ok(true), Err(DaoError::NotFound)] {
            let refusal = device_read(gone, live, id).unwrap_err();
            assert_eq!(refusal, GateRefusal::NoDevice(id));
            let ServerMsg::Error {
                session_id,
                code,
                message,
                open_nonce,
            } = refusal.frame()
            else {
                panic!("a refusal answers rc:error");
            };
            assert!(session_id.is_none() && open_nonce.is_none());
            assert_eq!(code, error_code(&offline));
            assert_eq!(code, "agent_offline");
            assert_eq!(message, offline.to_string());
        }

        // A read that fails: refused as one whose access could not be
        // checked. The database's words reach the server's line only.
        for failed in [
            DaoError::Validation("db words".into()),
            DaoError::Forbidden("db words".into()),
            DaoError::Conflict("db words".into()),
        ] {
            let refusal = device_read::<bool>(Err(failed), live, id).unwrap_err();
            assert!(matches!(refusal, GateRefusal::Unread(_)), "{refusal:?}");
            assert!(refusal.to_string().contains("db words"));
            let ServerMsg::Error { code, message, .. } = refusal.frame() else {
                panic!("a refusal answers rc:error");
            };
            assert_eq!(code, "internal");
            assert_eq!(message, ACCESS_UNCHECKED);
        }

        // A person the gate does not admit reads the gate's own sentence.
        let ServerMsg::Error { code, message, .. } = denied("not yours").frame() else {
            panic!("a refusal answers rc:error");
        };
        assert_eq!(
            (code.as_str(), message.as_str()),
            ("permission_denied", "not yours")
        );
    }

    /// FR-163 — the permissions a session request is decided on: a member's
    /// mask, none for a person who is not a member, and a membership read
    /// that fails decides nothing. It is refused as one whose access could not
    /// be checked, with the device read's answer, never `permission_denied`.
    #[test]
    fn a_membership_read_that_fails_is_refused_as_unchecked() {
        use roomler_ai_services::dao::base::DaoError;
        assert_eq!(member_bits(&Ok(0b1010)), Ok(0b1010));
        assert_eq!(member_bits(&Err(DaoError::NotAMember)), Ok(0));
        for failed in [
            DaoError::Validation("db words".into()),
            DaoError::Forbidden("db words".into()),
            DaoError::Conflict("db words".into()),
        ] {
            let refusal = member_bits(&Err(failed)).unwrap_err();
            assert!(matches!(refusal, GateRefusal::Unread(_)), "{refusal:?}");
            assert!(refusal.to_string().contains("db words"));
            let ServerMsg::Error { code, message, .. } = refusal.frame() else {
                panic!("a refusal answers rc:error");
            };
            assert_eq!(
                (code.as_str(), message.as_str()),
                ("internal", ACCESS_UNCHECKED)
            );
        }
    }

    fn probed(agent_id: Option<String>) -> LocalRelayDescriptor {
        relay_at("100.64.0.9", agent_id)
    }

    fn relay_at(overlay_ip: &str, agent_id: Option<String>) -> LocalRelayDescriptor {
        LocalRelayDescriptor {
            turn_port: 47989,
            overlay_ip: overlay_ip.into(),
            username: "1700000600:uid".into(),
            credential: "abcd1234".into(),
            agent_id,
        }
    }

    /// FR-128 — the far-TURN hint asks about the devices whose relays the hub
    /// hands out: probed descriptors' own devices win over named ones, as
    /// they do in the hub (FR-121). A probe from an agent too old to say its
    /// id, or one that says garbage, names nobody rather than the named
    /// device, whose relay the hub will not use.
    #[test]
    fn the_viewer_devices_follow_the_hubs_precedence() {
        let (mine, named) = (ObjectId::new(), ObjectId::new());
        let of = |probed: Option<LocalRelayDescriptor>, named: Option<ObjectId>| {
            viewer_devices_of(probed, Vec::new(), named, Vec::new())
        };
        assert_eq!(of(None, Some(named)), vec![named]);
        assert!(of(None, None).is_empty());
        assert_eq!(
            of(Some(probed(Some(mine.to_hex()))), Some(named)),
            vec![mine]
        );
        assert!(of(Some(probed(None)), Some(named)).is_empty());
        assert!(of(Some(probed(Some("not-hex".into()))), None).is_empty());
    }

    /// FR-128 D8 — every device of the browser's computer counts, in the
    /// hub's order, each once, at most [`LOCAL_RELAYS_MAX`]: NEO16 runs a
    /// Windows agent and a WSL agent, and either one can answer the probe
    /// first.
    #[test]
    fn every_device_the_browser_runs_on_counts() {
        let (windows, wsl, other) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        assert_eq!(
            viewer_devices_of(
                Some(relay_at("100.64.0.33", Some(wsl.to_hex()))),
                vec![
                    relay_at("100.64.0.2", Some(windows.to_hex())),
                    relay_at("100.64.0.40", None),
                ],
                None,
                Vec::new(),
            ),
            vec![wsl, windows]
        );
        assert_eq!(
            viewer_devices_of(
                Some(relay_at("100.64.0.40", None)),
                vec![relay_at("100.64.0.2", Some(windows.to_hex()))],
                None,
                Vec::new(),
            ),
            vec![windows],
            "a first relay too old to name its device no longer hides the rest"
        );
        assert_eq!(
            viewer_devices_of(None, Vec::new(), Some(wsl), vec![windows, wsl]),
            vec![wsl, windows]
        );
        assert_eq!(
            viewer_devices_of(
                Some(relay_at("100.64.0.2", Some(windows.to_hex()))),
                Vec::new(),
                Some(other),
                vec![wsl],
            ),
            vec![windows],
            "beside a probe, the named devices do not count: the hub uses no relay of theirs"
        );
        let many: Vec<ObjectId> = (0..LOCAL_RELAYS_MAX + 2).map(|_| ObjectId::new()).collect();
        assert_eq!(
            viewer_devices_of(None, Vec::new(), Some(many[0]), many[1..].to_vec()),
            many[..LOCAL_RELAYS_MAX].to_vec()
        );
    }
}
