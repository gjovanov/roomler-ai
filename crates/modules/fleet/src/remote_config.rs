// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! `PUT /api/tenant/{tenant_id}/agent/{agent_id}/desired-config` — record the
//! device config an operator wants, for the agent to reconcile when it next
//! connects, and nudge it now if it is connected. Step 2 of
//! `docs/remote-config.md`.
//!
//! This route writes an INTENT, never a fact. The device is free to ignore it
//! (and does, unless it has opted in via `remote_config_enabled`), so nothing
//! here may be read back as "this device has exec on".

use axum::{
    Json,
    extract::{Path, State},
};
use bson::{DateTime, oid::ObjectId};
use roomler_ai_db::models::role::permissions;
use roomler_ai_remote_control::models::{DesiredConfig, parse_pushed_tribool, pushed_tribool_wire};
use roomler_ai_services::dao::base::DaoError;
use serde::{Deserialize, Serialize};

use roomler_core::{ApiError, extractors::auth::AuthUser};

use crate::FleetState;

#[derive(Debug, Deserialize)]
pub struct DesiredConfigBody {
    #[serde(default)]
    pub exec_enabled: Option<bool>,
    #[serde(default)]
    pub ssh_enabled: Option<bool>,
    #[serde(default)]
    pub ssh_authorized_keys: Option<Vec<String>>,
    #[serde(default)]
    pub ssh_account_mode: Option<String>,
    #[serde(default)]
    pub ssh_port: Option<u16>,
    #[serde(default)]
    pub encoder_cells_deny: Option<String>,
    #[serde(default)]
    pub fps_deny: Option<String>,
    /// FR-130 P1b — `on`, `off`, or blank (back to the device's default).
    #[serde(default)]
    pub color_description: Option<String>,
    /// FR-132 P1 — `name:gpu` entries, `none`, or blank (clear the device's
    /// key). Passed on unread, as the two denylists above are.
    #[serde(default)]
    pub zero_copy_deny: Option<String>,
    /// FR-135 §7.1 — media path names a session must run on their old code,
    /// `none`, or blank (clear the device's key). Passed on unread, as the
    /// denylists are: the device ignores a name its build does not know.
    #[serde(default)]
    pub rc_media_legacy: Option<String>,
    /// Every other key in the body, kept only to be refused if it is a device
    /// owner's ([`names_a_device_owned_key`], [`DeviceSwitch::named_in`]).
    /// Dropped silently, such a key would answer 200 as if the push had taken.
    /// Never stored or logged.
    #[serde(flatten)]
    pub rest: std::collections::BTreeMap<String, serde_json::Value>,
}

/// ⚠️ `desired` is the SAME projection the listing returns
/// ([`DesiredConfigView`]), not the stored model.
///
/// Returning the model here shipped `{"$oid": …}` / `{"$date": …}` extended
/// JSON — measured against prod on 2026-08-24 — while `GET …/agent` returned
/// hex + RFC3339 for the identical object. The client keeps the WRITE's answer
/// in its store, so its `updated_at` was an object where its own type said
/// string. A write and a read must not describe one object two ways.
///
/// [`DesiredConfigView`]: crate::agent::DesiredConfigView
#[derive(Debug, Serialize)]
pub struct DesiredConfigResponse {
    pub revision: u64,
    pub desired: crate::agent::DesiredConfigView,
}

/// Why a desired-config write was refused. Enumerated rather than stringly
/// typed for the same reason `SshDenyReason` is: every arm has to be auditable,
/// and a refusal nobody can query is a refusal nobody will notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDenyReason {
    /// Not a member, or missing `MANAGE_AGENTS`.
    NotDeviceAdmin,
    /// Asked to change exec without holding `EXEC_DEVICE`.
    CannotGrantExec,
    /// Asked to change SSH without holding `SSH_DEVICE`.
    CannotGrantSsh,
    /// FR-52 — the body names an `external_*` key, which no server may push.
    DeviceOwnedKey,
    /// FR-135 §7.1, FR-138 — the body names one of the device's own switches,
    /// which no server may push. All share one code; the words name the key.
    DeviceOwnedSwitch(DeviceSwitch),
}

/// A switch that is the device's own: each turns new code on, which is the
/// device's decision or a release's, so no server may push it. A body naming
/// one is refused by the switch's WHOLE name ([`DeviceSwitch::named_in`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceSwitch {
    /// FR-135 §7.1 — `rc_media_canary`, a media path's new code on early. It
    /// shares no prefix with the pushable `rc_media_legacy`.
    MediaCanary,
    /// FR-138 — `rc_sessions_survive_reattach`, a live session kept through
    /// the loss of the control socket. The server stages the fleet through
    /// its resume scope instead.
    SessionsSurviveReattach,
    /// FR-158 P3a — `tunnel_sessions_survive_reattach`, a live tunnel session
    /// kept through the loss of the control socket. The server stages the
    /// fleet through the same resume scope.
    TunnelSessionsSurviveReattach,
}

impl DeviceSwitch {
    const ALL: [Self; 3] = [
        Self::MediaCanary,
        Self::SessionsSurviveReattach,
        Self::TunnelSessionsSurviveReattach,
    ];

    /// The switch's key in the device's config.
    pub fn key(self) -> &'static str {
        match self {
            Self::MediaCanary => "rc_media_canary",
            Self::SessionsSurviveReattach => "rc_sessions_survive_reattach",
            Self::TunnelSessionsSurviveReattach => "tunnel_sessions_survive_reattach",
        }
    }

    /// The switch a body names, by equality: a key that only starts like one,
    /// or that one only starts like, is not it.
    fn named_in(rest: &std::collections::BTreeMap<String, serde_json::Value>) -> Option<Self> {
        Self::ALL.into_iter().find(|s| rest.contains_key(s.key()))
    }
}

impl ConfigDenyReason {
    pub fn wire(self) -> &'static str {
        match self {
            Self::NotDeviceAdmin => "not_device_admin",
            Self::CannotGrantExec => "cannot_grant_exec",
            Self::CannotGrantSsh => "cannot_grant_ssh",
            Self::DeviceOwnedKey => "device_owned_key",
            Self::DeviceOwnedSwitch(_) => "device_owned_switch",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::NotDeviceAdmin => "Missing MANAGE_AGENTS permission",
            Self::CannotGrantExec => {
                "Enabling exec on a device requires EXEC_DEVICE — you cannot open a door you \
                 cannot walk through"
            }
            Self::CannotGrantSsh => {
                "Changing SSH access on a device requires SSH_DEVICE — you cannot open a door \
                 you cannot walk through"
            }
            Self::DeviceOwnedKey => {
                "External access is the device owner's to set, on the device: no server can \
                 push an external_* key"
            }
            Self::DeviceOwnedSwitch(DeviceSwitch::MediaCanary) => {
                "rc_media_canary turns a media path's new code on early, which is the \
                 device's decision or a release's: no server can push it"
            }
            Self::DeviceOwnedSwitch(DeviceSwitch::SessionsSurviveReattach) => {
                "rc_sessions_survive_reattach keeps a live remote session through the loss \
                 of the device's control socket, which is the device's decision or a \
                 release's: no server can push it"
            }
            Self::DeviceOwnedSwitch(DeviceSwitch::TunnelSessionsSurviveReattach) => {
                "tunnel_sessions_survive_reattach keeps a device's live tunnel sessions \
                 through the loss of its control socket, which is the device's decision or \
                 a release's: no server can push it"
            }
        }
    }
}

/// The whole policy, as one pure function so it can be tested without a
/// database and so every refusal has exactly one place to come from.
///
/// `MANAGE_AGENTS` alone is NOT enough. Enabling exec or SSH on a device is
/// *granting a power*, and #600/#605 established the rule that governs
/// granting: **you cannot grant a permission you do not hold.** An admin who
/// lacks `EXEC_DEVICE` must not be able to open exec on a fleet device for
/// somebody else — that is the same escalation those PRs closed, one level of
/// indirection away.
///
/// Both bits are deliberately absent from `DEFAULT_ADMIN`, which is what makes
/// this a real constraint rather than a formality. `ADMINISTRATOR` bypasses, as
/// everywhere else.
pub fn decide(
    caller_permissions: u64,
    current: &DesiredConfig,
    requested: &DesiredConfig,
) -> Result<(), ConfigDenyReason> {
    if !permissions::has(caller_permissions, permissions::MANAGE_AGENTS) {
        return Err(ConfigDenyReason::NotDeviceAdmin);
    }
    // An UNCHANGED family is not a grant, and #600's `check_grant` says so in
    // the same words: it gates `requested & !current & !held` — only bits being
    // ADDED. Without this carve-out the two grant bits stop composing, which is
    // the whole reason they are separate: on a device where one admin manages
    // exec, an `SSH_DEVICE`-only admin cannot edit SSH at all, because the
    // request necessarily re-states the exec field it must not drop. (Omitting
    // it is not an option — an absent key means UNMANAGED, so a partial body
    // would silently delete the other admin's setting.)
    //
    // Deliberately equality, not an escalation analysis. "Is `["A"]` → `["A",
    // "B"]` a grant?" has an obvious answer and "is `console_user` → `daemon`?"
    // does too, but the general form is a per-field judgement call and getting
    // one wrong opens a hole. Byte-identical is unambiguous, and it is exactly
    // the case that was blocked.
    if !requested.same_exec_as(current)
        && requested.touches_exec()
        && !permissions::has(caller_permissions, permissions::EXEC_DEVICE)
    {
        return Err(ConfigDenyReason::CannotGrantExec);
    }
    if !requested.same_ssh_as(current)
        && requested.touches_ssh()
        && !permissions::has(caller_permissions, permissions::SSH_DEVICE)
    {
        return Err(ConfigDenyReason::CannotGrantSsh);
    }
    Ok(())
}

/// FR-52 — does a desired-config body name an `external_*` key?
///
/// [`DesiredConfig`] cannot hold one (`no_external_key_is_server_pushable_via_desired_config`),
/// so nothing here could reach a device either way. This is the honest answer
/// to whoever asked: gate 3 is the device owner's opt-in, and a 200 would say a
/// push took that never will. The prefix, not a list: the key that matters is
/// the one added after this was written.
fn names_a_device_owned_key(rest: &std::collections::BTreeMap<String, serde_json::Value>) -> bool {
    rest.keys().any(|k| k.starts_with("external_"))
}

/// FR-130 P1b — a pushed tribool, spelled the one way the device and the
/// dialog read it (`on`, `off`, or blank to clear the device's key), or a 400
/// naming the key. The words `roomler config set` takes are accepted too.
///
/// Unlike the two denylists, which the server passes on unread, a tribool has
/// three meaningful values and nothing else: there is no entry for a device
/// to skip while it applies the rest of the value.
fn pushed_tribool(key: &str, v: &str) -> Result<String, ApiError> {
    parse_pushed_tribool(v)
        .map(|b| pushed_tribool_wire(b).to_string())
        .map_err(|e| ApiError::BadRequest(format!("{key}: {e}")))
}

/// FR-132 P1b — tell a connected device about a save now, with the frame the
/// connect path sends, so a kill switch does not wait for the socket to drop.
///
/// Called after the document is stored, which is what makes a miss harmless: a
/// device that connects at any point after that reads this revision. Best
/// effort for the same reason. Reconcile-on-connect is still what a device
/// converges by, so a lost nudge costs only the wait for it, and nothing here
/// changes what the device will accept: gate 4 is its own to keep, and the
/// report still comes back over its socket.
///
/// Local first; the ctrl lane covers a device homed on another pod, as for a
/// cross-org join. Only "not on this pod" goes that way: a connection that
/// does not read the frame says so here as it does on every connect.
async fn nudge_connected_device(
    state: &FleetState,
    tenant_id: ObjectId,
    agent_id: ObjectId,
    desired: &DesiredConfig,
) {
    // The connect path's rule: a cleared form is nothing to reconcile.
    if desired.is_empty() {
        return;
    }
    match state
        .rc_hub
        .push_desired_config(agent_id, tenant_id, desired.clone())
    {
        Err(roomler_ai_remote_control::error::Error::AgentOffline(_)) => {
            let desired = match serde_json::to_value(desired) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(%e, "desired config did not serialise for the ctrl lane");
                    return;
                }
            };
            crate::ctrl::publish_rc_ctrl(
                state,
                "config_push",
                serde_json::json!({
                    "agent_id": agent_id.to_hex(),
                    "tenant_id": tenant_id.to_hex(),
                    "desired": desired,
                }),
            )
            .await;
        }
        Err(e) => {
            tracing::info!(agent = %agent_id, %e, "desired config not pushed on save");
        }
        Ok(()) => {}
    }
}

pub async fn set_desired_config(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path((tenant_id, agent_id)): Path<(String, String)>,
    Json(body): Json<DesiredConfigBody>,
) -> Result<Json<DesiredConfigResponse>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;
    let aid = ObjectId::parse_str(&agent_id)
        .map_err(|_| ApiError::BadRequest("Invalid agent_id".to_string()))?;
    // FR-130 P1b — a word no device can read is a malformed body, refused
    // before anything is decided, as a mistyped field is. Recorded, it would
    // leave the device's key as it is, and the device would report the push
    // applied.
    let color_description = body
        .color_description
        .as_deref()
        .map(|v| pushed_tribool("color_description", v))
        .transpose()?;
    // FR-135 §7.1 — the same for the media-path list's SHAPE: a typo would be
    // written, reported applied, and read by the device as no entry at all.
    // The names are the device build's own, so a later phase's name passes.
    if let Some(v) = body.rc_media_legacy.as_deref() {
        roomler_ai_remote_control::models::check_media_path_list(v)
            .map_err(|e| ApiError::BadRequest(format!("rc_media_legacy: {e}")))?;
    }

    // Membership first: `get_member_permissions` is the membership check too,
    // so a non-member never reaches the policy below.
    let perms = state
        .tenants
        .get_member_permissions(tid, auth.user_id)
        .await?;

    // Tenant-scoped, so an agent id from another org is a 404 rather than a
    // cross-tenant read — and LIVE, so a removed device's tombstone cannot
    // keep taking configuration intents nothing will ever reconcile (#1821).
    let agent = state.agents.find_live_in_tenant(tid, aid).await?;

    let requested = DesiredConfig {
        exec_enabled: body.exec_enabled,
        ssh_enabled: body.ssh_enabled,
        ssh_authorized_keys: body.ssh_authorized_keys,
        ssh_account_mode: body.ssh_account_mode,
        ssh_port: body.ssh_port,
        encoder_cells_deny: body.encoder_cells_deny,
        fps_deny: body.fps_deny,
        color_description,
        zero_copy_deny: body.zero_copy_deny,
        rc_media_legacy: body.rc_media_legacy,
        revision: agent.desired_config.revision + 1,
        updated_by: Some(auth.user_id),
        updated_at: Some(DateTime::now()),
    };

    // ONE call site records both arms. `decide` returning a Result rather than
    // a bool is what makes "a new refusal that forgets to audit itself"
    // unrepresentable — the same shape as `agent_ssh::dispatch`.
    let verdict = decide(perms, &agent.desired_config, &requested).and_then(|()| {
        if names_a_device_owned_key(&body.rest) {
            Err(ConfigDenyReason::DeviceOwnedKey)
        } else if let Some(switch) = DeviceSwitch::named_in(&body.rest) {
            // FR-135 §7.1, FR-138 — by WHOLE name: `rc_media_canary` shares no
            // prefix with the pushable `rc_media_legacy`, and a 200 would say a
            // push took that never will.
            Err(ConfigDenyReason::DeviceOwnedSwitch(switch))
        } else {
            Ok(())
        }
    });
    if let Err(e) = state
        .config_audit
        .record(
            tid,
            aid,
            auth.user_id,
            &requested,
            verdict.as_ref().err().map(|r| r.wire()),
        )
        .await
    {
        // Best-effort, exactly like ssh_audit: an audit insert must never be
        // what stops a legitimate config change.
        tracing::warn!(%e, "config audit write failed");
    }

    if let Err(reason) = verdict {
        if reason == ConfigDenyReason::DeviceOwnedKey {
            tracing::warn!(
                tenant = %tenant_id, agent = %agent_id, admin = %auth.user_id,
                "desired-config: an external_* key was pushed — refused, it is the device's"
            );
        }
        if let ConfigDenyReason::DeviceOwnedSwitch(switch) = reason {
            tracing::warn!(
                tenant = %tenant_id, agent = %agent_id, admin = %auth.user_id,
                "desired-config: {} was pushed — refused, it is the device's",
                switch.key()
            );
        }
        return Err(ApiError::Forbidden(reason.message().to_string()));
    }

    // `false`: the removal won the race with the lookup above, and nothing was
    // stored.
    if !state
        .agents
        .set_desired_config(tid, aid, &requested)
        .await?
    {
        return Err(DaoError::NotFound.into());
    }
    nudge_connected_device(&state, tid, aid, &requested).await;

    Ok(Json(DesiredConfigResponse {
        revision: requested.revision,
        desired: requested.into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use permissions::*;

    fn exec_req() -> DesiredConfig {
        DesiredConfig {
            exec_enabled: Some(true),
            ..Default::default()
        }
    }
    fn ssh_req() -> DesiredConfig {
        DesiredConfig {
            ssh_enabled: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn a_non_device_admin_is_refused_before_anything_else() {
        assert_eq!(
            decide(DEFAULT_MEMBER, &DesiredConfig::default(), &exec_req()),
            Err(ConfigDenyReason::NotDeviceAdmin)
        );
        // Even an empty request: managing a device's desired config at all is
        // a MANAGE_AGENTS action.
        assert_eq!(
            decide(0, &DesiredConfig::default(), &DesiredConfig::default()),
            Err(ConfigDenyReason::NotDeviceAdmin)
        );
    }

    #[test]
    fn manage_agents_alone_cannot_open_exec_or_ssh() {
        // The whole point. `DEFAULT_ADMIN` carries MANAGE_AGENTS but neither
        // grant bit — so a default admin may rename a device and may not open
        // a root shell on it.
        assert_eq!(
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &exec_req()),
            Err(ConfigDenyReason::CannotGrantExec)
        );
        assert_eq!(
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &ssh_req()),
            Err(ConfigDenyReason::CannotGrantSsh)
        );
    }

    #[test]
    fn holding_the_matching_grant_is_enough() {
        decide(
            DEFAULT_ADMIN | EXEC_DEVICE,
            &DesiredConfig::default(),
            &exec_req(),
        )
        .unwrap();
        decide(
            DEFAULT_ADMIN | SSH_DEVICE,
            &DesiredConfig::default(),
            &ssh_req(),
        )
        .unwrap();
        decide(ADMINISTRATOR, &DesiredConfig::default(), &exec_req()).unwrap();
        decide(ADMINISTRATOR, &DesiredConfig::default(), &ssh_req()).unwrap();
    }

    #[test]
    fn the_grants_do_not_substitute_for_each_other() {
        // EXEC_DEVICE and SSH_DEVICE are separate bits precisely because an
        // SSH session is strictly more than a bounded command.
        assert_eq!(
            decide(
                DEFAULT_ADMIN | EXEC_DEVICE,
                &DesiredConfig::default(),
                &ssh_req()
            ),
            Err(ConfigDenyReason::CannotGrantSsh)
        );
        assert_eq!(
            decide(
                DEFAULT_ADMIN | SSH_DEVICE,
                &DesiredConfig::default(),
                &exec_req()
            ),
            Err(ConfigDenyReason::CannotGrantExec)
        );
    }

    #[test]
    fn every_ssh_key_counts_as_granting_ssh() {
        // Not just `ssh_enabled`: authorized keys decide WHO may connect and
        // `ssh_account_mode` decides what a key-list session may RUN. Handing
        // either out is granting SSH.
        for req in [
            DesiredConfig {
                ssh_authorized_keys: Some(vec!["ssh-ed25519 AAAA…".into()]),
                ..Default::default()
            },
            DesiredConfig {
                ssh_account_mode: Some("daemon".into()),
                ..Default::default()
            },
            DesiredConfig {
                ssh_port: Some(2222),
                ..Default::default()
            },
        ] {
            assert_eq!(
                decide(DEFAULT_ADMIN, &DesiredConfig::default(), &req),
                Err(ConfigDenyReason::CannotGrantSsh),
                "{req:?} must require SSH_DEVICE"
            );
        }
    }

    #[test]
    fn an_untouched_surface_needs_only_manage_agents() {
        // Clearing the form is a legitimate MANAGE_AGENTS action and must not
        // demand grant bits the caller never uses.
        decide(
            DEFAULT_ADMIN,
            &DesiredConfig::default(),
            &DesiredConfig::default(),
        )
        .unwrap();
        assert!(DesiredConfig::default().is_empty());
    }

    /// The WRITE must describe an object the same way the READ does.
    ///
    /// Caught in prod on 2026-08-24: `PUT …/desired-config` answered
    /// `"updated_by":{"$oid":…}` / `"updated_at":{"$date":{"$numberLong":…}}`
    /// while `GET …/agent` returned hex + RFC3339 for the identical object.
    /// The client keeps the write's answer in its store, so its `updated_at`
    /// was an object where its own type said string — the same extended-JSON
    /// trap `SshAuditRow` / `ExecAuditRow` were created to avoid, re-opened by
    /// a response type nobody projected.
    #[test]
    fn the_put_response_is_the_same_shape_the_listing_returns() {
        let requested = DesiredConfig {
            exec_enabled: Some(true),
            // FR-130 P1b — a clear, which must reach the client as `""`: an
            // absent key would read as "not managed", a different request.
            color_description: Some(String::new()),
            revision: 1,
            updated_by: Some(bson::oid::ObjectId::new()),
            updated_at: Some(DateTime::now()),
            ..Default::default()
        };
        let body = DesiredConfigResponse {
            revision: requested.revision,
            desired: requested.into(),
        };
        let json = serde_json::to_string(&body).unwrap();
        assert!(
            !json.contains("$oid") && !json.contains("$date"),
            "extended JSON leaked into the write response: {json}"
        );
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            v["desired"]["updated_by"]
                .as_str()
                .is_some_and(|s| s.len() == 24),
            "updated_by must be a 24-char hex id: {json}"
        );
        assert!(
            v["desired"]["updated_at"]
                .as_str()
                .is_some_and(|s| s.contains('T') && s.ends_with('Z')),
            "updated_at must be an RFC3339 string: {json}"
        );
        assert_eq!(
            v["desired"]["color_description"].as_str(),
            Some(""),
            "a clear must stay a clear in the projection: {json}"
        );
    }

    #[test]
    fn the_opt_in_is_not_expressible_here() {
        // `DesiredConfig` has no `remote_config_enabled` field, so the server
        // cannot ask for it. This test exists to fail loudly if someone adds
        // one: serialising a request must never mention it.
        let json = serde_json::to_string(&exec_req()).unwrap();
        assert!(
            !json.contains("remote_config"),
            "the device opt-in must not be server-settable: {json}"
        );
    }

    /// The two grant bits have to COMPOSE, or making them separate was
    /// pointless.
    ///
    /// The PUT replaces the whole `DesiredConfig`, so an SSH admin editing a
    /// device where somebody else manages exec must re-state the exec field —
    /// omitting it means UNMANAGED, which would silently delete the other
    /// admin's setting. Gating on any *mention* therefore locked them out of
    /// the device entirely. Re-stating a value unchanged grants nothing, which
    /// is the same rule `check_grant` applies to role masks: only bits being
    /// ADDED count.
    #[test]
    fn re_stating_another_admins_setting_unchanged_is_not_granting_it() {
        let current = DesiredConfig {
            exec_enabled: Some(true),
            ..Default::default()
        };
        // An SSH_DEVICE-only admin turns SSH on, carrying exec through as-is.
        let requested = DesiredConfig {
            exec_enabled: Some(true),
            ssh_enabled: Some(true),
            ..Default::default()
        };
        decide(DEFAULT_ADMIN | SSH_DEVICE, &current, &requested).unwrap();
    }

    /// …and the carve-out is EQUALITY, nothing looser. The moment the value
    /// actually moves, the bit is required again — including the case that
    /// matters most, flipping exec from off to on.
    #[test]
    fn changing_the_value_still_needs_the_bit() {
        let off = DesiredConfig {
            exec_enabled: Some(false),
            ..Default::default()
        };
        let on = DesiredConfig {
            exec_enabled: Some(true),
            ..Default::default()
        };
        assert_eq!(
            decide(DEFAULT_ADMIN | SSH_DEVICE, &off, &on),
            Err(ConfigDenyReason::CannotGrantExec)
        );
        // Adding a key to an existing list is a change, so it needs SSH_DEVICE
        // even though `ssh_enabled` itself did not move.
        let one_key = DesiredConfig {
            ssh_enabled: Some(true),
            ssh_authorized_keys: Some(vec!["ssh-ed25519 AAAA…A".into()]),
            ..Default::default()
        };
        let two_keys = DesiredConfig {
            ssh_enabled: Some(true),
            ssh_authorized_keys: Some(vec![
                "ssh-ed25519 AAAA…A".into(),
                "ssh-ed25519 AAAA…B".into(),
            ]),
            ..Default::default()
        };
        assert_eq!(
            decide(DEFAULT_ADMIN | EXEC_DEVICE, &one_key, &two_keys),
            Err(ConfigDenyReason::CannotGrantSsh)
        );
        // The whole SSH family counts, not just the key list: an account-mode
        // change on an otherwise-identical request is still an SSH change.
        let daemon = DesiredConfig {
            ssh_account_mode: Some("daemon".into()),
            ..one_key.clone()
        };
        assert_eq!(
            decide(DEFAULT_ADMIN | EXEC_DEVICE, &one_key, &daemon),
            Err(ConfigDenyReason::CannotGrantSsh)
        );
    }

    /// Unmanaging a key is not a grant — it stops asking, and the device keeps
    /// whatever it already has. "Stop managing this device" must not require
    /// bits the caller only needed in order to open something.
    #[test]
    fn clearing_the_form_never_needs_a_grant_bit() {
        let current = DesiredConfig {
            exec_enabled: Some(true),
            ssh_enabled: Some(true),
            ssh_authorized_keys: Some(vec!["ssh-ed25519 AAAA…A".into()]),
            ..Default::default()
        };
        decide(DEFAULT_ADMIN, &current, &DesiredConfig::default()).unwrap();
    }

    /// FR-77 P3 — the cell denylist is the matrix's kill switch, not a
    /// security gate: it only ever REMOVES cells, so a device admin without
    /// either grant bit may push it, and pushing it grants nothing.
    #[test]
    fn the_encoder_denylist_needs_only_manage_agents() {
        let deny = DesiredConfig {
            encoder_cells_deny: Some("hevc_qsv:yuv444,vp9_qsv:yuv444".into()),
            ..Default::default()
        };
        decide(DEFAULT_ADMIN, &DesiredConfig::default(), &deny)
            .expect("MANAGE_AGENTS alone may set the denylist");
        assert!(!deny.touches_exec() && !deny.touches_ssh());
        assert!(!deny.is_empty(), "a denylist-only request is a request");
        assert_eq!(
            decide(0, &DesiredConfig::default(), &deny),
            Err(ConfigDenyReason::NotDeviceAdmin)
        );
    }

    /// FR-119 P2b — the frame-rate denylist is a kill switch the same way:
    /// it only ever REMOVES rates, so `MANAGE_AGENTS` alone may push it.
    #[test]
    fn the_frame_rate_denylist_needs_only_manage_agents() {
        let deny = DesiredConfig {
            fps_deny: Some("hevc_qsv:120,*:144".into()),
            ..Default::default()
        };
        decide(DEFAULT_ADMIN, &DesiredConfig::default(), &deny)
            .expect("MANAGE_AGENTS alone may set the frame-rate denylist");
        assert!(!deny.touches_exec() && !deny.touches_ssh());
        assert!(!deny.is_empty(), "a denylist-only request is a request");
        assert_eq!(
            decide(0, &DesiredConfig::default(), &deny),
            Err(ConfigDenyReason::NotDeviceAdmin)
        );
    }

    /// FR-132 P1 — the GPU-input denylist is FR-118's kill switch, the same
    /// way: it only ever REMOVES a GPU form a device would otherwise open, so
    /// `MANAGE_AGENTS` alone may push it, a clear included, and nothing less
    /// may push any of it.
    #[test]
    fn the_gpu_input_denylist_needs_only_manage_agents() {
        for value in ["hevc_qsv:gpu,av1_nvenc:gpu", "none", ""] {
            let deny = DesiredConfig {
                zero_copy_deny: Some(value.into()),
                ..Default::default()
            };
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &deny)
                .unwrap_or_else(|e| panic!("MANAGE_AGENTS alone may push {value:?}: {e:?}"));
            assert!(!deny.touches_exec() && !deny.touches_ssh(), "{value:?}");
            assert!(
                !deny.is_empty(),
                "{value:?}: a denylist-only request is a request"
            );
            for short in [0, DEFAULT_MEMBER] {
                assert_eq!(
                    decide(short, &DesiredConfig::default(), &deny),
                    Err(ConfigDenyReason::NotDeviceAdmin),
                    "{value:?}"
                );
            }
        }
    }

    /// FR-135 §7.1 — `rc_media_legacy` is every FR-135 phase's kill switch: it
    /// only ever sends a session back to code the device already ran, so
    /// `MANAGE_AGENTS` alone may push it, a clear included, and nothing less may
    /// push any of it. `rc_media_canary` has no field to push at all.
    #[test]
    fn the_media_legacy_list_needs_only_manage_agents() {
        for value in ["media_plan,stats", "none", ""] {
            let push = DesiredConfig {
                rc_media_legacy: Some(value.into()),
                ..Default::default()
            };
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &push)
                .unwrap_or_else(|e| panic!("MANAGE_AGENTS alone may push {value:?}: {e:?}"));
            assert!(!push.touches_exec() && !push.touches_ssh(), "{value:?}");
            assert!(!push.is_empty(), "{value:?}: a clear is a request too");
            for short in [0, DEFAULT_MEMBER] {
                assert_eq!(
                    decide(short, &DesiredConfig::default(), &push),
                    Err(ConfigDenyReason::NotDeviceAdmin),
                    "{value:?}"
                );
            }
        }
    }

    /// FR-135 §7.1, FR-138, FR-158 — a body naming one of the device's own
    /// switches is refused by the switch's WHOLE name, under the one code
    /// `device_owned_switch`, in words that name that switch and no other. A
    /// key that only starts like a switch, or that one only starts like, is
    /// not it: `ssh` is a prefix of `ssh-consent`, and the two differ. Nor is
    /// R3's `tunnel_peers_survive_reattach`, a different switch.
    #[test]
    fn a_device_switch_is_refused_by_its_whole_name() {
        let body = |key: &str| {
            std::collections::BTreeMap::from([(key.to_owned(), serde_json::json!(true))])
        };
        for switch in DeviceSwitch::ALL {
            assert_eq!(DeviceSwitch::named_in(&body(switch.key())), Some(switch));
            let reason = ConfigDenyReason::DeviceOwnedSwitch(switch);
            assert_eq!(reason.wire(), "device_owned_switch");
            let words = reason.message();
            assert!(words.starts_with(switch.key()), "{words}");
            for other in DeviceSwitch::ALL.into_iter().filter(|o| *o != switch) {
                assert!(!words.contains(other.key()), "{words}");
            }
        }
        for near in [
            "rc_sessions_survive_reattach_v2",
            "rc_sessions_survive",
            "x_rc_sessions_survive_reattach",
            "rc_media_canary_x",
            "rc_media",
            "tunnel_sessions_survive_reattach_v2",
            "tunnel_sessions_survive",
            "tunnel_peers_survive_reattach",
        ] {
            assert_eq!(DeviceSwitch::named_in(&body(near)), None, "{near}");
        }
    }

    /// FR-130 P1b — the colour-description switch is no gate either: `off`
    /// only removes metadata from the stream, and `on` or a clear writes what
    /// the built-in default writes. So `MANAGE_AGENTS` alone may push any of
    /// the three, a clear included, and nothing less may push any.
    #[test]
    fn the_colour_description_switch_needs_only_manage_agents() {
        for word in ["off", "on", ""] {
            let push = DesiredConfig {
                color_description: Some(word.into()),
                ..Default::default()
            };
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &push)
                .unwrap_or_else(|e| panic!("MANAGE_AGENTS alone may push {word:?}: {e:?}"));
            assert!(!push.touches_exec() && !push.touches_ssh(), "{word:?}");
            assert!(!push.is_empty(), "{word:?}: a clear is a request too");
            for short in [0, DEFAULT_MEMBER] {
                assert_eq!(
                    decide(short, &DesiredConfig::default(), &push),
                    Err(ConfigDenyReason::NotDeviceAdmin),
                    "{word:?}"
                );
            }
        }
    }

    /// FR-130 P1b — the route stores the one spelling the device and the
    /// dialog read, takes the words `roomler config set` takes, and refuses
    /// a word no device could read, naming the key.
    #[test]
    fn a_pushed_tribool_is_stored_in_one_spelling_or_refused() {
        for (given, stored) in [
            ("off", "off"),
            (" OFF ", "off"),
            ("false", "off"),
            ("0", "off"),
            ("on", "on"),
            ("True", "on"),
            ("1", "on"),
            ("yes", "on"),
            ("", ""),
            ("  ", ""),
        ] {
            match pushed_tribool("color_description", given) {
                Ok(s) => assert_eq!(s, stored, "{given:?}"),
                Err(e) => panic!("{given:?} must be stored as {stored:?}: {e}"),
            }
        }
        for unread in ["maybe", "default", "2", "o n"] {
            match pushed_tribool("color_description", unread) {
                Err(ApiError::BadRequest(m)) => {
                    assert!(m.starts_with("color_description: "), "{unread:?}: {m}")
                }
                Err(other) => panic!("{unread:?} must be a 400, got {other}"),
                Ok(s) => panic!("{unread:?} must be refused, got {s:?}"),
            }
        }
    }
}

/// FR-148 P0 step 4b-7 — `path_probe`, the open-time train's switch, is the
/// device's own, as `path_model`, `inflight_budget` and `video_deadline` are.
#[cfg(test)]
mod path_probe_tests {
    use super::*;

    /// The body has no field for it, so a push naming it lands in `rest`,
    /// which the route reads only for a device-owned refusal: it is no
    /// `external_*` key and no `DeviceSwitch`, so it is dropped unread with
    /// the body's other unknown keys, as its siblings are. And
    /// `DesiredConfig`, what the route stores and a device reconciles, cannot
    /// hold it: read with it and written back, it carries none.
    #[test]
    fn desired_config_carries_no_path_probe() {
        let body: DesiredConfigBody = serde_json::from_value(serde_json::json!({
            "exec_enabled": true,
            "path_probe": "open",
        }))
        .expect("a body");
        assert_eq!(body.exec_enabled, Some(true));
        assert_eq!(
            body.rest.get("path_probe"),
            Some(&serde_json::json!("open")),
            "no field of the body takes it"
        );
        assert!(!names_a_device_owned_key(&body.rest));
        assert_eq!(DeviceSwitch::named_in(&body.rest), None);
        let stored: DesiredConfig = serde_json::from_value(serde_json::json!({
            "exec_enabled": true,
            "path_probe": "open",
            "revision": 1,
        }))
        .expect("a desired config");
        let json = serde_json::to_value(&stored).expect("serialises");
        let keys: Vec<&str> = json
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert!(keys.contains(&"exec_enabled"), "{keys:?}");
        assert!(!keys.contains(&"path_probe"), "{keys:?}");
    }
}
