// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! REST surface for the remote-control subsystem.
//!
//! Per `docs/remote-control.md` §9.1. Signaling (SDP/ICE) happens over the
//! WebSocket; this module is everything else: agent enrollment, CRUD, session
//! introspection, TURN credential issuance.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection},
};
use bson::{DateTime, oid::ObjectId};
use roomler_ai_db::models::role::permissions;
use roomler_ai_remote_control::models::{
    AccessPolicy, Agent, AgentStatus, ConsentMode, EnrollingProgram, ExecPolicy,
    ExternalAccessPolicy, InputMode, InstallInfo, LockOnEnd, OsKind, PeerRelayPolicy, SshPolicy,
};
use roomler_ai_services::auth::{AgentEnrollment, EnrollmentCredential, SpendPurpose};
use roomler_ai_services::dao::base::{DaoError, PaginationParams};
use roomler_ai_services::dao::tenant::TenantDao;
use roomler_ai_services::quota;
use serde::{Deserialize, Serialize};

use roomler_core::{
    ApiError,
    client_ip::{PeerAddr, client_ip_or_peer},
    extractors::auth::AuthUser,
};

use crate::FleetState;

// FR-129 A1 — `pairing` mints the same token with the same life, so the
// constant is the crate's, not this file's.
pub(crate) const ENROLLMENT_TTL_SECS: u64 = 600; // 10 minutes per §11.1

/// Require a `role::permissions` bit for `user_id` in `tenant_id`. Doubles as
/// the membership check — `get_member_permissions` answers `NotAMember` for a
/// non-member. `owner` always passes via the `ADMINISTRATOR` bypass in `has`.
///
/// `pub(crate)` so the sibling device-management surfaces in the same subsystem
/// (`routes::overlay_route`, `routes::tunnel`) gate their destructive endpoints
/// on the same `MANAGE_AGENTS` bit rather than re-deriving the check.
// FR-69 P3 — the gate itself is `roomler_core::guards::require_permission`
// (the `chat` module's room routes need it too); re-exported so every
// `super::remote_control::require_permission(&state, …)` in this crate reads
// as before — an `&FleetState` argument derefs to `&Core`.
pub(crate) use roomler_core::guards::require_permission;

// ────────────────────────────────────────────────────────────────────────────
// Agent enrollment
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct EnrollmentTokenResponse {
    pub enrollment_token: String,
    pub expires_in: u64,
    pub jti: String,
    /// FR-104 — the token may also anchor the device it enrolls.
    pub anchor: bool,
}

/// Optional body for `POST …/agent/enroll-token`. The dashboard (and every
/// older client) posts none, which mints the plain single-use token.
#[derive(Debug, Default, Deserialize)]
pub struct EnrollmentTokenRequest {
    /// FR-104 — let this token also anchor the Windows device it enrolls for
    /// SYSTEM exec: the wizard's elevated `roomlerd anchor create`, with the
    /// same pasted token. Default off.
    #[serde(default)]
    pub anchor: bool,
}

impl EnrollmentTokenRequest {
    /// Read the body leniently. Before FR-104 this route read no body at all,
    /// so every shape an admin's script may post was accepted: nothing,
    /// `curl -d ''` (form-encoded, empty), a JSON content type with an empty
    /// body. They still are, because only a non-empty JSON body is parsed —
    /// axum's `Option<Json<_>>` would answer the last two 415 and 400.
    fn from_body(headers: &axum::http::HeaderMap, body: &[u8]) -> Result<Self, ApiError> {
        let json = headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(|essence| {
                let essence = essence.trim().to_ascii_lowercase();
                essence == "application/json" || essence.ends_with("+json")
            })
            .unwrap_or(false);
        if !json || body.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self::default());
        }
        serde_json::from_slice(body)
            .map_err(|e| ApiError::BadRequest(format!("Invalid request body: {e}")))
    }
}

/// What an archived org answers at every door an enrollment comes through.
pub const ARCHIVED_ORG_REFUSES_ENROLLMENT: &str =
    "This organization is archived and accepts no device enrollments";

/// An archived org accepts no devices — including back into an existing row,
/// which is what makes archiving a throwaway org actually final
/// (`routes::tenant::archive`). #3042: one check, for a daemon and a tunnel client
/// alike, at the routes that enroll and the routes that mint a token for them.
///
/// A tenant that is gone answers as it always has: enrollment is what would
/// surface that, and it has its own answer. A failed read refuses: an org that
/// cannot be shown to be open enrolls nothing, and the token stays unspent.
pub async fn org_accepts_enrollment(tenants: &TenantDao, tid: ObjectId) -> Result<(), ApiError> {
    match tenants.base.find_by_id(tid).await {
        Ok(t) if t.is_archived => Err(ApiError::Forbidden(
            ARCHIVED_ORG_REFUSES_ENROLLMENT.to_string(),
        )),
        Ok(_) | Err(DaoError::NotFound) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// What the enroll and anchor routes answer for a single-use enrollment token
/// whose issuer may no longer enroll devices in its org ([`issuer_may_enroll`]).
pub const TOKEN_ISSUER_CANNOT_ENROLL: &str = "This enrollment token was issued by someone who no \
     longer manages this organization's devices, so it cannot be used. Ask someone who manages \
     the organization's devices for a new enrollment token.";

/// What the enroll route answers for such an ephemeral enrollment key.
pub const KEY_ISSUER_CANNOT_ENROLL: &str = "This enrollment key was minted by someone who no \
     longer manages this organization's devices, so it enrolls nothing. Mint a new key from an \
     account that manages the organization's devices.";

/// Why a credential's issuer may no longer enroll devices in its org. It goes
/// on the log line, never to the holder: one sentence answers both, so the
/// credential tells whoever holds it nothing more about its issuer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IssuerLost {
    /// No longer a member of the org: removed, or left.
    Membership,
    /// Still a member, without `MANAGE_AGENTS`: a role taken away, or a
    /// role's bits edited.
    Permission,
}

impl IssuerLost {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            IssuerLost::Membership => "not_a_member",
            IssuerLost::Permission => "no_permission",
        }
    }
}

/// An enrollment credential acts for the person who minted it (its `sub`):
/// the device it enrolls is theirs, and an anchor records them. So each use
/// asks again what its mint asked, whether that person may enroll devices in
/// the org: [`require_permission`] with `MANAGE_AGENTS`, which the org's
/// owner and an `ADMINISTRATOR` role pass, and which nobody passes outside the
/// org.
///
/// `Ok(None)`: they may. `Ok(Some(why))`: they may not, and the caller
/// refuses with a plain `Forbidden`, never `NotAMember` (the code a page
/// leaves the org on: these doors are a device's), before it spends or
/// claims anything. `Err`: the read failed, a 500 that spends nothing either,
/// so the caller can retry.
pub(crate) async fn issuer_may_enroll(
    state: &FleetState,
    tid: ObjectId,
    issuer: ObjectId,
) -> Result<Option<IssuerLost>, ApiError> {
    match require_permission(
        state,
        tid,
        issuer,
        permissions::MANAGE_AGENTS,
        "MANAGE_AGENTS",
    )
    .await
    {
        Ok(()) => Ok(None),
        Err(ApiError::NotAMember) => Ok(Some(IssuerLost::Membership)),
        Err(ApiError::Forbidden(_)) => Ok(Some(IssuerLost::Permission)),
        Err(e) => Err(e),
    }
}

/// The refusal of an enrollment whose credential's issuer may no longer
/// enroll devices in the org ([`issuer_may_enroll`]).
///
/// A key whose minter is no longer a member is also revoked here, the way the
/// membership's end revokes their keys (`crate::membership`): this is a key
/// that end did not reach (a removal from before the hook, or one whose write
/// failed), and revoking it keeps a later re-add from bringing it back. A
/// failed revoke is logged; the refusal stands either way. A key whose minter
/// only lost the permission is not revoked: it works again if they regain it.
async fn refuse_lost_issuer(
    state: &FleetState,
    tid: ObjectId,
    issuer: ObjectId,
    lost: IssuerLost,
    credential: &EnrollmentCredential,
) -> ApiError {
    let jti = credential.claims().jti.as_str();
    let EnrollmentCredential::EphemeralKey(_) = credential else {
        tracing::info!(
            tenant_id = %tid, %issuer, jti, reason = lost.as_str(),
            "enroll: refused: the token's issuer may no longer enroll devices here"
        );
        return ApiError::Forbidden(TOKEN_ISSUER_CANNOT_ENROLL.to_string());
    };
    tracing::info!(
        tenant_id = %tid, %issuer, jti, reason = lost.as_str(),
        "fr-51: ephemeral enrollment key refused: its minter may no longer enroll devices here"
    );
    if lost == IssuerLost::Membership {
        match state
            .enrollment_keys
            .revoke_minted_by(tid, issuer, Some(jti))
            .await
        {
            Ok(0) => {}
            Ok(_) => tracing::warn!(
                tenant = %tid, user = %issuer, jti, reason = "minter_not_a_member",
                "fr-51: ephemeral enrollment key revoked"
            ),
            Err(e) => tracing::error!(
                tenant = %tid, user = %issuer, jti, %e, alert = crate::membership::ALERT,
                "fr-51: could not revoke the key of a minter who is no longer a member"
            ),
        }
    }
    ApiError::Forbidden(KEY_ISSUER_CANNOT_ENROLL.to_string())
}

/// POST /api/tenant/{tenant_id}/agent/enroll-token — admin issues an enrollment
/// token that a new agent binary exchanges (once, within 10 min) for a
/// long-lived agent token.
pub async fn issue_enrollment_token(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<EnrollmentTokenResponse>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;

    require_permission(
        &state,
        tid,
        auth.user_id,
        permissions::MANAGE_AGENTS,
        "MANAGE_AGENTS",
    )
    .await?;
    org_accepts_enrollment(&state.tenants, tid).await?;

    let anchor = EnrollmentTokenRequest::from_body(&headers, &body)?.anchor;
    let (token, jti) =
        state
            .auth
            .issue_enrollment_token_with(auth.user_id, tid, ENROLLMENT_TTL_SECS, anchor)?;
    // FR-102 P3 — the issuance on record (the jti, never the token), so the
    // digest can say how many tokens were minted and how many enrolled.
    // Best-effort: a ledger that could not answer must not cost the admin
    // the token they asked for; the enroll's upsert fills the row in later.
    if let Err(e) = state
        .enroll_tokens
        .record_issued(&jti, tid, auth.user_id, DateTime::now())
        .await
    {
        tracing::warn!(tenant = %tid, %jti, error = %e, "fr-102: could not record the issued enrollment token");
    }
    if anchor {
        // The admin's choice, on the record: whoever holds this token can
        // anchor the device it enrolls, and so speak for its SYSTEM service.
        tracing::info!(
            tenant = %tid, admin = %auth.user_id, %jti,
            "fleet-rpc: enrollment token minted that may also anchor the device it enrolls"
        );
    }

    Ok(Json(EnrollmentTokenResponse {
        enrollment_token: token,
        expires_in: ENROLLMENT_TTL_SECS,
        jti,
        anchor,
    }))
}

/// The enroll body. ⚠️ No `deny_unknown_fields`, and none may ever be added:
/// an agent newer than this server sends fields it has never heard of, and
/// an older server must keep enrolling it (FR-102 P3 relies on exactly that
/// in the other direction too — a pre-P3 server ignores `install`).
#[derive(Debug, Deserialize)]
pub struct EnrollRequest {
    pub enrollment_token: String,
    pub machine_id: String,
    pub machine_name: String,
    pub os: OsKind,
    /// The version the ENROLLING program was built as, which need not be the
    /// daemon's. #3565: it is never written as the row's version (only the
    /// daemon's hello writes that). It is read only as the enrolling
    /// program's version, and only when `enrolling_program` is absent (an
    /// enroller from before that field). Still required here, as on every
    /// older server, so every enroller keeps sending it.
    pub agent_version: String,
    /// FR-102 P3 — how the device was installed (`{method, scope, run}`).
    /// Additive: absent on every agent from before P3, which records as
    /// `unknown`. Clamped, never refused ([`InstallInfo::clamped`]).
    #[serde(default)]
    pub install: Option<InstallInfo>,
    /// #3565 — the program that enrolled (`{name, version}`), stored on the
    /// row as `enrolling_program`. Additive: absent from every enroller
    /// before the field ([`Self::enrolling_program`]). Clamped, never
    /// refused ([`EnrollingProgram::clamped`]).
    #[serde(default)]
    pub enrolling_program: Option<EnrollingProgram>,
}

impl EnrollRequest {
    /// #3565 — the program that enrolled, as the row stores it: the request's
    /// own field, clamped, or for an enroller from before that field,
    /// `unknown` with the request's `agent_version`, which is that program's
    /// own version.
    pub fn enrolling_program(&self) -> EnrollingProgram {
        match &self.enrolling_program {
            Some(program) => program.clamped(),
            None => EnrollingProgram::older_enroller(&self.agent_version),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct EnrollResponse {
    pub agent_id: String,
    pub tenant_id: String,
    pub agent_token: String,
    /// FR-51 — the ROW's nature, which the daemon records (#4331): true for a
    /// row an ephemeral key made. Nothing after enrollment flips a row, and a
    /// standard token never refreshes a live ephemeral one (409, #4352), so a
    /// standard token's answer is false. Reaped on its TTL.
    pub ephemeral: bool,
}

/// #3357 (FR-128 D2) — the access policy a NEW device row starts on: `auto`,
/// unless `rc.new_device_rc_overlay_auto` says otherwise. Only `rc_overlay_auto`
/// is stamped, and `rc_overlay` stays null. The Devices page writes both, so a
/// read of the fleet can tell this default from a person's `auto`.
///
/// ⚠️ A default at WRITE time, on purpose. `None` keeps meaning `off` wherever a
/// policy is read: read as `auto`, it would flip every row that never chose. A
/// known machine that is live never comes here, because `AgentDao::rehydrate`
/// keeps its row. A removed one that enrolls again does: `AgentDao::revive`
/// makes it a new device (#3627), which starts where a new device starts.
fn new_device_policy(state: &FleetState) -> AccessPolicy {
    AccessPolicy {
        rc_overlay_auto: state.settings.rc.new_device_rc_overlay_auto.then_some(true),
        ..AccessPolicy::default()
    }
}

/// POST /api/agent/enroll — public (no user JWT); authenticates via the
/// enrollment token instead. Creates or rehydrates the Agent row and returns
/// a long-lived agent JWT.
///
/// The enrollment acts for the person who minted the credential: a new row is
/// theirs. So it proceeds only while they may still enroll devices in the org
/// ([`issuer_may_enroll`], 403 otherwise, before anything is spent).
///
/// FR-51 P2 — the SAME route also accepts an ephemeral enrollment KEY
/// (`TokenType::EphemeralEnrollment`); which path runs is decided by the
/// CREDENTIAL's audience, never by anything in the request body (a body that
/// could pick would let a device declare itself permanent and evade the
/// reaper, or schedule a permanent device for silent deletion).
pub async fn enroll_agent(
    State(state): State<FleetState>,
    Json(body): Json<EnrollRequest>,
) -> Result<Json<EnrollResponse>, ApiError> {
    let credential = state
        .auth
        .verify_enrollment_token_any(&body.enrollment_token)?;
    let claims = credential.claims();
    let tid = ObjectId::parse_str(&claims.tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id claim".to_string()))?;
    let admin_uid = ObjectId::parse_str(&claims.sub)
        .map_err(|_| ApiError::BadRequest("Invalid admin user id claim".to_string()))?;

    // Checked before the single-use claim so a refused enrollment does not also
    // burn the token.
    org_accepts_enrollment(&state.tenants, tid).await?;

    // The credential acts for the person who minted it, so it enrolls only
    // while they may still enroll devices in this org. Before the token's
    // spend and the key's claim: a refusal costs the credential nothing.
    //
    // Nothing is asked again after the write. Devices a person enrolled stay
    // theirs when they leave the org, so an enrollment that passed here just
    // before a removal ends like one that finished before it; and the key's
    // claim filter (`revoked_at: null`) arbitrates with the removal's revoke
    // on the key row itself.
    if let Some(lost) = issuer_may_enroll(&state, tid, admin_uid).await? {
        return Err(refuse_lost_issuer(&state, tid, admin_uid, lost, &credential).await);
    }

    // #3328 — a single-use token arrives UNSPENT: it reads claims and mints
    // nothing until the spend below. An ephemeral key's row decides each of
    // its uses instead.
    let token = match credential {
        EnrollmentCredential::SingleUse(token) => token,
        EnrollmentCredential::EphemeralKey(claims) => {
            return enroll_agent_ephemeral(&state, tid, admin_uid, &claims.jti, body).await;
        }
    };

    // A row for (tenant_id, machine_id) is reused whatever its state: the
    // unique index on the pair covers soft-deleted rows too, so the lookup
    // takes tombstones and the row comes back in place rather than a second
    // one being made. A LIVE row is refreshed and keeps everything; a REMOVED
    // one comes back as a new device (`enroll_row`). A LIVE EPHEMERAL row is
    // refused (#4352), before the cap and the spend, as the cap is: the token
    // stays usable for the retry once the device is removed.
    let existing = state
        .agents
        .find_by_tenant_and_machine(tid, &body.machine_id)
        .await?;
    if let Some(row) = &existing {
        refuse_live_ephemeral(row, false)?;
    }
    // S5 — plan device cap. Only a NEW row consumes a slot; a known machine
    // rehydrates below regardless of the cap (re-enrolling your existing
    // fleet must never brick). Checked BEFORE the single-use claim on
    // purpose: a token burnt by a rejection the operator can only fix
    // elsewhere (upgrade the plan, remove a device) would fail their retry a
    // second time, for a new and confusing reason.
    if existing.is_none() {
        let tenant = state.tenants.base.find_by_id(tid).await?;
        let used = state.agents.count_active_for_tenant(tid).await?;
        // FR-32: decision + record in `quota::check`. `MaxDevices` is an
        // established limit, so it refuses whatever the tenant's mode says.
        // FR-102 P4 — through core, which also counts the collision per org.
        if let Err(d) = roomler_core::quota::check(&state, &tenant, quota::Limit::MaxDevices, used)
        {
            return Err(ApiError::Forbidden(format!(
                "Device limit reached for the {:?} plan ({} of {} devices used). \
                 Upgrade the plan or remove a device first.",
                d.plan, d.used, d.max
            )));
        }
    }

    // Enrollment tokens are single-use BY DESIGN and were never enforced —
    // field 2026-08-05 replayed one after a cap rejection. Spent on BOTH
    // branches: a replay against a KNOWN machine still mints a fresh agent
    // JWT, which is the credential worth protecting.
    //
    // The spend fails CLOSED (see `UsedTokenDao::claim`), and the two failures
    // are reported differently on purpose: "already used" sends an operator
    // looking for a replay, so a ledger that merely could not answer must not
    // borrow that phrasing. It gets a 503 the caller can retry — the token is
    // still valid for the rest of its 10 minutes (`From<SpendRefusal>`).
    let spent = state
        .used_tokens
        .spend(token, SpendPurpose::AgentEnroll)
        .await?;
    let claims = spent.claims();

    // FR-102 P3 — the request's install claim, clamped to the vocabulary. A
    // live row keeps what it has unless this request says (a re-enroll by an
    // older agent must not downgrade it); a new or revived row records
    // `unknown` when nothing was said.
    let install = body.install.as_ref().map(InstallInfo::clamped);
    let agent = enroll_row(&state, tid, admin_uid, existing, &body, install).await?;

    let agent_id = agent
        .id
        .ok_or_else(|| ApiError::Internal("device missing _id".to_string()))?;
    // FR-104 — which token enrolled this device, so an `anchor: true` token
    // can anchor exactly this one afterwards. Best-effort: a failure here
    // costs only that second use (the anchor then needs a fresh token).
    if let Err(e) = state.agents.record_enrollment(agent_id, &claims.jti).await {
        tracing::warn!(agent = %agent_id, error = %e, "enroll: could not record the enrolling token");
    }
    // FR-102 P3 — the redemption, on the issuance row (an upsert from the
    // claims, so a token minted before the ledger existed is on record too).
    // Best-effort like the line above: the count must never refuse an enroll.
    if let Err(e) = state
        .enroll_tokens
        .mark_redeemed(
            &claims.jti,
            tid,
            admin_uid,
            DateTime::from_millis(claims.iat.saturating_mul(1000)),
            agent_id,
            DateTime::now(),
        )
        .await
    {
        tracing::warn!(agent = %agent_id, error = %e, "fr-102: could not record the token redemption");
    }
    // FR-103 — at the row's CURRENT generation. A row revived after a removal
    // has a higher one than before, so the token minted here is accepted and
    // every token from before the removal is not. The mint takes the spent
    // token itself (#3328): one spend, one credential.
    let agent_token = state.auth.issue_agent_token(
        AgentEnrollment::Token(spent),
        agent_id,
        agent.token_gen,
        Some(state.settings.rc.agent_token_ttl_secs),
    )?;

    Ok(Json(EnrollResponse {
        agent_id: agent_id.to_hex(),
        tenant_id: tid.to_hex(),
        agent_token,
        ephemeral: agent.ephemeral,
    }))
}

/// How many times [`enroll_row`] reads a known machine's row again when it
/// changed between the read and the write: a removal that landed meanwhile, or
/// a second enrollment of the same machine id. Each round is a race of a few
/// milliseconds between two admins acting on one machine; three is plenty.
const ENROLL_ROUNDS: usize = 3;

/// Create, refresh or revive the row for a single-use enrollment, by what the
/// row IS when the write lands, not what it was when the route read it.
///
/// * No row: a new device ([`AgentDao::create`]). Only on the route's own
///   read, the one the plan cap was checked against.
/// * A live row: a device nobody removed enrolls again (a lost token, a
///   reinstall). It is refreshed and keeps everything it was allowed
///   ([`AgentDao::rehydrate`], live-only). A live EPHEMERAL row is refused
///   instead ([`refuse_live_ephemeral`], #4352), in every round: the route
///   refused the row it read before the spend, and a later round's read
///   answers the same 409.
/// * A removed row: the machine id of a device its org removed. It comes back
///   as a NEW device ([`AgentDao::revive`], #3627): what the removed device was
///   allowed stays with the removal. First the holders drop what they hold
///   that names the removed device ([`HookRegistry::agent_revived`]: network
///   takes it out of the org's tunnel policies and releases a lease the
///   removal left), and a holder that cannot stops the enrollment.
///
/// A write that finds the row changed under it reads it again: a live
/// refresh that meets a removal becomes a revive (#3328 closed the same race
/// for tunnel clients), and a revive that meets a concurrent one refreshes the
/// row that one made.
///
/// [`AgentDao::create`]: roomler_ai_services::dao::agent::AgentDao::create
/// [`AgentDao::rehydrate`]: roomler_ai_services::dao::agent::AgentDao::rehydrate
/// [`AgentDao::revive`]: roomler_ai_services::dao::agent::AgentDao::revive
/// [`HookRegistry::agent_revived`]: roomler_core::hooks::HookRegistry::agent_revived
async fn enroll_row(
    state: &FleetState,
    tid: ObjectId,
    enroller: ObjectId,
    existing: Option<Agent>,
    body: &EnrollRequest,
    install: Option<InstallInfo>,
) -> Result<Agent, ApiError> {
    // #3565: every branch stores the program that enrolled, and none writes
    // the row's version, which is its daemon's own.
    let program = body.enrolling_program();
    let mut row = existing;
    for round in 0..ENROLL_ROUNDS {
        match row.take() {
            None if round == 0 => {
                return Ok(state
                    .agents
                    .create(
                        tid,
                        enroller,
                        body.machine_name.clone(),
                        body.machine_id.clone(),
                        body.os,
                        program,
                        String::new(), // agent_token_hash unused in JWT-only scheme
                        install,
                        new_device_policy(state),
                    )
                    .await?);
            }
            // The row the route read is gone (only an ephemeral row is ever
            // hard-deleted). A new one would skip the plan cap, so the device
            // enrolls again from the start instead.
            None => break,
            Some(live) if live.deleted_at.is_none() => {
                refuse_live_ephemeral(&live, true)?;
                let id = live
                    .id
                    .ok_or_else(|| ApiError::Internal("device missing _id".to_string()))?;
                match state
                    .agents
                    .rehydrate(id, &body.machine_name, body.os, &program, install.as_ref())
                    .await
                {
                    Ok(agent) => return Ok(agent),
                    // Removed after the read: decide again from the row as it is.
                    Err(DaoError::NotFound) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            Some(removed) => {
                let id = removed
                    .id
                    .ok_or_else(|| ApiError::Internal("device missing _id".to_string()))?;
                if let Err(e) = state
                    .hooks
                    .agent_revived(tid, id, &removed.machine_id)
                    .await
                {
                    tracing::error!(tenant = %tid, agent_id = %id, error = %e,
                        "enroll: a removed device's grants could not be dropped; not reviving it");
                    return Err(ApiError::ServiceUnavailable(
                        "This device was removed and could not be enrolled again just now. \
                         Retry with a new enrollment token."
                            .to_string(),
                    ));
                }
                if let Some(agent) = state
                    .agents
                    .revive(
                        &removed,
                        enroller,
                        body.machine_name.clone(),
                        body.os,
                        program.clone(),
                        install.clone(),
                        new_device_policy(state),
                    )
                    .await?
                {
                    tracing::info!(
                        tenant = %tid, agent_id = %id, removed_at = ?removed.deleted_at,
                        previous_owner = %removed.owner_user_id, owner = %enroller,
                        reset = ?grants_held(&removed, &new_device_policy(state)),
                        "enroll: a removed device enrolled again and starts from a new device's settings"
                    );
                    return Ok(agent);
                }
            }
        }
        row = state
            .agents
            .find_by_tenant_and_machine(tid, &body.machine_id)
            .await?;
    }
    Err(ApiError::Conflict(
        "This device's record changed while it enrolled (it was removed or enrolled again \
         at the same moment). Enroll it again with a new enrollment token."
            .to_string(),
    ))
}

/// #4352 — a standard token over a LIVE EPHEMERAL row: 409. A refresh would
/// keep the row ephemeral ([`AgentDao::rehydrate`] never changes its kind), and
/// the device, which records the row's kind (#4331), would remove it at its
/// next stop: a person who meant to make it permanent would lose it at the
/// next reboot. `spent` says whether the single-use token is spent already (a
/// later round of [`enroll_row`]), which decides how the retry is worded.
///
/// [`AgentDao::rehydrate`]: roomler_ai_services::dao::agent::AgentDao::rehydrate
fn refuse_live_ephemeral(row: &Agent, spent: bool) -> Result<(), ApiError> {
    if row.deleted_at.is_some() || !row.ephemeral {
        return Ok(());
    }
    let retry = if spent {
        " with a new enrollment token."
    } else {
        ". This enrollment token was not used: it works until it expires."
    };
    Err(ApiError::Conflict(format!(
        "This machine is enrolled in this organization as an ephemeral device, which removes \
         itself when it stops, and a standard enrollment token cannot make it permanent. \
         Remove the device on the Devices page first, then enroll it again{retry}"
    )))
}

/// The grants a removed device still held, by name, for the line a revive
/// logs: the trail of what the new device did NOT inherit. Informational only:
/// [`AgentDao::revive`] replaces the whole row, so a grant this list misses is
/// reset all the same. Names only, never a value (a connect code or an
/// authorized key does not belong in a log).
///
/// `new_device` is the access policy the revived row starts on (#3357). A
/// removed row that held that one, or the one nobody chose, held no grant.
///
/// [`AgentDao::revive`]: roomler_ai_services::dao::agent::AgentDao::revive
fn grants_held(a: &Agent, new_device: &AccessPolicy) -> Vec<&'static str> {
    let access = serde_json::to_value(&a.access_policy).ok();
    let access_unset = [&AccessPolicy::default(), new_device]
        .into_iter()
        .any(|p| serde_json::to_value(p).ok() == access);
    [
        ("ssh_policy", a.ssh_policy != SshPolicy::default()),
        ("exec_policy", a.exec_policy != ExecPolicy::default()),
        ("access_policy", !access_unset),
        (
            "peer_relay_policy",
            a.peer_relay_policy != PeerRelayPolicy::default(),
        ),
        (
            "external_access_policy",
            a.external_access_policy != ExternalAccessPolicy::default(),
        ),
        ("connect_code", a.connect_code.is_some()),
        ("desired_config", !a.desired_config.is_empty()),
        ("routes", !a.routes.is_empty()),
        ("key_rotation", a.key_rotation.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, held)| held.then_some(name))
    .collect()
}

/// FR-51 P2 — the ephemeral-key enrollment path. Differs from the standard
/// one in exactly the ways the spec derives:
///
/// * **create-only, never rehydrate** (F1): an ephemeral enrollment supplies
///   a fresh random machine_id per process, and a rehydrate affordance here
///   would let a key-holder TAKE OVER an existing device row by posting its
///   machine_id — so a duplicate is a final 409, not a revival.
/// * the org switch is re-checked on every use, AHEAD of the key's own
///   claim, so flipping it off revokes the whole class immediately and
///   burns no uses;
/// * the device cap runs BEFORE the use-claim, mirroring the single-use
///   path's order for the field-taught reason: a use burnt on a rejection
///   the operator must fix elsewhere would fail their retry a second time.
///   (A use IS burnt on the duplicate-machine_id 409 below — that one is
///   caller error, and claiming after create would let racing enrollments
///   overshoot the ceiling.)
async fn enroll_agent_ephemeral(
    state: &FleetState,
    tid: ObjectId,
    admin_uid: ObjectId,
    jti: &str,
    body: EnrollRequest,
) -> Result<Json<EnrollResponse>, ApiError> {
    // Gate 1 — the class switch (FR-51 §4). Default off; off = every
    // outstanding key stops working, on its next use, burning nothing.
    let tenant = state.tenants.base.find_by_id(tid).await?;
    if !tenant.settings.ephemeral_keys_enabled {
        return Err(ApiError::Forbidden(
            "Ephemeral enrollment keys are disabled for this organization".to_string(),
        ));
    }

    // Device cap — an ephemeral device consumes a slot while it exists
    // (FR-51 F5, the simple reading; the reaper is what gives them back).
    let used = state.agents.count_active_for_tenant(tid).await?;
    // FR-102 P4 — through core, which also counts the collision per org.
    if let Err(d) = roomler_core::quota::check(state, &tenant, quota::Limit::MaxDevices, used) {
        return Err(ApiError::Forbidden(format!(
            "Device limit reached for the {:?} plan ({} of {} devices used). \
             Upgrade the plan or remove a device first.",
            d.plan, d.used, d.max
        )));
    }

    // The atomic use-claim: not revoked, not expired, ceiling not reached,
    // counter bumped — one operation, so racing replicas cannot overshoot
    // and a revocation lands on the very next use. It is this branch's
    // redemption, and what the agent mint below takes (#3328).
    let Some(used) = state.enrollment_keys.claim_use(tid, jti).await? else {
        let reason = state
            .enrollment_keys
            .refusal_reason(tid, jti)
            .await
            .unwrap_or(roomler_ai_services::dao::enrollment_key::KeyRefusal::Unknown);
        tracing::warn!(tenant_id = %tid, jti, reason = reason.as_str(),
            "fr-51: ephemeral enrollment key refused");
        return Err(ApiError::Unauthorized(format!(
            "This enrollment key was refused ({})",
            reason.as_str()
        )));
    };
    let key = used.key();
    let key_id = key
        .id
        .ok_or_else(|| ApiError::Internal("enrollment key missing _id".to_string()))?;

    // FR-102 P3 — the same install claim as the standard path records.
    let install = body.install.as_ref().map(InstallInfo::clamped);
    // #3565 — the same enrolling program too, and no version for the row.
    let program = body.enrolling_program();
    let agent = match state
        .agents
        .create_ephemeral(
            tid,
            admin_uid,
            body.machine_name,
            body.machine_id,
            body.os,
            program,
            key_id,
            key.ephemeral_ttl_secs,
            install,
            new_device_policy(state),
        )
        .await
    {
        Ok(a) => a,
        Err(roomler_ai_services::dao::base::DaoError::DuplicateKey(_)) => {
            return Err(ApiError::Conflict(
                "A device with this machine_id is already enrolled in this organization; \
                 an ephemeral enrollment never revives or replaces an existing device"
                    .to_string(),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let agent_id = agent
        .id
        .ok_or_else(|| ApiError::Internal("device missing _id".to_string()))?;

    // Control 4 — the per-use audit row: the record that outlives the device
    // row (which will hard-delete). Best-effort — the atomic claim above is
    // the enforcement; losing the record is logged, never a refusal.
    if let Err(e) = state
        .enrollment_keys
        .record_use(tid, key_id, agent_id, &agent.machine_id, &agent.name)
        .await
    {
        tracing::warn!(%agent_id, %key_id, %e, "fr-51: enrollment key use-record failed");
    }
    tracing::info!(
        tenant_id = %tid, %agent_id, %key_id, name = %agent.name,
        uses = key.uses, max_uses = key.max_uses,
        "fr-51: ephemeral device enrolled"
    );

    // FR-103 — at the row's generation. An ephemeral row is always new
    // (never rehydrated), so that is 0; reading it keeps the rule in one place.
    let agent_token = state.auth.issue_agent_token(
        AgentEnrollment::EphemeralKey(used),
        agent_id,
        agent.token_gen,
        Some(state.settings.rc.agent_token_ttl_secs),
    )?;
    Ok(Json(EnrollResponse {
        agent_id: agent_id.to_hex(),
        tenant_id: tid.to_hex(),
        agent_token,
        ephemeral: true,
    }))
}

/// FR-103 — what `POST /api/agent/self/renew` answers.
#[derive(Debug, Serialize, Deserialize)]
pub struct RenewedAgentToken {
    /// A fresh agent token for the same device, at the row's generation.
    pub agent_token: String,
    /// When it expires, RFC 3339. The device renews again well before then.
    pub expires_at: String,
}

/// POST /api/agent/self/renew — FR-103: a device buys a fresh agent token
/// with the one it holds, so a device that keeps running never drops off on
/// its enrollment anniversary.
///
/// The decision is `AuthAgent`'s, with one difference: the presented token
/// may be up to `RENEWAL_GRACE_SECS` past its `exp`, so a device that slept
/// through its anniversary updates (the release routes are unauthenticated),
/// renews and reconnects by itself. A deleted or quarantined device, or a
/// token from before a removal, is refused as everywhere.
///
/// Idempotent: the old token stays valid until its own `exp` (no rotation,
/// FR-103 §6), so a lost response costs nothing and the device asks again.
/// `rc.token_renewal = false` answers 404, and the device keeps its token.
pub async fn self_renew(
    State(state): State<FleetState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<RenewedAgentToken>, ApiError> {
    if !state.settings.rc.token_renewal {
        return Err(ApiError::NotFound(
            "token renewal is switched off on this server".to_string(),
        ));
    }
    let agent = crate::auth_agent::authenticate_for_renewal(&state, &headers).await?;
    let ttl = state.settings.rc.agent_token_ttl_secs;
    let agent_token = state.auth.renew_agent_token(
        agent.agent_id,
        agent.tenant_id,
        agent.agent.token_gen,
        Some(ttl),
    )?;
    let expires = chrono::Utc::now() + chrono::Duration::seconds(ttl as i64);
    let expires_at = expires.to_rfc3339();
    // The device list's "credential expires" follows the renewal now, not the
    // next connect: the device keeps its socket and presents this token only
    // when it reconnects, which can be weeks away. That connect stamps what it
    // actually presents, so a device that lost this answer is corrected there.
    // Best-effort, like the connect's stamp.
    if let Err(e) = state
        .agents
        .stamp_token_exp(agent.agent_id, expires.timestamp())
        .await
    {
        tracing::warn!(agent_id = %agent.agent_id, %e, "fr-103: could not record the renewed expiry");
    }
    tracing::info!(
        tenant_id = %agent.tenant_id, agent_id = %agent.agent_id,
        token_gen = agent.agent.token_gen, %expires_at,
        "fr-103: agent token renewed"
    );
    Ok(Json(RenewedAgentToken {
        agent_token,
        expires_at,
    }))
}

/// FR-155 — what `POST /api/agent/self/rotate` takes.
#[derive(Debug, Deserialize)]
pub struct RotateRequest {
    /// Base64 of 32 random bytes. The server keeps only its sha256, which
    /// lets the device ask again for an answer that was lost.
    pub rotation_key: String,
}

/// The rotation key's sha256 as lowercase hex, or `None` unless it is the
/// standard base64 of exactly 32 bytes.
fn rotation_key_sha256(rotation_key: &str) -> Option<String> {
    use base64::Engine as _;
    use sha2::Digest as _;
    let key = base64::engine::general_purpose::STANDARD
        .decode(rotation_key)
        .ok()?;
    (key.len() == 32).then(|| hex::encode(sha2::Sha256::digest(&key)))
}

/// A first commit waits this long after the device's last rotation.
const ROTATION_INTERVAL_MS: i64 = 60 * 60 * 1000;

/// What `POST /api/agent/self/rotate` answers when it mints nothing: an
/// [`ApiError`], or 429 for a first call within the hour of the device's last
/// rotation.
#[derive(Debug)]
pub enum RotateError {
    Api(ApiError),
    RateLimited,
}

impl From<ApiError> for RotateError {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

impl axum::response::IntoResponse for RotateError {
    fn into_response(self) -> axum::response::Response {
        match self {
            Self::Api(e) => e.into_response(),
            Self::RateLimited => (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({
                    "error": "rate_limited",
                    "message": "this device rotated its token less than an hour ago; try again later",
                })),
            )
                .into_response(),
        }
    }
}

/// One rotation decision's audit row: who asked, from where, with which
/// generation. Every outcome of the route goes through [`Self::record`], also
/// the work of a commit (`crate::rotation_work::run`).
pub(crate) struct RotationAudit<'a> {
    pub(crate) state: &'a FleetState,
    pub(crate) caller: crate::auth_agent::RotationCaller,
    pub(crate) client_ip: Option<String>,
}

impl RotationAudit<'_> {
    /// Best-effort: a failed write is logged and never changes the answer.
    pub(crate) async fn record(&self, decision: &str, reason: Option<&str>, gen_to: Option<u32>) {
        let event = roomler_ai_remote_control::models::TokenRotationAuditEvent {
            id: None,
            tenant_id: self.caller.tenant_id,
            agent_id: self.caller.agent_id,
            at: DateTime::now(),
            decision: decision.to_string(),
            reason: reason.map(str::to_string),
            client_ip: self.client_ip.clone(),
            gen_from: self.caller.generation,
            gen_to,
        };
        if let Err(e) = self.state.token_rotation_audit.record(&event).await {
            tracing::warn!(
                agent_id = %self.caller.agent_id, decision, %e,
                "fr-155: could not record the rotation decision"
            );
        }
    }
}

/// POST /api/agent/self/rotate — FR-155: a device trades its agent token for
/// one of the next generation, and a token of any generation below it is
/// refused from then on (`generation_refusal`). Body
/// `{"rotation_key": "<base64 of 32 random bytes>"}`; the answer is the
/// renewal's shape, minted at G+1.
///
/// Admission is its own path (`auth_agent::authenticate_for_rotation`, then
/// the row and `auth_agent::rotation_admission`). A token of the row's
/// generation is a first call, committed by one conditional update
/// (`AgentDao::rotate_token`): one rotation per generation, and at most one
/// first rotation an hour per device (429 above it). A token one generation
/// below, with the rotation key of the rotation that made the row's
/// generation, asks again for an answer that was lost: it is minted at the
/// row's generation, nothing else changes, and the hour does not apply. The
/// work a commit starts runs in a task of its own to its end, and both
/// answers come after it (FR-155 P1e, `crate::rotation_work`).
///
/// 404 to a first call while `rc.agent_token_rotation` is off (a call asking
/// again is answered either way, so switching it off never leaves a device
/// without the answer to a rotation already made), and to every call while
/// `rc.token_generation_check` is off. Each decision is audited
/// (`token_rotation_audit`) with the caller's address and the generations.
pub async fn self_rotate(
    State(state): State<FleetState>,
    headers: axum::http::HeaderMap,
    PeerAddr(peer): PeerAddr,
    body: Result<Json<RotateRequest>, JsonRejection>,
) -> Result<Json<RenewedAgentToken>, RotateError> {
    let client_ip = client_ip_or_peer(&headers, peer, state.settings.app.rate_limit_trusted_hops)
        .map(|ip| ip.to_string());
    let caller = crate::auth_agent::authenticate_for_rotation(&state, &headers);

    // Before anything else, as renewal's switch is: a rotation that refuses
    // nothing must never be recorded as done on a device.
    if !state.settings.rc.token_generation_check {
        if let Ok(caller) = caller {
            let audit = RotationAudit {
                state: &state,
                caller,
                client_ip,
            };
            audit
                .record("unsupported", Some("token_generation_check"), None)
                .await;
        }
        return Err(ApiError::NotFound(
            "token rotation is switched off on this server".to_string(),
        )
        .into());
    }
    // A token that does not verify names no device: refused, with no row.
    let caller = caller?;
    let audit = RotationAudit {
        state: &state,
        caller,
        client_ip,
    };

    // The row on the primary, tombstone included, so a removed device is told so.
    let agent = match state
        .agents
        .find_any_in_tenant_on_the_primary(caller.tenant_id, caller.agent_id)
        .await
    {
        Ok(agent) => agent,
        Err(DaoError::NotFound) => {
            audit.record("refused", Some("row_gone"), None).await;
            return Err(ApiError::Unauthorized("no such device".to_string()).into());
        }
        Err(e) => return Err(ApiError::Internal(format!("device lookup: {e}")).into()),
    };
    if let Some(reason) = crate::auth_agent::refusal_reason(&agent) {
        let code = if agent.deleted_at.is_some() {
            "removed"
        } else {
            "quarantined"
        };
        audit
            .record("refused", Some(code), Some(agent.token_gen))
            .await;
        return Err(ApiError::Unauthorized(reason.to_string()).into());
    }

    // The body, once the caller is known (#4187's order).
    let key_sha256 = match body {
        Err(rejection) => {
            audit
                .record("refused", Some("invalid_request"), Some(agent.token_gen))
                .await;
            return Err(ApiError::from(rejection).into());
        }
        Ok(Json(request)) => match rotation_key_sha256(&request.rotation_key) {
            Some(hash) => hash,
            None => {
                audit
                    .record("refused", Some("invalid_request"), Some(agent.token_gen))
                    .await;
                return Err(ApiError::BadRequest(
                    "rotation_key must be the base64 of 32 bytes".to_string(),
                )
                .into());
            }
        },
    };

    let now = chrono::Utc::now();
    match crate::auth_agent::rotation_admission(
        caller.generation,
        caller.exp,
        now.timestamp(),
        agent.token_gen,
        agent.token_rotation.as_ref(),
        &key_sha256,
    ) {
        crate::auth_agent::RotationAdmission::Replay => {
            return answer_again(&state, &audit, &agent).await;
        }
        crate::auth_agent::RotationAdmission::Refused(refusal) => {
            return refuse_rotation(&audit, refusal, agent.token_gen).await;
        }
        crate::auth_agent::RotationAdmission::First => {}
    }
    if !state.settings.rc.agent_token_rotation {
        audit
            .record(
                "unsupported",
                Some("agent_token_rotation"),
                Some(agent.token_gen),
            )
            .await;
        return Err(ApiError::NotFound(
            "token rotation is switched off on this server".to_string(),
        )
        .into());
    }
    let Some(next_gen) = caller.generation.checked_add(1) else {
        return refuse_rotation(
            &audit,
            crate::auth_agent::RotationRefusal::Generation,
            agent.token_gen,
        )
        .await;
    };

    let ttl = state.settings.rc.agent_token_ttl_secs;
    let expires = now + chrono::Duration::seconds(ttl as i64);
    let rotation = roomler_ai_remote_control::models::TokenRotation {
        generation: next_gen,
        key_sha256,
        at: DateTime::from_millis(now.timestamp_millis()),
        settled_at: None,
    };
    let last_rotation_before = DateTime::from_millis(now.timestamp_millis() - ROTATION_INTERVAL_MS);
    let committed = state
        .agents
        .rotate_token(
            caller.tenant_id,
            caller.agent_id,
            caller.generation,
            &rotation,
            last_rotation_before,
            expires.timestamp(),
        )
        .await
        .map_err(|e| ApiError::Internal(format!("token rotation: {e}")))?;
    if committed {
        // FR-155 P1e — the work the commit starts (the sweep, the control
        // event, the `first` row, the hook, the row's mark) runs in a task of
        // its own, to its end, and the answer is minted once it has ended
        // (`rotation_work`). This pod's answers asked again wait for it from
        // here on.
        let running = state
            .rotations_in_flight
            .start(caller.tenant_id, caller.agent_id, next_gen);
        let work = tokio::spawn(crate::rotation_work::run(
            state.clone(),
            caller,
            audit.client_ip.clone(),
            rotation.key_sha256.clone(),
            running,
        ));
        if let Err(e) = work.await {
            tracing::error!(
                tenant_id = %caller.tenant_id, agent_id = %caller.agent_id,
                generation = next_gen, error = %e,
                "fr-155: the work of a rotation's commit ended in an error; the new token is answered"
            );
        }
        let agent_token = state
            .auth
            .renew_agent_token(caller.agent_id, caller.tenant_id, next_gen, Some(ttl))
            .map_err(ApiError::from)?;
        let expires_at = expires.to_rfc3339();
        tracing::info!(
            tenant_id = %caller.tenant_id, agent_id = %caller.agent_id,
            from = caller.generation, to = next_gen, %expires_at,
            "fr-155: agent token rotated"
        );
        return Ok(Json(RenewedAgentToken {
            agent_token,
            expires_at,
        }));
    }

    // The update matched nothing: read the row again, on the primary, and
    // say why. The answer to a rotation made with this same key is given; a
    // row that meets every condition of the update but the hour waits (429);
    // anything else is refused.
    let row = match state
        .agents
        .find_any_in_tenant_on_the_primary(caller.tenant_id, caller.agent_id)
        .await
    {
        Ok(row) => row,
        Err(DaoError::NotFound) => {
            audit.record("refused", Some("row_gone"), None).await;
            return Err(ApiError::Unauthorized("no such device".to_string()).into());
        }
        Err(e) => return Err(ApiError::Internal(format!("device lookup: {e}")).into()),
    };
    if let Some(reason) = crate::auth_agent::refusal_reason(&row) {
        let code = if row.deleted_at.is_some() {
            "removed"
        } else {
            "quarantined"
        };
        audit
            .record("refused", Some(code), Some(row.token_gen))
            .await;
        return Err(ApiError::Unauthorized(reason.to_string()).into());
    }
    match crate::auth_agent::rotation_admission(
        caller.generation,
        caller.exp,
        now.timestamp(),
        row.token_gen,
        row.token_rotation.as_ref(),
        &rotation.key_sha256,
    ) {
        crate::auth_agent::RotationAdmission::Replay => answer_again(&state, &audit, &row).await,
        crate::auth_agent::RotationAdmission::Refused(refusal) => {
            refuse_rotation(&audit, refusal, row.token_gen).await
        }
        crate::auth_agent::RotationAdmission::First => {
            let within_the_hour = row
                .token_rotation
                .as_ref()
                .is_some_and(|last| last.at >= last_rotation_before);
            if within_the_hour {
                audit
                    .record("rate_limited", None, Some(row.token_gen))
                    .await;
                tracing::info!(
                    agent_id = %caller.agent_id, row_gen = row.token_gen,
                    "fr-155: a first rotation within the hour of the last one waits"
                );
                return Err(RotateError::RateLimited);
            }
            // Every condition holds as read, yet the update matched nothing.
            audit
                .record("refused", Some("not_committed"), Some(row.token_gen))
                .await;
            tracing::warn!(
                agent_id = %caller.agent_id, row_gen = row.token_gen,
                "fr-155: the rotation's update matched nothing on a row that meets its conditions"
            );
            Err(ApiError::Unauthorized("the rotation was not committed".to_string()).into())
        }
    }
}

/// The answer to the row's last rotation, asked again: minted at the row's
/// generation, and the row is not written. While the rotation is on, it is
/// given once the work of that rotation's commit has ended, waited for at
/// most `rotation_work::REPLAY_WAIT_SECS` (FR-155 P1e, `rotation_work`).
async fn answer_again(
    state: &FleetState,
    audit: &RotationAudit<'_>,
    row: &Agent,
) -> Result<Json<RenewedAgentToken>, RotateError> {
    if state.rc_hub.token_rotation() {
        crate::rotation_work::wait_for_the_work(
            state,
            audit.caller.tenant_id,
            audit.caller.agent_id,
            row,
        )
        .await;
    }
    let ttl = state.settings.rc.agent_token_ttl_secs;
    let agent_token = state
        .auth
        .renew_agent_token(
            audit.caller.agent_id,
            audit.caller.tenant_id,
            row.token_gen,
            Some(ttl),
        )
        .map_err(ApiError::from)?;
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(ttl as i64)).to_rfc3339();
    audit.record("replay", None, Some(row.token_gen)).await;
    tracing::info!(
        tenant_id = %audit.caller.tenant_id, agent_id = %audit.caller.agent_id,
        token_gen = row.token_gen, %expires_at,
        "fr-155: the answer to the device's last rotation, asked again"
    );
    Ok(Json(RenewedAgentToken {
        agent_token,
        expires_at,
    }))
}

/// A 401 for a token the rotation's admission does not admit, audited.
async fn refuse_rotation(
    audit: &RotationAudit<'_>,
    refusal: crate::auth_agent::RotationRefusal,
    row_gen: u32,
) -> Result<Json<RenewedAgentToken>, RotateError> {
    audit
        .record("refused", Some(refusal.code()), Some(row_gen))
        .await;
    tracing::info!(
        agent_id = %audit.caller.agent_id, reason = refusal.code(),
        token_gen = audit.caller.generation, row_gen,
        "fr-155: refusing a token rotation"
    );
    Err(ApiError::Unauthorized(refusal.message().to_string()).into())
}

/// POST /api/agent/self/unenroll — an EPHEMERAL device removes itself
/// (FR-51 P3): the daemon calls this on SIGTERM/SIGINT so a clean stop
/// reaps in seconds instead of on the inactivity deadline.
///
/// Authenticated by the agent's own JWT via [`AuthAgent`], which also
/// enforces that the row still exists — so the second call after a
/// successful first one is a 401, which the agent deliberately treats as
/// "already gone".
///
/// ⚠️ ONLY an ephemeral row may take this path. A permanent device removing
/// itself would let a compromised host erase its own fleet record (and its
/// tombstone is the thing that lets it revive in place); a permanent
/// device's removal stays an admin decision. The refusal is 403, loudly.
pub async fn self_unenroll(
    State(state): State<FleetState>,
    agent: crate::auth_agent::AuthAgent,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !agent.agent.ephemeral {
        return Err(ApiError::Forbidden(
            "Only an ephemeral device may unenroll itself; removal of a permanent \
             device is an admin action"
                .to_string(),
        ));
    }
    // The reason is what keeps the removal's kick from telling a device that
    // is already leaving (#2267).
    let released = crate::removal::remove_agent_device(
        &state,
        &agent.agent,
        crate::removal::SELF_UNENROLL_REASON,
    )
    .await?;
    tracing::info!(
        tenant_id = %agent.tenant_id, agent_id = %agent.agent_id, name = %agent.agent.name,
        overlay_released = released.is_some(),
        "fr-51: ephemeral device unenrolled itself"
    );
    Ok(Json(serde_json::json!({
        "removed": true,
        "overlay_released": released.is_some(),
    })))
}

// ────────────────────────────────────────────────────────────────────────────
// Agent CRUD
// ────────────────────────────────────────────────────────────────────────────

/// Phase A-1 three-state presence (see `to_agent_response`); a tunnel
/// client's reads the same three words (#4553, `tunnel_client_presence`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentPresence {
    /// An rc socket is registered on some pod — Connect will work. For a
    /// tunnel client: its tunnel socket is.
    Online,
    /// Heartbeat trail fresh but no pod claims the socket — amber. For a
    /// tunnel client only while the directory cannot answer.
    Stale,
    Offline,
}

#[derive(Debug, Serialize)]
pub struct AgentResponse {
    pub id: String,
    pub tenant_id: String,
    pub owner_user_id: String,
    pub name: String,
    /// Admin-set friendly label; display-only (the technical `name` is what
    /// the overlay/MagicDNS label derives from). Absent = show `name`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Admin-set fleet labels.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub machine_id: String,
    pub os: OsKind,
    /// The version the device's daemon reported in its hello, and `""` while
    /// it has not reported one yet (#3565: an enrollment writes none). Kept a
    /// string on the wire, so a client that reads it as one keeps working.
    pub agent_version: String,
    /// #3565 — the program that enrolled the device, and its version
    /// (`{name, version}`). Omitted for a row whose latest enrollment came
    /// before the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enrolling_program: Option<EnrollingProgram>,
    /// FR-27 — the `roomler-desktop` version installed on the host, as the
    /// device last reported it. Omitted when there is none / it could not be
    /// read / the agent predates the field: the grid must not turn three
    /// different situations into one string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub companion_version: Option<String>,
    /// FR-92 P5b — keep busy as the device last reported it. Omitted when the
    /// device does not say (no keep busy there, an older agent, a supervised
    /// Mac's daemon): unknown, never "off".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_busy: Option<roomler_ai_remote_control::models::KeepBusyBrief>,
    /// FR-55 P4 — the device's power posture as it last reported it. Omitted
    /// when it does not say (an agent before P4): unknown, never `never`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power: Option<roomler_ai_remote_control::models::PowerBrief>,
    /// FR-55 P4 — on a device that is not online: it announced it was going
    /// to sleep, since when, and its posture then. Omitted otherwise, so
    /// "offline" with no `sleep` means no reason was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sleep: Option<roomler_ai_remote_control::models::SleepView>,
    pub status: AgentStatus,
    /// FR-51 — this device enrolled as temporary: the reaper removes it after
    /// its inactivity TTL, and removal is final (hard delete, no tombstone).
    /// The grid badges it so an operator is never surprised by the vanishing.
    pub ephemeral: bool,
    /// FR-51 P4 — the per-device inactivity deadline override, for the badge
    /// tooltip. Absent = the server default applies (and on a permanent
    /// device the field is meaningless and always absent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ephemeral_ttl_secs: Option<u64>,
    /// Three-state truth: `online` | `stale` | `offline` (Phase A-1).
    pub presence: AgentPresence,
    /// Back-compat bool = `presence == online` (a socket is actually
    /// registered; pre-A-1 this also counted heartbeat-only agents,
    /// which is what showed green on dead sockets).
    pub is_online: bool,
    pub last_seen_at: String,
    /// The device's [`AccessPolicy`], its ids as 24-hex strings (#4189).
    pub access_policy: AccessPolicyView,
    /// Subnet-router CIDRs this agent advertises for the mesh (Phase 2). The
    /// `roomler socks5` mesh longest-prefix-matches a LAN target IP
    /// against these to pick the covering agent, which then dials the real
    /// IP. Admin-managed here; still gated by the tenant's `tunnel_policies`.
    pub routes: Vec<String>,
    /// Subnet CIDRs the agent itself ADVERTISES it can route (from its
    /// `advertise_routes` config, sent on `rc:agent.hello`). Untrusted
    /// suggestions the admin approves into `routes`. Empty for pre-feature agents.
    pub advertised_routes: Vec<String>,
    /// Codec + HW backend availability advertised by the agent in its
    /// most recent rc:agent.hello. Default empty for pre-2A.1 agents
    /// that haven't reconnected since the schema change.
    pub capabilities: roomler_ai_remote_control::models::AgentCaps,
    /// Multi-region relay PoPs: the agent's nearest relay region (derived
    /// from its STUN probe reports). `None` = never probed / all timed out —
    /// the default region serves it.
    pub relay_home: Option<String>,
    /// Fleet-RPC gate 3 as stored (`docs/fleet-rpc.md`), or `None` when this
    /// device's policy is indistinguishable from the untouched default.
    ///
    /// ⚠️ Returning this at all is not cosmetic. The policy dialogs PUT the
    /// WHOLE shape, so a dialog that cannot read the current policy opens on
    /// its closed default and the next save REPLACES the real one — silently
    /// dropping an `allowed_user_ids` restriction, which widens the device
    /// from "these three people" to "anyone holding the bit".
    ///
    /// ⚠️ And `Option`, not "always `Some`", for the mirror-image reason: the
    /// stored model cannot tell a device nobody configured from one explicitly
    /// saved as all-defaults, so `None` is the honest answer for that shape and
    /// leaves the dialog on its own closed default. See [`Self::ssh_policy`],
    /// where the difference has teeth.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_policy: Option<crate::agent_exec::ExecPolicyBody>,
    /// FR-94 — an administrator anchored this Windows device for SYSTEM
    /// exec: when, and by whom (a user id). Absent on every unanchored device.
    /// Plain strings, like every id and timestamp here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_anchor: Option<ExecAnchorView>,
    /// FR-103 — when the agent token this device last connected with
    /// expires, so a device nearing its anniversary can be found (and
    /// re-enrolled, if it is too old to renew itself) before it drops.
    /// Absent until the device connects once after FR-103.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_expires_at: Option<String>,
    /// FR-102 P3 — how the device was installed, as its enroll said
    /// (`{method, scope}`; `method: "unknown"` for an agent from before P3).
    /// Absent on a row created before the install trace existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallInfo>,
    /// Roomler-SSH gate 3 as stored, with the same replace-on-save warning as
    /// [`Self::exec_policy`] — and this is the one that makes `Option`
    /// load-bearing rather than tidy.
    ///
    /// The MODEL's default `account_mode` is `daemon` (SYSTEM / root); the
    /// DIALOG's is `console_user`, deliberately, so that an admin who turns SSH
    /// on without reading the selector does not get a root shell. Sending the
    /// model default for every unconfigured device would pre-select `daemon` in
    /// that dialog and undo exactly that protection — so a policy equal to the
    /// default is reported as absent instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_policy: Option<roomler_ai_remote_control::models::SshPolicyBody>,
    /// FR-52 gate 2 as stored, with the same replace-on-save warning as
    /// [`Self::exec_policy`]: the dialog PUTs the WHOLE shape, so without
    /// this a save would silently drop a narrowed permission ceiling or an
    /// expiry — and here that widens what an OUTSIDER may do.
    ///
    /// ⚠️ The device's **connect code** is deliberately NOT here. This route
    /// needs only tenant membership, and the code is the address a stranger
    /// dials; handing it to every member is a wider audience than the admin
    /// who is supposed to be handing it out. It is read from
    /// `GET /tenant/{id}/external-access`, behind `MANAGE_AGENTS`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_access_policy: Option<crate::external_access::ExternalAccessPolicyBody>,
    /// Remote config — what an operator has ASKED this device to run, and what
    /// the device SAID it did (`docs/remote-config.md`).
    ///
    /// Absent when nothing has ever been requested. The two halves have to
    /// travel together: a report alone cannot be read (it may be about an
    /// older revision), and a request alone cannot be read either (a pending
    /// change and a refused one look identical without the answer).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_config: Option<RemoteConfigView>,
    /// FR-40 — the device's overlay (WireGuard) PUBLIC key as it last joined
    /// with, server-verified. Absent until the device has joined the overlay
    /// on a server that stamps it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay_public_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay_key_epoch: Option<u32>,
    /// FR-40 — the standing rotation order and where it stands. Absent when
    /// no rotation was ever ordered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_rotation: Option<KeyRotationView>,
    /// FR-100 P1a — the public half of the device key this enrollment last
    /// said hello with (a P-256 point, standard base64), and its fingerprint
    /// as a person reads it. Both absent until the device sends a key: an
    /// agent that predates it, or one that could not keep it on disk. A hint
    /// for a browser's first pin, never an authority.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_auth_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_auth_fingerprint: Option<String>,
}

/// A device's [`AccessPolicy`] as its detail and the device list answer it
/// (#4189): `allowed_role_ids` and `allowed_user_ids` as 24-hex strings, where
/// the model serialises bson's `{"$oid": …}`. Every other field is the
/// model's, under the same key. A save sends this shape straight back: the
/// request reads an [`AccessPolicy`], whose ids take the hex as well as
/// `{"$oid": …}`, so the same ObjectIds are stored.
#[derive(Debug, Serialize)]
pub struct AccessPolicyView {
    pub consent_mode: Option<ConsentMode>,
    pub prompt_owner: Option<bool>,
    pub allowed_role_ids: Vec<String>,
    pub allowed_user_ids: Vec<String>,
    pub auto_terminate_idle_minutes: Option<u32>,
    pub input_mode: Option<InputMode>,
    pub rc_overlay: Option<bool>,
    pub rc_overlay_auto: Option<bool>,
    pub lock_on_end: Option<LockOnEnd>,
}

impl From<AccessPolicy> for AccessPolicyView {
    fn from(policy: AccessPolicy) -> Self {
        // Every field by name: one added to the model stops this compiling,
        // so it cannot reach the answer in its bson form unseen.
        let AccessPolicy {
            consent_mode,
            prompt_owner,
            allowed_role_ids,
            allowed_user_ids,
            auto_terminate_idle_minutes,
            input_mode,
            rc_overlay,
            rc_overlay_auto,
            lock_on_end,
        } = policy;
        let hex =
            |ids: Vec<ObjectId>| -> Vec<String> { ids.into_iter().map(|id| id.to_hex()).collect() };
        Self {
            consent_mode,
            prompt_owner,
            allowed_role_ids: hex(allowed_role_ids),
            allowed_user_ids: hex(allowed_user_ids),
            auto_terminate_idle_minutes,
            input_mode,
            rc_overlay,
            rc_overlay_auto,
            lock_on_end,
        }
    }
}

/// FR-40 — one device's overlay-key rotation as the dashboard reads it:
/// the order, the device's answer (if any) and ONE server-resolved state.
#[derive(Debug, Serialize)]
pub struct KeyRotationView {
    pub request_id: String,
    pub requested_at: String,
    pub requested_by: String,
    /// FR-40 P2 — set when the SERVER placed the order (`key_retired`: the
    /// device presented a retired key at its join); `requested_by` is then
    /// the zero id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<String>,
    /// P1c — the key the device held when the order was placed; the grid's
    /// current key next to it is the rotation made visible.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_key_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<KeyRotationReportView>,
    pub state: KeyRotationState,
}

#[derive(Debug, Serialize)]
pub struct KeyRotationReportView {
    pub request_id: String,
    pub outcome: roomler_ai_remote_control::models::KeyRotationOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_public_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_public_key: Option<String>,
    pub key_epoch: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub reported_at: String,
}

/// Where a rotation order stands. Resolved ONCE, here, from the order, the
/// device's report and the key the device has since JOINED with — because
/// "the device says it rotated" and "the device is on the mesh under the new
/// key" are different facts, and only the second is one the server verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyRotationState {
    /// Ordered while the device was offline; it is ordered again on its next
    /// connect (reconcile-on-connect).
    Queued,
    /// Pushed to a live socket; no answer for THIS order yet.
    Delivered,
    /// The device reported `rotated` and is expected to re-join within
    /// seconds; its last verified join still shows the previous key.
    Rotating,
    /// The device reported `rotated` AND has since joined under the key it
    /// reported. Done.
    Rotated,
    /// The device reported `rotated` long enough ago that it should have
    /// re-joined by now, and its last verified join still shows another key —
    /// read the device log.
    ReportedNotJoined,
    /// The device refused — `report.outcome` says which refusal.
    Refused,
    /// Mint or persist failed on the device; `report.detail` says why. The
    /// device's identity is unchanged.
    Failed,
    /// Queued for a device whose agent predates `key-rotate`: it will not act
    /// on the order until it is updated.
    Unsupported,
}

/// A `rotated` report older than this with no matching join is a problem,
/// not a device that is still reconnecting.
const KEY_ROTATION_REJOIN_GRACE_SECS: i64 = 60;

fn key_rotation_view(
    request: Option<roomler_ai_remote_control::models::KeyRotationRequest>,
    report: Option<roomler_ai_remote_control::models::KeyRotationReport>,
    identity: Option<&roomler_ai_remote_control::models::OverlayIdentity>,
    caps: &roomler_ai_remote_control::models::AgentCaps,
) -> Option<KeyRotationView> {
    let req = request?;
    // Only a report about THIS order counts — an answer to a superseded one
    // says nothing about it (the remote-config revision rule).
    let current = report.as_ref().filter(|r| r.request_id == req.request_id);
    // P1c — the join is the proof. A device that has joined under a key
    // different from the one it held when the order was placed HAS rotated:
    // whatever the report says (a refusal for this order can only be the
    // duplicate-delivery race), and whether a report arrived at all (it rides
    // the dying session and was lost in the second field run).
    let moved = match (req.public_key_before.as_deref(), identity) {
        (Some(before), Some(id)) => {
            id.public_key != before
                && id.joined_at.timestamp_millis() >= req.requested_at.timestamp_millis()
        }
        _ => false,
    };
    let state = if moved {
        KeyRotationState::Rotated
    } else {
        key_rotation_state_from_report(&req, current, identity, caps)
    };
    Some(KeyRotationView {
        request_id: req.request_id,
        requested_at: fmt_dt(req.requested_at),
        requested_by: req.requested_by.to_hex(),
        trigger: req.trigger,
        delivered_at: req.delivered_at.map(fmt_dt),
        public_key_before: req.public_key_before,
        report: report.map(|r| KeyRotationReportView {
            request_id: r.request_id,
            outcome: r.outcome,
            old_public_key: r.old_public_key,
            new_public_key: r.new_public_key,
            key_epoch: r.key_epoch,
            detail: r.detail,
            reported_at: fmt_dt(r.reported_at),
        }),
        state,
    })
}

/// The report-driven half of the resolution (everything short of a verified
/// identity change).
fn key_rotation_state_from_report(
    req: &roomler_ai_remote_control::models::KeyRotationRequest,
    current: Option<&roomler_ai_remote_control::models::KeyRotationReport>,
    identity: Option<&roomler_ai_remote_control::models::OverlayIdentity>,
    caps: &roomler_ai_remote_control::models::AgentCaps,
) -> KeyRotationState {
    use roomler_ai_remote_control::models::{KeyRotationOutcome, RpcCap};

    match current.map(|r| r.outcome) {
        Some(KeyRotationOutcome::Rotated) => {
            let joined_under_new =
                match (current.and_then(|r| r.new_public_key.as_deref()), identity) {
                    (Some(new), Some(id)) => id.public_key == new,
                    _ => false,
                };
            if joined_under_new {
                KeyRotationState::Rotated
            } else {
                let age_secs = current
                    .map(|r| {
                        (DateTime::now().timestamp_millis() - r.reported_at.timestamp_millis())
                            / 1000
                    })
                    .unwrap_or(0);
                if age_secs <= KEY_ROTATION_REJOIN_GRACE_SECS {
                    KeyRotationState::Rotating
                } else {
                    KeyRotationState::ReportedNotJoined
                }
            }
        }
        Some(KeyRotationOutcome::Failed) => KeyRotationState::Failed,
        Some(
            KeyRotationOutcome::Disabled
            | KeyRotationOutcome::RateLimited
            | KeyRotationOutcome::Unsupported,
        ) => KeyRotationState::Refused,
        None if !caps.has_rpc(RpcCap::KeyRotate) => KeyRotationState::Unsupported,
        None if req.delivered_at.is_some() => KeyRotationState::Delivered,
        None => KeyRotationState::Queued,
    }
}

/// The remote-config state of one device, as the dashboard needs to read it.
///
/// Deliberately assembled here rather than serialising the two model fields
/// straight out. Beyond the usual `{"$oid": …}` problem, the honest answer to
/// "did this land?" is a comparison — desired revision vs reported revision vs
/// what the device is even capable of saying — and doing that comparison in
/// one place beats doing it in every client that asks.
#[derive(Debug, Serialize)]
pub struct RemoteConfigView {
    /// The keys under management, as requested.
    pub desired: DesiredConfigView,
    /// The device's last word, if it has said one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<ConfigReportView>,
    /// Where this stands, resolved server-side — see [`RemoteConfigState`].
    pub state: RemoteConfigState,
}

/// Where a device's remote config stands. One enum rather than three booleans
/// on the client, because these are mutually exclusive and a client that
/// derived them separately would eventually render two at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteConfigState {
    /// The device confirmed this exact revision, and everything asked for is
    /// in force.
    Applied,
    /// Confirmed, but some keys only take effect after a daemon restart. A
    /// SEPARATE state from `applied` on purpose: reporting them as one would
    /// tell an operator SSH is open while the device still refuses every
    /// session.
    NeedsRestart,
    /// The device refused — see `report.outcome` for which refusal. Both of
    /// them have a concrete next action, which is why they are surfaced rather
    /// than folded into "not applied".
    Refused,
    /// The device tried and failed; `report.detail` says why.
    Failed,
    /// Requested, and we are waiting for the device to say something about
    /// THIS revision. Includes "it has not reconnected yet" — reconcile
    /// happens on connect.
    Pending,
    /// The device's agent understands a pushed config but predates
    /// [`RpcCap::ConfigReport`], so it may well have applied this perfectly
    /// and will never say so. Distinct from `pending` because waiting is
    /// futile here and the fix is to update the device.
    ///
    /// [`RpcCap::ConfigReport`]: roomler_ai_remote_control::models::RpcCap::ConfigReport
    ReportsUnsupported,
    /// The device's agent predates `rc:agent.config` entirely — the push is
    /// not even sent. Nothing will happen until it is updated.
    PushUnsupported,
}

/// [`DesiredConfig`] with hex ids and an RFC3339 timestamp.
///
/// [`DesiredConfig`]: roomler_ai_remote_control::models::DesiredConfig
#[derive(Debug, Serialize)]
pub struct DesiredConfigView {
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_authorized_keys: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_account_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoder_cells_deny: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps_deny: Option<String>,
    /// FR-130 P1b — `on`, `off`, or `""` (a request to clear the device's
    /// key). Absent = not managed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_description: Option<String>,
    /// FR-132 P1 — the GPU-input denylist as pushed; `""` is a request to
    /// clear the device's key. Absent = not managed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zero_copy_deny: Option<String>,
    /// FR-135 §7.1 — the media paths sent back to their old code, as pushed;
    /// `""` is a request to clear the device's key. Absent = not managed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rc_media_legacy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

impl From<roomler_ai_remote_control::models::DesiredConfig> for DesiredConfigView {
    /// The ONE place a `DesiredConfig` becomes client-facing JSON.
    ///
    /// Extracted because it wasn't: the listing projected through this shape
    /// while `set_desired_config` returned the stored model directly, so the
    /// same object came back as `{"$oid": …}` / `{"$date": …}` from the write
    /// and as hex + RFC3339 from the read. The client stores the write's
    /// answer, so its `updated_at` was an object where its own type said
    /// string — measured against prod, 2026-08-24.
    fn from(d: roomler_ai_remote_control::models::DesiredConfig) -> Self {
        Self {
            revision: d.revision,
            exec_enabled: d.exec_enabled,
            ssh_enabled: d.ssh_enabled,
            ssh_authorized_keys: d.ssh_authorized_keys,
            ssh_account_mode: d.ssh_account_mode,
            ssh_port: d.ssh_port,
            encoder_cells_deny: d.encoder_cells_deny,
            fps_deny: d.fps_deny,
            color_description: d.color_description,
            zero_copy_deny: d.zero_copy_deny,
            rc_media_legacy: d.rc_media_legacy,
            updated_by: d.updated_by.map(|i| i.to_hex()),
            updated_at: d.updated_at.map(fmt_dt),
        }
    }
}

/// [`ConfigReport`] with an RFC3339 timestamp.
///
/// [`ConfigReport`]: roomler_ai_remote_control::models::ConfigReport
#[derive(Debug, Serialize)]
pub struct ConfigReportView {
    pub revision: u64,
    pub outcome: roomler_ai_remote_control::models::ConfigOutcome,
    pub live: Vec<String>,
    pub needs_restart: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub reported_at: String,
}

/// Resolve the desired config + the device's report + its capabilities into
/// the one thing a reader wants: where this stands.
///
/// ⚠️ The revision comparison is the load-bearing part. A report for an OLDER
/// revision is a device that has not caught up — which looks exactly like a
/// refusal if you only read `outcome`, and exactly like success if you only
/// read "there is a report". Both misreadings put a wrong answer on a screen
/// an operator is using to decide whether a device is safe.
fn remote_config_view(
    desired: roomler_ai_remote_control::models::DesiredConfig,
    report: Option<roomler_ai_remote_control::models::ConfigReport>,
    caps: &roomler_ai_remote_control::models::AgentCaps,
) -> Option<RemoteConfigView> {
    use roomler_ai_remote_control::models::{ConfigOutcome, RpcCap};

    if desired.is_empty() {
        return None;
    }
    let current = report.as_ref().filter(|r| r.revision == desired.revision);
    let state = match current.map(|r| r.outcome) {
        Some(ConfigOutcome::Applied | ConfigOutcome::Noop) => {
            // `needs_restart` beats `applied`: the half that is merely written
            // down is the half an operator will otherwise act on wrongly.
            if current.is_some_and(|r| !r.needs_restart.is_empty()) {
                RemoteConfigState::NeedsRestart
            } else {
                RemoteConfigState::Applied
            }
        }
        Some(ConfigOutcome::NotOptedIn | ConfigOutcome::NotPrimary) => RemoteConfigState::Refused,
        Some(ConfigOutcome::Failed) => RemoteConfigState::Failed,
        // No report for THIS revision. Which of the three "no answer" states
        // it is depends on what the device can do, not on how long we waited.
        None if !caps.has_rpc(RpcCap::Config) => RemoteConfigState::PushUnsupported,
        None if !caps.has_rpc(RpcCap::ConfigReport) => RemoteConfigState::ReportsUnsupported,
        None => RemoteConfigState::Pending,
    };
    Some(RemoteConfigView {
        desired: desired.into(),
        report: report.map(|r| ConfigReportView {
            revision: r.revision,
            outcome: r.outcome,
            live: r.live,
            needs_restart: r.needs_restart,
            detail: r.detail,
            reported_at: fmt_dt(r.reported_at),
        }),
        state,
    })
}

/// `None` for a policy that is byte-for-byte the untouched default — see
/// [`AgentResponse::ssh_policy`] for why that distinction has to survive to
/// the client rather than being flattened here.
fn configured_only<T: Default + PartialEq, B: From<T>>(policy: T) -> Option<B> {
    (policy != T::default()).then(|| policy.into())
}

/// FR-157 P2 — the device list's filter on a Mac's screen worker.
#[derive(Debug, Default, Deserialize)]
pub struct DeviceListFilter {
    /// `?gui_worker=<state>`: the org's online Macs whose word is that state
    /// (`unsupervised`, `attached`, `not-attached`, a newer agent's word as
    /// it is), or `unknown` for the ones that sent none. Read only while
    /// `rc.gui_worker_read` is on.
    #[serde(default)]
    pub gui_worker: Option<String>,
}

/// FR-157 P2 — why the device list refuses `?gui_worker=` while the read is
/// off: answered, never ignored, so an unfiltered list is never read as a
/// filtered one.
const GUI_WORKER_READ_OFF: &str =
    "the gui_worker filter is off on this server (ROOMLER__RC__GUI_WORKER_READ)";

pub async fn list_agents(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    Query(params): Query<PaginationParams>,
    Query(filter): Query<DeviceListFilter>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;

    if !state.tenants.is_member(tid, auth.user_id).await? {
        return Err(ApiError::NotAMember);
    }

    // FR-157 P2 — the filter is read after the tenant guard, like the list.
    let page = match filter.gui_worker.as_deref() {
        None => state.agents.list_for_tenant(tid, &params).await?,
        Some(_) if !state.settings.rc.gui_worker_read => {
            return Err(ApiError::BadRequest(GUI_WORKER_READ_OFF.to_string()));
        }
        Some("") => {
            return Err(ApiError::BadRequest(
                "gui_worker names no state".to_string(),
            ));
        }
        Some(word) => {
            state
                .agents
                .list_online_macs_by_gui_worker(tid, word, &params)
                .await?
        }
    };
    let redis_fresh = agent_presence_batch(&state, &page.items).await;
    let items: Vec<AgentResponse> = page
        .items
        .into_iter()
        .map(|a| {
            let fresh = a.id.map(|i| redis_fresh.contains(&i)).unwrap_or(false);
            to_agent_response(&state, a, fresh)
        })
        .collect();

    Ok(Json(serde_json::json!({
        "items": items,
        "total": page.total,
        "page": page.page,
        "per_page": page.per_page,
        "total_pages": page.total_pages,
    })))
}

pub async fn get_agent(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path((tenant_id, agent_id)): Path<(String, String)>,
) -> Result<Json<AgentResponse>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;
    let aid = ObjectId::parse_str(&agent_id)
        .map_err(|_| ApiError::BadRequest("Invalid agent_id".to_string()))?;

    if !state.tenants.is_member(tid, auth.user_id).await? {
        return Err(ApiError::NotAMember);
    }

    // LIVE: a removed device is a 404 here exactly as it is absent from the
    // listing (#1821 — this GET answered 200 with the whole tombstone).
    let agent = state.agents.find_live_in_tenant(tid, aid).await?;
    let redis_fresh = agent_presence_batch(&state, std::slice::from_ref(&agent)).await;
    let fresh = agent.id.map(|i| redis_fresh.contains(&i)).unwrap_or(false);
    Ok(Json(to_agent_response(&state, agent, fresh)))
}

#[derive(Debug, Deserialize)]
pub struct UpdateAgentRequest {
    pub name: Option<String>,
    /// Friendly display-only label. `Some("")` clears it (JSON has no clean
    /// "unset" distinct from absent through Option once, so empty = clear).
    pub display_name: Option<String>,
    /// Replace the whole tag list. Entries are trimmed, de-duped, capped.
    pub tags: Option<Vec<String>>,
    pub access_policy: Option<AccessPolicy>,
    /// Reassign the device owner (hex user id). `MANAGE_AGENTS` only.
    pub owner_user_id: Option<String>,
    /// Replace the advertised subnet-router CIDRs (mesh Phase 2). Each entry
    /// is validated + canonicalized by `normalize_routes`; an invalid CIDR
    /// fails the whole request with 400. `MANAGE_AGENTS` only.
    pub routes: Option<Vec<String>>,
}

/// Trim / drop-empties / de-dup (order-preserving) / cap a client-supplied
/// tag list. Shared by the agent and tunnel-client update routes.
pub fn normalize_tags(tags: Vec<String>) -> Result<Vec<String>, ApiError> {
    const MAX_TAGS: usize = 16;
    const MAX_TAG_LEN: usize = 40;
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t = t.trim();
        if t.is_empty() {
            continue;
        }
        if t.chars().count() > MAX_TAG_LEN {
            return Err(ApiError::BadRequest(format!(
                "Tag too long (max {MAX_TAG_LEN} chars)"
            )));
        }
        if !out.iter().any(|e| e == t) {
            out.push(t.to_string());
        }
    }
    if out.len() > MAX_TAGS {
        return Err(ApiError::BadRequest(format!(
            "Too many tags (max {MAX_TAGS})"
        )));
    }
    Ok(out)
}

/// `PUT /api/tenant/{tenant_id}/agent/{agent_id}`. `MANAGE_AGENTS` is decided
/// before the body is read and before the device's id is (#4254): a caller
/// without it gets the gate's answer whatever the body and the id are. A
/// holder is answered a body that does not parse as the `Json` extractor
/// answered it, whatever the id, since the extractor answered before any id
/// was read. Only the org's id, which the gate needs, is parsed first.
pub async fn update_agent(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path((tenant_id, agent_id)): Path<(String, String)>,
    body: Result<Json<UpdateAgentRequest>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;

    require_permission(
        &state,
        tid,
        auth.user_id,
        permissions::MANAGE_AGENTS,
        "MANAGE_AGENTS",
    )
    .await?;
    let Json(body) = body?;
    let aid = ObjectId::parse_str(&agent_id)
        .map_err(|_| ApiError::BadRequest("Invalid agent_id".to_string()))?;

    // LIVE, before anything below writes (#1821): this handler used to go
    // straight to the setters, so a stale page holding a removed device's id
    // edited the tombstone and only the refetch at the end noticed. A removed
    // device is a 404 here, like a bogus id. The setters filter on the live
    // row as well, so a removal between this read and those writes cannot
    // land one on the tombstone either.
    let current = state.agents.find_live_in_tenant(tid, aid).await?;

    // The access policy's role allow-list names roles of this org only. Checked
    // before anything below writes, so a refused body changes nothing; an id
    // the stored policy already names is accepted back (`require_org_roles`).
    if let Some(policy) = &body.access_policy {
        roomler_core::guards::require_org_roles(
            &state,
            tid,
            &policy.allowed_role_ids,
            &current.access_policy.allowed_role_ids,
        )
        .await?;
    }

    // FR-163 — an owner or allow-list write changes who the device admits, so
    // `org_roles_changed` fires right after the write is tried, whatever the
    // request answers after it: a later field's error, or the write's own,
    // since a write that answers an error may still have landed. A pass that
    // finds nothing changed ends nothing.
    if let Some(owner) = body.owner_user_id {
        let owner_id = ObjectId::parse_str(&owner)
            .map_err(|_| ApiError::BadRequest("Invalid owner_user_id".to_string()))?;
        let written = state.agents.update_owner(tid, aid, owner_id).await;
        if owner_id != current.owner_user_id {
            state.hooks.org_roles_changed(tid).await;
        }
        written?;
    }
    // Rename outcome for the response: was there a live overlay node, and
    // what label does it carry now? Additive next to `updated` — nothing
    // read the old body, but a shape swap would still be a needless hazard.
    let mut dns_renamed: Option<bool> = None;
    let mut dns_name: Option<String> = None;
    if let Some(name) = body.name {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(ApiError::BadRequest("name must not be empty".to_string()));
        }
        state.agents.rename(tid, aid, &name).await?;
        // Best-effort propagation onto the live overlay node — network's, so
        // through the core hooks (FR-69 D6): peers see the new MagicDNS label
        // immediately (delta re-fan); the device itself re-learns its
        // self-name on its next reconnect.
        match state
            .hooks
            .agent_renamed(tid, aid, &name)
            .await
            .map_err(|e| ApiError::Internal(format!("rename propagation failed: {e}")))?
        {
            roomler_core::RenamePropagation::Propagated(label) => {
                dns_renamed = Some(true);
                dns_name = Some(label);
            }
            roomler_core::RenamePropagation::Failed => dns_renamed = Some(false),
            roomler_core::RenamePropagation::NoLiveNode => {}
        }
    }
    if let Some(display_name) = body.display_name {
        let trimmed = display_name.trim();
        state
            .agents
            .set_display_name(tid, aid, (!trimmed.is_empty()).then_some(trimmed))
            .await?;
    }
    if let Some(tags) = body.tags {
        let normalized = normalize_tags(tags)?;
        state.agents.set_tags(tid, aid, &normalized).await?;
    }
    if let Some(policy) = body.access_policy {
        let written = state.agents.update_access_policy(tid, aid, &policy).await;
        let was = &current.access_policy;
        if policy.allowed_user_ids != was.allowed_user_ids
            || policy.allowed_role_ids != was.allowed_role_ids
        {
            state.hooks.org_roles_changed(tid).await;
        }
        written?;
    }
    if let Some(routes) = body.routes {
        let normalized = normalize_routes(routes)?;
        state.agents.update_routes(tid, aid, &normalized).await?;
    }

    // Hand back the refreshed row so the UI can patch without a refetch —
    // additive around the legacy `{"updated": true}`.
    let agent = state.agents.find_live_in_tenant(tid, aid).await?;
    let redis_fresh = agent_presence_batch(&state, std::slice::from_ref(&agent)).await;
    let fresh = agent.id.map(|i| redis_fresh.contains(&i)).unwrap_or(false);
    Ok(Json(serde_json::json!({
        "updated": true,
        "agent": to_agent_response(&state, agent, fresh),
        "dns_renamed": dns_renamed,
        "dns_name": dns_name,
    })))
}

/// DELETE /api/tenant/{tid}/agent/{agent_id} — remove a device from the fleet.
///
/// Cascades to the overlay: the agent's mesh node is evicted (peers get a
/// `removes` delta) and its overlay IP goes back to the tenant's free pool for
/// reuse. The agent binary stays installed on the host and may be enrolled
/// again — but it comes back as a NEW mesh node with a fresh address.
pub async fn delete_agent(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path((tenant_id, agent_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;
    let aid = ObjectId::parse_str(&agent_id)
        .map_err(|_| ApiError::BadRequest("Invalid agent_id".to_string()))?;

    require_permission(
        &state,
        tid,
        auth.user_id,
        permissions::MANAGE_AGENTS,
        "MANAGE_AGENTS",
    )
    .await?;

    // Read first: gives a real 404 for a bogus agent id (`soft_delete` returns
    // a bool the handler used to discard, so deleting a nonexistent agent
    // reported `{"deleted": true}`), and yields the machine_id the overlay node
    // is keyed by.
    //
    // LIVE (#1821): the row this tombstones is live when it is found, and a
    // REPEAT delete is a 404 — the same answer the listing gives, and the
    // only one that leaves the state alone. Finding the tombstone instead
    // would re-run the whole cascade on it: re-stamp `deleted_at` (the
    // removal time, now lost), re-fire the holders' hooks against a node
    // that was already released, and report `deleted: true` for something
    // somebody else removed earlier.
    let agent = state.agents.find_live_in_tenant(tid, aid).await?;

    // FR-51 — ONE removal sequence, shared with the ephemeral reaper
    // (overlay release before the row delete, once more after it, then the
    // kick; the ordering rationale lives on `remove_agent_device`). An EPHEMERAL row is
    // hard-deleted here too — its tombstone would reserve a random,
    // never-reused machine_id forever — while a permanent row tombstones
    // exactly as before.
    let released = crate::removal::remove_agent_device(&state, &agent, "agent_delete").await?;
    Ok(Json(serde_json::json!({
        "deleted": true,
        "overlay_released": released.is_some(),
        "overlay_ip": released.as_ref().map(|r| r.overlay_ip.clone()),
    })))
}

// ────────────────────────────────────────────────────────────────────────────
// Forced self-update (S1a)
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Default)]
pub struct TriggerUpdateRequest {
    /// Optional release tag to pin (e.g. `agent-v0.3.0-rc.260`); omitted =
    /// latest. Forwarded verbatim to the agent.
    #[serde(default)]
    pub pin: Option<String>,
    /// A pin that is strictly OLDER than what the agent runs is refused with
    /// 409 unless this is set — a deliberate-downgrade escape hatch (crash
    /// rollback, repro of an old build). FR-2: on 2026-08-27 a stale
    /// operator script pinned rc.484 at a fleet already on 0.4.1 and five
    /// hosts downgraded; the server is the one place that always knows both
    /// versions at push time. #3565: a pin to a row with no reported version
    /// is refused unless this is set.
    #[serde(default)]
    pub force: bool,
    /// FR-156 P2a — how long the device may wait for its live work to end
    /// before it installs, in seconds; `0` is at once. Omitted = 900. The
    /// route resolves it ([`push_deadline`]): at most 7 × 3600, and 0 while
    /// `rc.update_wait` is off.
    #[serde(default)]
    pub deadline_secs: Option<u32>,
}

/// Order a release tag / bare semver as `(major, minor, patch, pre_rank)` —
/// the same tuple the agent updater's `parse_version` uses (`rc.N` ranks N,
/// a final ranks `u64::MAX`, so `0.3.0-rc.482 < 0.4.0 < 0.4.1`). `None` for
/// anything unparseable — the guard then stays out of the way (it can't
/// claim "downgrade" about an ordering it can't compute; the agent's own
/// verifier still gates what actually installs).
pub(crate) fn release_ord(v: &str) -> Option<(u64, u64, u64, u64)> {
    let s = v
        .trim()
        .trim_start_matches("agent-")
        .trim_start_matches('v');
    let (core, pre) = match s.find('-') {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let mut it = core.split('.');
    let major: u64 = it.next()?.parse().ok()?;
    let minor: u64 = it.next()?.parse().ok()?;
    let patch: u64 = it.next()?.parse().ok()?;
    let pre_rank = match pre {
        None => u64::MAX,
        Some(p) => p
            .strip_prefix("rc.")
            .and_then(|n| n.parse().ok())
            .unwrap_or(u64::MAX),
    };
    Some((major, minor, patch, pre_rank))
}

/// FR-2 downgrade guard: `Some(reason)` when `pin` is strictly older than
/// the version the agent reports. Equal is ALLOWED (re-install is a normal
/// recovery move); unknown orderings are allowed (see `release_ord`).
fn pin_downgrade(pin: &str, agent_version: &str) -> Option<String> {
    match (release_ord(pin), release_ord(agent_version)) {
        (Some(p), Some(c)) if p < c => Some(format!(
            "pin {pin} is older than this device's daemon version {agent_version} — a stale \
             pin would DOWNGRADE this device; pass force=true to do it deliberately"
        )),
        _ => None,
    }
}

/// The update push's check of a pin against the row, before anything is
/// sent: `Some((refused_code, reason))` refuses the pin unless the caller
/// forced it. `reported` is [`Agent::reported_version`].
///
/// #3565: a pin to a row with no reported version is refused unless it is
/// forced (`version_unreported`). A row's version is its daemon's own, so a
/// row has one from its daemon's first hello on. With a reported version,
/// FR-2's guard decides (`pin_downgrade`).
fn pin_refusal(pin: &str, reported: Option<&str>) -> Option<(&'static str, String)> {
    match reported {
        None => Some((
            "version_unreported",
            format!(
                "this device has not reported its version yet, so a pin ({pin}) to it is \
                 refused unless it is forced (force=true)"
            ),
        )),
        Some(current) => pin_downgrade(pin, current).map(|reason| ("pin_downgrade", reason)),
    }
}

#[derive(Debug, Serialize)]
pub struct TriggerUpdateResult {
    pub agent_id: String,
    /// Whether the message reached a live agent WS. `false` = offline (or a
    /// full outbound queue); offline agents pick the release up on their own
    /// periodic check anyway.
    pub delivered: bool,
    /// FR-156 P2a — the device waits for its live work, up to the push's
    /// deadline, before it installs: the push was `delivered` and the device
    /// advertises `update-wait` (FR-156 P2b). `false` is a device that
    /// installs a push at once, as every device before P2b does, or a push
    /// that reached no socket. ⚠️ Not that it IS waiting: only the device's
    /// own word says that (`AgentCaps::update_wait`), and the dashboard reads
    /// "sent, no answer yet" until a word names this push.
    pub waits: bool,
    /// FR-156 P2a — the push's id, which the device's word will name
    /// (`UpdateWaitWord::push_id`). Set only when `delivered`: a push that
    /// reached no socket has nothing to answer. One per request, so every
    /// target of one bulk push carries the same.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_id: Option<String>,
    /// FR-156 P2a — the deadline the frame carried, in seconds, as
    /// [`push_deadline`] resolved it. Set only when `delivered`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_secs: Option<u32>,
    /// FR-2: set (with the reason) when the push was NOT sent because the
    /// pin would downgrade this agent and `force` wasn't given. FR-67 P7:
    /// also when the device said it would not act on it (a secondary
    /// enrollment, or auto-update off). Additive — absent on
    /// delivered/offline rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// FR-67 P7 — the refusal as a stable code a client branches on:
    /// `pin_downgrade`, `version_unreported` (#3565: a pin to a device that
    /// has not reported its version yet), `primary_org` or `auto_update_off`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused_code: Option<&'static str>,
}

impl TriggerUpdateResult {
    /// A target the push was not sent to, with the refusal's code and reason:
    /// nothing delivered, so nothing waits and there is no push to answer.
    fn refused(aid: ObjectId, code: &'static str, reason: String) -> Self {
        Self {
            agent_id: aid.to_hex(),
            delivered: false,
            waits: false,
            push_id: None,
            deadline_secs: None,
            refused: Some(reason),
            refused_code: Some(code),
        }
    }
}

/// FR-67 P7 — the push this route must not send: the device's hello said it
/// would ignore (a secondary enrollment) or drop (auto-update off) it. A
/// frame sent anyway reached the socket, so it counted as `delivered`, while
/// the device logged `rc:agent.update ignored` and stayed where it was.
fn device_refusal(
    caps: &roomler_ai_remote_control::models::AgentCaps,
) -> Option<(&'static str, String)> {
    caps.update_refusal()
        .map(|r| (r.code(), r.reason().to_string()))
}

/// FR-156 P2a — the deadline a push names when its body names none, 15 min
/// (FR-156's Decision 12). A release's push names none, so it too waits up to
/// this on a busy device.
pub const PUSH_DEADLINE_DEFAULT_SECS: u32 = 900;
/// FR-156 P2a — the longest deadline a push may carry, 7 h: the periodic
/// updater's own budget, seven defers (`MAX_CONSECUTIVE_DEFERS`) of an hour
/// each (`TRANSFER_DEFER_RECHECK`). Whichever budget ends first installs, so
/// a longer deadline would buy nothing (Decision 12).
pub const PUSH_DEADLINE_MAX_SECS: u32 = 7 * 3600;

/// FR-156 P2a — the deadline a push goes out with, from what its body asked
/// (`asked`) and the server's switch (`rc.update_wait`). Always a number:
/// 900 when the body names none, the number asked up to 7 × 3600, and 0
/// while the switch is off, which is every push at once, as before P2a.
pub(crate) fn push_deadline(asked: Option<u32>, update_wait: bool) -> u32 {
    if !update_wait {
        return 0;
    }
    asked
        .unwrap_or(PUSH_DEADLINE_DEFAULT_SECS)
        .min(PUSH_DEADLINE_MAX_SECS)
}

/// FR-156 P2a — one push request, as it goes to every target it reaches: the
/// pin, the deadline and the push's id, the same for each.
struct Push {
    pin: Option<String>,
    deadline_secs: u32,
    /// Minted once per request (an ObjectId's hex: unique without a lookup),
    /// so the word a device sends back names this push and no other.
    push_id: String,
}

impl Push {
    fn new(pin: Option<String>, asked: Option<u32>, update_wait: bool) -> Self {
        Self {
            pin,
            deadline_secs: push_deadline(asked, update_wait),
            push_id: ObjectId::new().to_hex(),
        }
    }

    fn frame(&self) -> roomler_ai_remote_control::signaling::ServerMsg {
        roomler_ai_remote_control::signaling::ServerMsg::UpdateNow {
            pin: self.pin.clone(),
            deadline_secs: Some(self.deadline_secs),
            push_id: Some(self.push_id.clone()),
        }
    }

    /// The push to one target: `send` takes the frame and says whether it
    /// reached a live socket of the device's; the target's result comes back.
    /// It waits only if it was delivered and the device advertises
    /// `update-wait`, matched by equality (`AgentCaps::has_rpc`).
    fn to(
        &self,
        aid: ObjectId,
        caps: &roomler_ai_remote_control::models::AgentCaps,
        send: impl FnOnce(roomler_ai_remote_control::signaling::ServerMsg) -> bool,
    ) -> TriggerUpdateResult {
        let delivered = send(self.frame());
        TriggerUpdateResult {
            agent_id: aid.to_hex(),
            delivered,
            waits: delivered && caps.has_rpc(roomler_ai_remote_control::models::RpcCap::UpdateWait),
            push_id: delivered.then(|| self.push_id.clone()),
            deadline_secs: delivered.then_some(self.deadline_secs),
            refused: None,
            refused_code: None,
        }
    }
}

/// POST /api/tenant/{tid}/agent/{agent_id}/update — push `rc:agent.update`
/// to one agent. MANAGE_AGENTS. Pre-S1a agents ignore the unknown message
/// (decode-and-drop, same contract as `rc:goodbye`).
///
/// The bit is decided before the body is read and before the device's id is
/// (#4254): a caller without it gets the gate's answer whatever the body and
/// the id are. A holder is answered a body that does not parse as the `Json`
/// extractor answered it, whatever the id.
pub async fn trigger_agent_update(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path((tenant_id, agent_id)): Path<(String, String)>,
    // Body is required (send `{}` for defaults): a `Json`, not an
    // `Option<Json<_>>`, so a request without one is refused as the
    // extractor refuses it.
    body: Result<Json<TriggerUpdateRequest>, JsonRejection>,
) -> Result<Json<TriggerUpdateResult>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;

    require_permission(
        &state,
        tid,
        auth.user_id,
        permissions::MANAGE_AGENTS,
        "MANAGE_AGENTS",
    )
    .await?;
    let Json(body) = body?;
    let aid = ObjectId::parse_str(&agent_id)
        .map_err(|_| ApiError::BadRequest("Invalid agent_id".to_string()))?;

    // Tenant-scope the target (404 for a foreign agent id) — LIVE, because an
    // update order for a removed device has nowhere to go (#1821).
    let agent = state.agents.find_live_in_tenant(tid, aid).await?;

    // FR-2: refuse a stale pin that would downgrade, unless forced.
    // #3565: a pin to a row with no reported version is refused unless forced.
    if let Some(pin) = body.pin.as_deref()
        && !body.force
        && let Some((_, reason)) = pin_refusal(pin, agent.reported_version())
    {
        return Err(ApiError::Conflict(reason));
    }
    // FR-67 P7: refuse what the device said it would not act on. `force`
    // does not override this: it overrides OUR downgrade guard, and the
    // device ignores or drops the frame whatever the server sends.
    if let Some((_, reason)) = device_refusal(&agent.capabilities) {
        return Err(ApiError::Conflict(reason));
    }

    let push = Push::new(body.pin, body.deadline_secs, state.settings.rc.update_wait);
    let result = push.to(aid, &agent.capabilities, |frame| {
        state.rc_hub.send_to_agent(aid, frame).is_ok()
    });
    tracing::info!(
        admin = %auth.user_id, agent = %aid, pin = ?push.pin, delivered = result.delivered,
        deadline_secs = push.deadline_secs, push_id = %push.push_id, waits = result.waits,
        "operator-triggered agent self-update"
    );
    Ok(Json(result))
}

#[derive(Debug, Deserialize, Default)]
pub struct BulkTriggerUpdateRequest {
    /// Explicit targets (hex agent ids). Omitted/empty = every agent in the
    /// tenant.
    #[serde(default)]
    pub agent_ids: Option<Vec<String>>,
    #[serde(default)]
    pub pin: Option<String>,
    /// FR-2: allow pins that downgrade (see `TriggerUpdateRequest::force`).
    /// Bulk refusals are PER-AGENT (`results[].refused`) rather than failing
    /// the whole request — a fleet-wide push must not be all-or-nothing over
    /// one already-updated device.
    #[serde(default)]
    pub force: bool,
    /// FR-156 P2a — the push's deadline, the same for every target (see
    /// `TriggerUpdateRequest::deadline_secs`).
    #[serde(default)]
    pub deadline_secs: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct BulkTriggerUpdateResponse {
    pub results: Vec<TriggerUpdateResult>,
    pub requested: usize,
    pub delivered: usize,
    /// How many targets were skipped, each with its `refused` reason and
    /// `refused_code`: FR-2's downgrade guard and #3565's devices with no
    /// reported version (both 0 when force or no pin), and FR-67 P7's
    /// devices that said they would not act on the push.
    pub refused: usize,
}

/// POST /api/tenant/{tid}/agent/update — push `rc:agent.update` to selected
/// (or all) agents in the tenant. MANAGE_AGENTS. Fleet-side stampede control
/// is the agents' own 5-min install-storm cooldown + the release proxy cache.
///
/// The bit is decided before the body is read (#4254): a caller without it
/// gets the gate's answer whatever the body is, and a holder is answered one
/// that does not parse as the `Json` extractor answered it.
pub async fn trigger_agents_update(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    body: Result<Json<BulkTriggerUpdateRequest>, JsonRejection>,
) -> Result<Json<BulkTriggerUpdateResponse>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;

    require_permission(
        &state,
        tid,
        auth.user_id,
        permissions::MANAGE_AGENTS,
        "MANAGE_AGENTS",
    )
    .await?;
    let Json(body) = body?;

    // (id, reported version, caps) — the FR-2 guard needs the version per
    // target (#3565: `None` while the daemon has not reported one), FR-67 P7
    // and FR-156 P2a what the device's caps say.
    type Target = (
        ObjectId,
        Option<String>,
        roomler_ai_remote_control::models::AgentCaps,
    );
    let targets: Vec<Target> = match body.agent_ids {
        Some(ids) if !ids.is_empty() => {
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                let aid = ObjectId::parse_str(&id)
                    .map_err(|_| ApiError::BadRequest(format!("Invalid agent_id: {id}")))?;
                // Tenant-scope every explicit target — LIVE, like the
                // "all devices" arm below, which lists live rows only.
                let a = state.agents.find_live_in_tenant(tid, aid).await?;
                let version = a.reported_version().map(str::to_string);
                out.push((aid, version, a.capabilities));
            }
            out
        }
        _ => {
            let page = state
                .agents
                .list_for_tenant(
                    tid,
                    &PaginationParams {
                        page: 1,
                        per_page: 1000,
                        before: None,
                    },
                )
                .await?;
            page.items
                .into_iter()
                .filter_map(|a| {
                    let version = a.reported_version().map(str::to_string);
                    a.id.map(|i| (i, version, a.capabilities))
                })
                .collect()
        }
    };

    let push = Push::new(body.pin, body.deadline_secs, state.settings.rc.update_wait);
    let mut results = Vec::with_capacity(targets.len());
    let mut delivered = 0usize;
    let mut refused = 0usize;
    // FR-156 P2a — how many of the delivered targets wait for their live work.
    let mut waits = 0usize;
    for (aid, version, caps) in &targets {
        // FR-2: skip (never fail the batch) targets a stale pin would
        // downgrade. #3565: skip, unless forced, targets with no reported
        // version.
        if let Some(pin) = push.pin.as_deref()
            && !body.force
            && let Some((code, reason)) = pin_refusal(pin, version.as_deref())
        {
            refused += 1;
            results.push(TriggerUpdateResult::refused(*aid, code, reason));
            continue;
        }
        // FR-67 P7: skip (never fail the batch) a device that said it would
        // ignore or drop the push, and say why, rather than count it delivered.
        if let Some((code, reason)) = device_refusal(caps) {
            refused += 1;
            results.push(TriggerUpdateResult::refused(*aid, code, reason));
            continue;
        }
        let result = push.to(*aid, caps, |frame| {
            state.rc_hub.send_to_agent(*aid, frame).is_ok()
        });
        if result.delivered {
            delivered += 1;
        }
        if result.waits {
            waits += 1;
        }
        results.push(result);
    }
    tracing::info!(
        admin = %auth.user_id, tenant = %tid,
        requested = targets.len(), delivered, refused, pin = ?push.pin,
        waits, deadline_secs = push.deadline_secs, push_id = %push.push_id,
        "operator-triggered bulk agent self-update"
    );
    Ok(Json(BulkTriggerUpdateResponse {
        requested: results.len(),
        delivered,
        refused,
        results,
    }))
}

// Helpers
// ────────────────────────────────────────────────────────────────────────────

/// Batched cross-pod presence read for the listing (Phase A-1): one MGET
/// under a 200 ms budget. Returns the set of agent ids with a FRESH
/// (TTL-enforced) directory record on ANY pod. Redis down / timeout ⇒
/// empty set — `to_agent_response` then degrades to the pre-A-1
/// heartbeat disjunction, never to hard-offline.
pub async fn agent_presence_batch(
    state: &FleetState,
    agents: &[roomler_ai_remote_control::models::Agent],
) -> std::collections::HashSet<ObjectId> {
    let Some(redis) = &state.redis_pubsub else {
        return Default::default();
    };
    let ids: Vec<ObjectId> = agents.iter().filter_map(|a| a.id).collect();
    let hexes: Vec<String> = ids.iter().map(|i| i.to_hex()).collect();
    match tokio::time::timeout(
        std::time::Duration::from_millis(200),
        redis.agent_presence_get_many(&hexes),
    )
    .await
    {
        Ok(Ok(vals)) => ids
            .into_iter()
            .zip(vals)
            .filter_map(|(id, v)| v.map(|_| id))
            .collect(),
        Ok(Err(e)) => {
            tracing::debug!(%e, "agent presence MGET failed; degrading to heartbeat disjunction");
            Default::default()
        }
        Err(_) => {
            tracing::debug!("agent presence MGET timed out; degrading to heartbeat disjunction");
            Default::default()
        }
    }
}

/// Phase A-1 three-state presence, shared by the agent response and the
/// unified device list (`routes/device.rs`) so the derivations can't drift.
/// "online" = an rc socket is REGISTERED somewhere (this pod's hub, or any
/// pod's fresh Redis directory record) — the state in which Connect will
/// actually work. "stale" = the Mongo heartbeat trail is fresh but no pod
/// claims the socket (half-open middlebox leg, directory outage, or a pod
/// that died without cleanup) — visible, amber, Connect disabled. "offline"
/// = neither. With Redis down `redis_fresh` is always false, so the presence
/// degrades to the pre-A-1 heartbeat disjunction (a cross-pod agent shows
/// "stale" instead of "online" — degraded, never lying green on a dead
/// socket ONLY, and never hard-offline). The returned bool is the back-compat
/// `is_online` = the reachable state only (pre-A-1 it also counted
/// heartbeat-only agents, which is what lied green).
pub fn derive_agent_presence(
    state: &FleetState,
    a: &roomler_ai_remote_control::models::Agent,
    redis_fresh: bool,
) -> (AgentPresence, bool) {
    let hub_online =
        a.id.map(|i| state.rc_hub.is_agent_online(i))
            .unwrap_or(false);
    let recently_seen = matches!(
        a.status,
        roomler_ai_remote_control::models::AgentStatus::Online
    ) && {
        let age_ms = bson::DateTime::now().timestamp_millis() - a.last_seen_at.timestamp_millis();
        age_ms < 90_000
    };
    let presence = if hub_online || redis_fresh {
        AgentPresence::Online
    } else if recently_seen {
        AgentPresence::Stale
    } else {
        AgentPresence::Offline
    };
    let is_online = matches!(presence, AgentPresence::Online);
    (presence, is_online)
}

/// #4553 — this pod's live tunnel-client sockets, read by
/// [`derive_tunnel_client_presence`] as the hub is read for an agent, and the
/// token of each client's presence record on this pod.
///
/// A client may hold several sockets at once (two `roomler` processes on one
/// machine, or a reconnect whose old socket has not closed yet), so each
/// socket takes a SEAT, and the client is live here while any seat is taken.
/// The token is ONE per client on this pod, as `agent_presence_tokens` holds
/// one per agent: every socket of the client here refreshes it, and only the
/// last one to close releases it. With a token per socket, the first of two
/// sockets to close would delete the record the other still stands behind,
/// and every other pod would read the client offline until the next refresh.
/// Written only by the tunnel-client socket (`network::tunnel`).
#[derive(Default)]
pub struct TunnelClientSockets {
    clients: dashmap::DashMap<ObjectId, ClientSeats>,
    next_seat: std::sync::atomic::AtomicU64,
}

/// One client's sockets on this pod, and its record's token: `None` on a pod
/// with no directory, and once the shutdown release took it.
#[derive(Default)]
struct ClientSeats {
    seats: std::collections::HashSet<u64>,
    token: Option<String>,
}

impl TunnelClientSockets {
    /// Take a seat for one socket of `client`. A client new to this pod gets
    /// its record's token from `mint` (`None` on a pod with no directory); a
    /// client with a socket here already keeps the token it has. Returns the
    /// seat, and the token the socket claims the record with.
    pub fn sit(
        self: &std::sync::Arc<Self>,
        client: ObjectId,
        mint: impl FnOnce() -> Option<String>,
    ) -> (TunnelClientSeat, Option<String>) {
        let seat = self
            .next_seat
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let token = {
            let mut entry = self.clients.entry(client).or_default();
            if entry.seats.is_empty() {
                entry.token = mint();
            }
            entry.seats.insert(seat);
            entry.token.clone()
        };
        let seat = TunnelClientSeat {
            sockets: std::sync::Arc::clone(self),
            client,
            seat,
            left: false,
        };
        (seat, token)
    }

    /// Whether a socket of `client` is live on this pod.
    pub fn is_live(&self, client: ObjectId) -> bool {
        self.clients
            .get(&client)
            .is_some_and(|c| !c.seats.is_empty())
    }

    /// The token of `client`'s record on this pod, read live for a refresh,
    /// as the agent heartbeat reads its token right before its
    /// `refresh_if_mine`: that call re-sets a missing key, so a refresh with a
    /// token already released would bring its record back.
    pub fn token(&self, client: ObjectId) -> Option<String> {
        self.clients.get(&client).and_then(|c| c.token.clone())
    }

    /// Take every token this pod holds, for the shutdown release, as the
    /// agent sweep takes `agent_presence_tokens`: a token taken is refreshed
    /// no more ([`Self::token`]), so the release is not written back. The keys
    /// are read first and each entry on its own, so no shard guard outlives
    /// this call (the caller awaits Redis per token: the root `clippy.toml`).
    pub fn take_tokens(&self) -> Vec<(ObjectId, String)> {
        let clients: Vec<ObjectId> = self.clients.iter().map(|e| *e.key()).collect();
        clients
            .into_iter()
            .filter_map(|client| {
                let token = self.clients.get_mut(&client)?.token.take()?;
                Some((client, token))
            })
            .collect()
    }

    /// The seat leaves. If it was the client's last socket on this pod, the
    /// client leaves too, and its token comes back for the release. Asked
    /// again under the shard's lock: a socket seated since keeps the client
    /// here, and the record with it.
    fn leave(&self, client: ObjectId, seat: u64) -> Option<String> {
        let last = match self.clients.get_mut(&client) {
            Some(mut c) => {
                c.seats.remove(&seat);
                c.seats.is_empty()
            }
            None => false,
        };
        if !last {
            return None;
        }
        self.clients
            .remove_if(&client, |_, c| c.seats.is_empty())
            .and_then(|(_, c)| c.token)
    }
}

/// One socket's seat in [`TunnelClientSockets`]. A socket that ends leaves
/// with [`Self::leave`], which hands back the token for the release. A seat
/// dropped any other way (a panic) leaves too, and its record ends with its
/// TTL.
pub struct TunnelClientSeat {
    sockets: std::sync::Arc<TunnelClientSockets>,
    client: ObjectId,
    seat: u64,
    left: bool,
}

impl TunnelClientSeat {
    /// Leave this pod's registry. `Some(token)`: this was the client's last
    /// socket here, so its record is the caller's to release.
    pub fn leave(mut self) -> Option<String> {
        self.left = true;
        self.sockets.leave(self.client, self.seat)
    }
}

impl Drop for TunnelClientSeat {
    fn drop(&mut self) {
        if !self.left {
            let _ = self.sockets.leave(self.client, self.seat);
        }
    }
}

/// #4553 — the tunnel-client twin of [`agent_presence_batch`]: one MGET of
/// the clients' presence records under the same 200 ms budget. `Some` = the
/// directory answered, holding the clients some pod has a socket of; `None`
/// = it could not (no Redis on this pod, an error, or past the budget), and
/// [`derive_tunnel_client_presence`] reads the heartbeat trail instead.
pub async fn tunnel_client_presence_batch(
    state: &FleetState,
    clients: &[roomler_ai_remote_control::models::TunnelClient],
) -> Option<std::collections::HashSet<ObjectId>> {
    let dir = state.cluster_directory.as_ref()?;
    let ids: Vec<ObjectId> = clients.iter().filter_map(|c| c.id).collect();
    let keys: Vec<String> = ids
        .iter()
        .map(|i| roomler_core::cluster::directory::tunnel_client_key(&i.to_hex()))
        .collect();
    match tokio::time::timeout(std::time::Duration::from_millis(200), dir.get_many(&keys)).await {
        Ok(Ok(vals)) => Some(
            ids.into_iter()
                .zip(vals)
                .filter_map(|(id, v)| v.map(|_| id))
                .collect(),
        ),
        Ok(Err(e)) => {
            tracing::debug!(%e, "tunnel-client presence MGET failed; reading the heartbeat trail");
            None
        }
        Err(_) => {
            tracing::debug!("tunnel-client presence MGET timed out; reading the heartbeat trail");
            None
        }
    }
}

/// #4553 — a tunnel client's three-state presence, the twin of
/// [`derive_agent_presence`], shared by every list that shows a tunnel client
/// (the unified device list and a device's own listing in `crates/api`, and
/// network's `GET …/tunnel-client`) so they cannot drift. `directory` is
/// [`tunnel_client_presence_batch`]'s answer. Presence is a fact the server
/// observes; no authorization reads it.
pub fn derive_tunnel_client_presence(
    state: &FleetState,
    c: &roomler_ai_remote_control::models::TunnelClient,
    directory: Option<&std::collections::HashSet<ObjectId>>,
) -> (AgentPresence, bool) {
    let local = c.id.is_some_and(|i| state.tunnel_client_sockets.is_live(i));
    let claimed = directory.map(|d| c.id.is_some_and(|i| d.contains(&i)));
    tunnel_client_presence(local, claimed, c.last_seen_at, DateTime::now())
}

/// How long a tunnel client's `last_seen_at` counts as fresh: the record's
/// TTL, 3 × the socket's check (`TUNNEL_CLIENT_TTL_SECS`).
const TUNNEL_CLIENT_TRAIL_MS: i64 =
    (roomler_core::cluster::directory::TUNNEL_CLIENT_TTL_SECS * 1000) as i64;

/// The table behind [`derive_tunnel_client_presence`], pure so a test reads
/// every input to one answer. "online" = a socket of the client is live on
/// this pod, or the directory holds a fresh record of one on any pod
/// (`claimed: Some(true)`). "stale" = the directory could not answer
/// (`claimed: None`) and the trail is fresh: the client may be live on a pod
/// this one cannot see, so amber, never a green lie. "offline" = neither.
///
/// ⚠️ Unlike an agent's, the trail is read ONLY when the directory is
/// silent. An agent's `stale` is gated on the `Online` status its socket
/// writes and its clean teardown clears. A tunnel client's `status` is the
/// admin's and no socket writes it (with two pods, a disconnect write could
/// land after a reconnect on the other pod), and its trail stays fresh for
/// minutes after a clean close. Read alone, the trail would show every client
/// that just closed, or just enrolled, as stale. A directory that answered is
/// the truth about sockets; the trail stands in only for one that did not.
pub fn tunnel_client_presence(
    local_socket: bool,
    claimed: Option<bool>,
    last_seen_at: DateTime,
    now: DateTime,
) -> (AgentPresence, bool) {
    let trail_fresh =
        now.timestamp_millis() - last_seen_at.timestamp_millis() < TUNNEL_CLIENT_TRAIL_MS;
    let presence = if local_socket || claimed == Some(true) {
        AgentPresence::Online
    } else if claimed.is_none() && trail_fresh {
        AgentPresence::Stale
    } else {
        AgentPresence::Offline
    };
    (presence, matches!(presence, AgentPresence::Online))
}

fn to_agent_response(
    state: &FleetState,
    a: roomler_ai_remote_control::models::Agent,
    redis_fresh: bool,
) -> AgentResponse {
    let id = a.id.map(|i| i.to_hex()).unwrap_or_default();
    let (presence, is_online) = derive_agent_presence(state, &a, redis_fresh);
    // #3565: "" while the daemon has not reported a version.
    let agent_version = a.reported_version().unwrap_or_default().to_string();
    // Resolved before the struct literal moves `capabilities`: the
    // remote-config state depends on which verbs this device advertises.
    let remote_config = remote_config_view(a.desired_config, a.config_report, &a.capabilities);
    // FR-40 — same rule: resolved before `capabilities` moves.
    let key_rotation = key_rotation_view(
        a.key_rotation,
        a.key_rotation_report,
        a.overlay_identity.as_ref(),
        &a.capabilities,
    );
    let overlay_public_key = a.overlay_identity.as_ref().map(|i| i.public_key.clone());
    let overlay_key_epoch = a.overlay_identity.as_ref().map(|i| i.key_epoch);
    // FR-100 P1a — the socket stores a key only when it is well formed, so
    // the fingerprint exists exactly when the key does. Derived here rather
    // than stored, so it can never disagree with the key.
    let peer_auth_fingerprint =
        roomler_ai_remote_control::signaling::peer_auth_fingerprint(&a.peer_auth_key);
    let peer_auth_key = peer_auth_fingerprint
        .is_some()
        .then(|| a.peer_auth_key.clone());
    AgentResponse {
        presence,
        id,
        tenant_id: a.tenant_id.to_hex(),
        owner_user_id: a.owner_user_id.to_hex(),
        name: a.name,
        display_name: a.display_name,
        tags: a.tags,
        machine_id: a.machine_id,
        os: a.os,
        agent_version,
        enrolling_program: a.enrolling_program,
        companion_version: a.companion_version,
        keep_busy: a.keep_busy,
        power: a.power,
        sleep: roomler_ai_remote_control::models::SleepView::of(a.sleep.as_ref(), is_online),
        status: a.status,
        ephemeral: a.ephemeral,
        ephemeral_ttl_secs: a.ephemeral_ttl_secs,
        is_online,
        last_seen_at: fmt_dt(a.last_seen_at),
        access_policy: a.access_policy.into(),
        routes: a.routes,
        advertised_routes: a.advertised_routes,
        capabilities: caps_as_served(a.capabilities, state.settings.rc.gui_worker_read),
        relay_home: a.relay_home,
        exec_policy: configured_only(a.exec_policy),
        exec_anchor: a.exec_anchor.map(|x| ExecAnchorView {
            anchored_at: fmt_dt(x.anchored_at),
            anchored_by: x.anchored_by.to_hex(),
        }),
        token_expires_at: a.token_exp.map(fmt_dt),
        install: a.install,
        ssh_policy: configured_only(a.ssh_policy),
        external_access_policy: configured_only(a.external_access_policy),
        remote_config,
        overlay_public_key,
        overlay_key_epoch,
        key_rotation,
        peer_auth_key,
        peer_auth_fingerprint,
    }
}

/// FR-157 P2 — the caps a device response carries. While
/// `rc.gui_worker_read` is off the screen worker's word leaves every one of
/// them (the list's rows, a device's own read, an update's answer), so
/// nothing a response says changes and the devices list has nothing to show;
/// the stored row keeps the word either way. With the read on the word goes
/// out as the device sent it, beside the row's `presence`, which says whether
/// it is current.
fn caps_as_served(
    mut caps: roomler_ai_remote_control::models::AgentCaps,
    gui_worker_read: bool,
) -> roomler_ai_remote_control::models::AgentCaps {
    if !gui_worker_read {
        caps.gui_worker = None;
    }
    caps
}

/// FR-94 — [`roomler_ai_remote_control::models::ExecAnchor`] as the API shows
/// it.
#[derive(Debug, Serialize)]
pub struct ExecAnchorView {
    pub anchored_at: String,
    pub anchored_by: String,
}

pub fn fmt_dt(dt: DateTime) -> String {
    dt.try_to_rfc3339_string()
        .unwrap_or_else(|_| dt.timestamp_millis().to_string())
}

/// Validate + canonicalize the subnet-route CIDRs an admin assigns to an agent
/// for the mesh subnet-router (Phase 2). Every entry must be valid CIDR
/// notation — IPv4 or IPv6, e.g. `10.66.24.0/24` or a single host
/// `10.66.24.53/32`. Host bits are masked to the network address, blank entries
/// are dropped, and duplicates removed. A bare IP or any unparseable entry
/// fails the whole request with 400 so the admin UI shows a clear error instead
/// of silently storing a route the mesh client would skip. Mirrors the
/// client-side parse in `roomler-cli`'s `mesh.rs` (both use `ipnet::IpNet`).
fn normalize_routes(raw: Vec<String>) -> Result<Vec<String>, ApiError> {
    use std::str::FromStr;
    const MAX_ROUTES: usize = 64;
    let mut out: Vec<String> = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let net = ipnet::IpNet::from_str(trimmed).map_err(|_| {
            ApiError::BadRequest(format!(
                "Invalid route CIDR '{trimmed}' — use CIDR notation, \
                 e.g. 10.66.24.0/24 or a single host 10.66.24.53/32"
            ))
        })?;
        let canonical = net.trunc().to_string();
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    if out.len() > MAX_ROUTES {
        return Err(ApiError::BadRequest(format!(
            "Too many routes ({}); max {MAX_ROUTES}",
            out.len()
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod key_rotation_state_tests {
    use super::{KeyRotationState, key_rotation_view};
    use bson::{DateTime, oid::ObjectId};
    use roomler_ai_remote_control::models::{
        AgentCaps, KeyRotationOutcome, KeyRotationReport, KeyRotationRequest, OverlayIdentity,
    };

    fn caps(with_verb: bool) -> AgentCaps {
        AgentCaps {
            rpc: if with_verb {
                vec!["key-rotate".into()]
            } else {
                vec![]
            },
            ..Default::default()
        }
    }
    fn req(before: Option<&str>, delivered: bool, at: DateTime) -> KeyRotationRequest {
        KeyRotationRequest {
            request_id: "r1".into(),
            requested_by: ObjectId::new(),
            requested_at: at,
            trigger: None,
            delivered_at: delivered.then_some(at),
            public_key_before: before.map(str::to_string),
        }
    }
    fn ident(key: &str, epoch: u32, at: DateTime) -> OverlayIdentity {
        OverlayIdentity {
            public_key: key.into(),
            key_epoch: epoch,
            joined_at: at,
        }
    }
    fn report(rid: &str, outcome: KeyRotationOutcome, new: Option<&str>) -> KeyRotationReport {
        KeyRotationReport {
            request_id: rid.into(),
            outcome,
            old_public_key: None,
            new_public_key: new.map(str::to_string),
            key_epoch: 1,
            detail: None,
            reported_at: DateTime::now(),
        }
    }
    fn state(
        r: KeyRotationRequest,
        rep: Option<KeyRotationReport>,
        id: Option<&OverlayIdentity>,
        c: &AgentCaps,
    ) -> KeyRotationState {
        key_rotation_view(Some(r), rep, id, c).unwrap().state
    }

    /// The second field run: the device's report was lost on the dying
    /// session, but it joined under a new key — that IS the rotation.
    #[test]
    fn a_verified_identity_change_is_rotated_with_no_report_at_all() {
        let t0 = DateTime::from_millis(1_700_000_000_000);
        let later = DateTime::from_millis(1_700_000_005_000);
        let id = ident("NEW==", 2, later);
        assert_eq!(
            state(req(Some("OLD=="), true, t0), None, Some(&id), &caps(true)),
            KeyRotationState::Rotated
        );
    }

    /// The first field run: the duplicate's refusal must not hide a rotation
    /// the join already proved.
    #[test]
    fn a_verified_identity_change_beats_a_refusal_report() {
        let t0 = DateTime::from_millis(1_700_000_000_000);
        let later = DateTime::from_millis(1_700_000_005_000);
        let id = ident("NEW==", 2, later);
        let refusal = report("r1", KeyRotationOutcome::RateLimited, None);
        assert_eq!(
            state(
                req(Some("OLD=="), true, t0),
                Some(refusal),
                Some(&id),
                &caps(true)
            ),
            KeyRotationState::Rotated
        );
    }

    /// An unchanged key is NOT a rotation, however the join is timed; and a
    /// join that predates the order proves nothing.
    #[test]
    fn an_unchanged_or_stale_identity_falls_back_to_the_report() {
        let t0 = DateTime::from_millis(1_700_000_000_000);
        let later = DateTime::from_millis(1_700_000_005_000);
        let earlier = DateTime::from_millis(1_699_999_000_000);
        let same = ident("OLD==", 1, later);
        assert_eq!(
            state(req(Some("OLD=="), true, t0), None, Some(&same), &caps(true)),
            KeyRotationState::Delivered
        );
        let old_join = ident("NEW==", 2, earlier);
        assert_eq!(
            state(
                req(Some("OLD=="), true, t0),
                None,
                Some(&old_join),
                &caps(true)
            ),
            KeyRotationState::Delivered
        );
        // No snapshot (the device had never joined): report-driven only.
        assert_eq!(
            state(req(None, false, t0), None, Some(&same), &caps(false)),
            KeyRotationState::Unsupported
        );
        assert_eq!(
            state(req(None, false, t0), None, None, &caps(true)),
            KeyRotationState::Queued
        );
    }

    #[test]
    fn a_rotated_report_needs_the_join_to_count_as_done() {
        let t0 = DateTime::from_millis(1_700_000_000_000);
        let rep = report("r1", KeyRotationOutcome::Rotated, Some("NEW=="));
        let joined = ident("NEW==", 2, t0);
        assert_eq!(
            state(
                req(None, true, t0),
                Some(rep.clone()),
                Some(&joined),
                &caps(true)
            ),
            KeyRotationState::Rotated
        );
        // Report just now, identity still old: rotating (grace), not an error.
        let old = ident("OLD==", 1, t0);
        assert_eq!(
            state(req(None, true, t0), Some(rep), Some(&old), &caps(true)),
            KeyRotationState::Rotating
        );
    }
}

#[cfg(test)]
mod remote_config_state_tests {
    use super::{RemoteConfigState, remote_config_view};
    use roomler_ai_remote_control::models::{
        AgentCaps, ConfigOutcome, ConfigReport, DesiredConfig, RpcCap,
    };

    fn caps(verbs: &[RpcCap]) -> AgentCaps {
        AgentCaps {
            rpc: verbs.iter().map(|v| v.wire().to_string()).collect(),
            ..Default::default()
        }
    }
    fn modern() -> AgentCaps {
        caps(&[RpcCap::Config, RpcCap::ConfigReport])
    }
    fn desired(revision: u64) -> DesiredConfig {
        DesiredConfig {
            exec_enabled: Some(true),
            revision,
            ..Default::default()
        }
    }
    fn report(revision: u64, outcome: ConfigOutcome, needs_restart: &[&str]) -> ConfigReport {
        ConfigReport {
            revision,
            outcome,
            live: vec![],
            needs_restart: needs_restart.iter().map(|s| s.to_string()).collect(),
            detail: None,
            reported_at: bson::DateTime::now(),
        }
    }
    fn state(
        d: DesiredConfig,
        r: Option<ConfigReport>,
        c: &AgentCaps,
    ) -> Option<RemoteConfigState> {
        remote_config_view(d, r, c).map(|v| v.state)
    }

    #[test]
    fn nothing_requested_is_not_a_state_at_all() {
        assert!(remote_config_view(DesiredConfig::default(), None, &modern()).is_none());
    }

    /// The comparison this whole view exists for. A device that answered about
    /// revision 3 has said NOTHING about revision 4 — reading its old
    /// `outcome` would show a stale "applied" over a change that has not
    /// landed, which is the most dangerous wrong answer available here.
    #[test]
    fn a_report_about_an_older_revision_is_not_an_answer() {
        assert_eq!(
            state(
                desired(4),
                Some(report(3, ConfigOutcome::Applied, &[])),
                &modern()
            ),
            Some(RemoteConfigState::Pending)
        );
        // …and the stale report is still RETURNED, so a UI can say what the
        // device last confirmed. It just doesn't decide the state.
        let view = remote_config_view(
            desired(4),
            Some(report(3, ConfigOutcome::Applied, &[])),
            &modern(),
        )
        .unwrap();
        assert_eq!(view.report.map(|r| r.revision), Some(3));
    }

    #[test]
    fn applied_and_noop_both_mean_converged() {
        for outcome in [ConfigOutcome::Applied, ConfigOutcome::Noop] {
            assert_eq!(
                state(desired(1), Some(report(1, outcome, &[])), &modern()),
                Some(RemoteConfigState::Applied),
                "{outcome:?}"
            );
        }
    }

    /// `needs_restart` must WIN over `applied`. The keys in that list are
    /// written to disk and not in force; calling the device "applied" would
    /// tell an operator SSH is open while it refuses every session.
    #[test]
    fn a_pending_restart_is_never_reported_as_applied() {
        assert_eq!(
            state(
                desired(1),
                Some(report(1, ConfigOutcome::Applied, &["ssh_enabled"])),
                &modern()
            ),
            Some(RemoteConfigState::NeedsRestart)
        );
    }

    #[test]
    fn both_refusals_are_refusals_and_a_failure_is_not() {
        for outcome in [ConfigOutcome::NotOptedIn, ConfigOutcome::NotPrimary] {
            assert_eq!(
                state(desired(1), Some(report(1, outcome, &[])), &modern()),
                Some(RemoteConfigState::Refused),
                "{outcome:?}"
            );
        }
        assert_eq!(
            state(
                desired(1),
                Some(report(1, ConfigOutcome::Failed, &[])),
                &modern()
            ),
            Some(RemoteConfigState::Failed)
        );
    }

    /// Silence means three different things, and only one of them is worth
    /// waiting through. Collapsing them into "pending" would leave an operator
    /// watching a spinner for an answer that is never coming.
    #[test]
    fn silence_is_disambiguated_by_what_the_device_can_do() {
        // Modern agent, no answer yet — genuinely pending.
        assert_eq!(
            state(desired(1), None, &modern()),
            Some(RemoteConfigState::Pending)
        );
        // rc.457/rc.458-era: applies pushed config, never reports. Waiting is
        // futile; the fix is an update.
        assert_eq!(
            state(desired(1), None, &caps(&[RpcCap::Config])),
            Some(RemoteConfigState::ReportsUnsupported)
        );
        // Predates the push entirely — the server does not even send it.
        assert_eq!(
            state(desired(1), None, &caps(&[RpcCap::Exec])),
            Some(RemoteConfigState::PushUnsupported)
        );
    }

    /// `config` is a PREFIX of `config-report`. A device advertising only
    /// `config` must not be read as report-capable, or every rc.458 device in
    /// the fleet shows "pending" forever.
    #[test]
    fn the_config_prefix_does_not_imply_reporting() {
        let old = caps(&[RpcCap::Config]);
        assert!(old.has_rpc(RpcCap::Config));
        assert!(!old.has_rpc(RpcCap::ConfigReport));
        assert_eq!(
            state(desired(1), None, &old),
            Some(RemoteConfigState::ReportsUnsupported)
        );
    }
}

#[cfg(test)]
mod gui_worker_read_tests {
    use super::caps_as_served;
    use roomler_ai_remote_control::models::{AgentCaps, GuiWorkerBrief};

    /// FR-157 P2 — with `rc.gui_worker_read` off, a device response carries
    /// no screen-worker word and the rest of its caps as stored; on, the word
    /// as the device sent it.
    #[test]
    fn the_word_leaves_a_device_response_while_the_read_is_off() {
        let stored = AgentCaps {
            codecs: vec!["h264".into()],
            permissions: Some(vec!["no-gui-session".into()]),
            gui_worker: Some(GuiWorkerBrief {
                state: "not-attached".into(),
                reason: Some("gave-up".into()),
                one_row: true,
            }),
            ..Default::default()
        };

        let off = caps_as_served(stored.clone(), false);
        assert_eq!(off.gui_worker, None);
        assert_eq!(off.permissions, stored.permissions, "the rest stays");
        assert_eq!(off.codecs, stored.codecs);
        let wire = serde_json::to_string(&off).unwrap();
        assert!(!wire.contains("gui_worker"), "{wire}");

        let on = caps_as_served(stored.clone(), true);
        assert_eq!(on.gui_worker, stored.gui_worker);
    }
}

#[cfg(test)]
mod tests {
    use super::normalize_routes;

    #[test]
    fn normalize_routes_canonicalizes_and_dedups() {
        // host bits masked to the network; duplicate collapsed; blanks dropped
        let out = normalize_routes(vec![
            "10.66.24.53/24".to_string(),
            "  ".to_string(),
            "10.66.24.0/24".to_string(),
            "192.168.1.0/24".to_string(),
        ])
        .unwrap();
        assert_eq!(out, vec!["10.66.24.0/24", "192.168.1.0/24"]);
    }

    #[test]
    fn normalize_routes_accepts_host_route_and_ipv6() {
        let out = normalize_routes(vec![
            "10.66.24.53/32".to_string(),
            "2001:db8::/32".to_string(),
        ])
        .unwrap();
        assert_eq!(out, vec!["10.66.24.53/32", "2001:db8::/32"]);
    }

    #[test]
    fn normalize_routes_rejects_bare_ip_and_garbage() {
        // a bare IP (no prefix) is rejected — CIDR notation is required so the
        // stored value always parses on the mesh client side.
        assert!(normalize_routes(vec!["10.66.24.53".to_string()]).is_err());
        assert!(normalize_routes(vec!["not-a-cidr".to_string()]).is_err());
        assert!(normalize_routes(vec!["10.66.24.0/33".to_string()]).is_err());
    }

    #[test]
    fn normalize_routes_empty_is_ok() {
        assert_eq!(normalize_routes(vec![]).unwrap(), Vec::<String>::new());
        assert_eq!(
            normalize_routes(vec!["".to_string(), "   ".to_string()]).unwrap(),
            Vec::<String>::new()
        );
    }
}

#[cfg(test)]
mod fr2_downgrade_guard_tests {
    use super::{pin_downgrade, pin_refusal, release_ord};

    #[test]
    fn ordering_matches_the_agent_updater() {
        // rc train < finals; finals order by patch; tags and bare semvers
        // both parse.
        assert!(release_ord("agent-v0.3.0-rc.482") < release_ord("agent-v0.4.0"));
        assert!(release_ord("0.4.0") < release_ord("0.4.1"));
        assert!(release_ord("agent-v0.4.1") < release_ord("v0.4.2"));
        assert!(release_ord("0.3.0-rc.9") < release_ord("0.3.0-rc.100"));
        assert_eq!(release_ord("agent-v0.4.2"), release_ord("0.4.2"));
        assert_eq!(release_ord("not-a-version"), None);
    }

    #[test]
    fn strict_downgrades_are_named_everything_else_passes() {
        // The 2026-08-27 incident shape: rc.484 pinned at a 0.4.1 fleet.
        assert!(pin_downgrade("agent-v0.3.0-rc.484", "0.4.1").is_some());
        assert!(pin_downgrade("agent-v0.4.0", "0.4.1").is_some());
        // Upgrades and re-installs pass.
        assert!(pin_downgrade("agent-v0.4.2", "0.4.1").is_none());
        assert!(pin_downgrade("agent-v0.4.1", "0.4.1").is_none());
        // Unknown orderings stay out of the way — the guard cannot claim
        // "downgrade" about what it cannot compare.
        assert!(pin_downgrade("agent-vNEXT", "0.4.1").is_none());
        assert!(pin_downgrade("agent-v0.4.0", "custom-build").is_none());
    }

    /// #3565: a pin to a row with no reported version is refused unless it
    /// is forced. With a reported version, FR-2's guard decides, under its
    /// own code.
    #[test]
    fn a_pin_to_a_row_with_no_reported_version_is_refused() {
        let (code, reason) = pin_refusal("agent-v0.4.215", None).expect("refused");
        assert_eq!(code, "version_unreported");
        assert!(reason.contains("not reported"), "{reason}");
        assert!(reason.contains("force=true"), "{reason}");

        assert_eq!(pin_refusal("agent-v0.4.1", Some("0.4.1")), None);
        assert_eq!(
            pin_refusal("agent-v0.4.0", Some("0.4.1")).map(|(code, _)| code),
            Some("pin_downgrade")
        );
    }
}

#[cfg(test)]
mod enrollment_token_request_tests {
    use super::EnrollmentTokenRequest;
    use axum::http::{HeaderMap, HeaderValue, header::CONTENT_TYPE};

    fn read(content_type: Option<&'static str>, body: &str) -> Option<bool> {
        let mut headers = HeaderMap::new();
        if let Some(ct) = content_type {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static(ct));
        }
        EnrollmentTokenRequest::from_body(&headers, body.as_bytes())
            .ok()
            .map(|r| r.anchor)
    }

    /// Every shape a script could post before FR-104 still mints the plain
    /// token — axum's `Option<Json<_>>` refused the middle three.
    #[test]
    fn what_the_route_accepted_before_still_mints_a_plain_token() {
        assert_eq!(read(None, ""), Some(false), "no body");
        assert_eq!(
            read(Some("application/x-www-form-urlencoded"), ""),
            Some(false),
            "curl -d ''"
        );
        assert_eq!(
            read(Some("application/json"), ""),
            Some(false),
            "JSON, empty"
        );
        assert_eq!(
            read(Some("application/json"), " \n"),
            Some(false),
            "JSON, blank"
        );
        assert_eq!(
            read(Some("text/plain"), "{\"anchor\":true}"),
            Some(false),
            "a body that is not declared JSON is ignored, as before"
        );
    }

    #[test]
    fn only_a_json_body_asks_for_an_anchor() {
        assert_eq!(
            read(Some("application/json"), r#"{"anchor":true}"#),
            Some(true)
        );
        assert_eq!(
            read(
                Some("Application/JSON; charset=utf-8"),
                r#"{"anchor":true}"#
            ),
            Some(true)
        );
        assert_eq!(
            read(Some("application/json"), r#"{"anchor":false}"#),
            Some(false)
        );
        assert_eq!(read(Some("application/json"), "{}"), Some(false));
        assert_eq!(read(Some("application/json"), "{not json"), None, "a 400");
    }
}

/// #4189 — the device answer's `access_policy` is the model field for field,
/// but for its two id lists, which are 24-hex strings. A save sends that
/// answer back, and the request reads it as the same policy.
#[cfg(test)]
mod access_policy_view_tests {
    use super::*;
    use serde_json::Value;

    fn hex(ids: &[ObjectId]) -> Value {
        ids.iter().map(|id| Value::String(id.to_hex())).collect()
    }

    /// What is wrong with the view of `policy`, if anything.
    fn problems(what: &str, policy: AccessPolicy) -> Vec<String> {
        let mut wrong = Vec::new();
        let mut want = serde_json::to_value(&policy).expect("the model serialises");
        want["allowed_role_ids"] = hex(&policy.allowed_role_ids);
        want["allowed_user_ids"] = hex(&policy.allowed_user_ids);
        let got = serde_json::to_value(AccessPolicyView::from(policy.clone()))
            .expect("the view serialises");
        if got != want {
            wrong.push(format!(
                "{what}: the view {got} is not the model with hex ids {want}"
            ));
        }
        // The save: the answer, sent back as the request's `access_policy`.
        match serde_json::from_value::<AccessPolicy>(got) {
            Err(e) => wrong.push(format!("{what}: the answer does not read back: {e}")),
            Ok(back) => {
                let (back, before) = (
                    serde_json::to_value(&back).expect("the model serialises"),
                    serde_json::to_value(&policy).expect("the model serialises"),
                );
                if back != before {
                    wrong.push(format!("{what}: it reads back as {back}, not {before}"));
                }
            }
        }
        wrong
    }

    #[test]
    fn the_view_changes_nothing_but_the_ids_and_reads_back_as_the_same_policy() {
        let every_field = AccessPolicy {
            consent_mode: Some(ConsentMode::Push),
            prompt_owner: Some(true),
            allowed_role_ids: vec![ObjectId::new(), ObjectId::new()],
            allowed_user_ids: vec![ObjectId::new()],
            auto_terminate_idle_minutes: Some(30),
            input_mode: Some(InputMode::Exclusive),
            rc_overlay: Some(false),
            rc_overlay_auto: Some(true),
            lock_on_end: Some(LockOnEnd::Always),
        };
        let mut wrong = problems("every field set", every_field);
        wrong.extend(problems("the default", AccessPolicy::default()));
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}

/// FR-133 P2e: one device's 409 shows this reason to the person who pinned
/// (the bulk push shows its own words for the `pin_downgrade` code), so it
/// names the device's daemon version, never "the agent's". A tag pin carries
/// `agent-v`, the release tags' own spelling and an identity, so the test pins
/// bare versions.
#[cfg(test)]
mod pin_downgrade_words_tests {
    use super::pin_downgrade;

    #[test]
    fn the_downgrade_refusal_names_the_daemon_version() {
        let reason = pin_downgrade("0.4.200", "0.4.237").expect("a downgrade");
        assert_eq!(
            reason,
            "pin 0.4.200 is older than this device's daemon version 0.4.237 — a stale pin \
             would DOWNGRADE this device; pass force=true to do it deliberately"
        );
        assert!(!reason.to_ascii_lowercase().contains("agent"), "{reason}");
    }
}

/// #4553 — a tunnel client's presence table (`tunnel_client_presence`, the
/// twin of `derive_agent_presence`).
#[cfg(test)]
mod tunnel_client_presence_tests {
    use super::{AgentPresence, tunnel_client_presence};
    use bson::DateTime;

    const NOW_MS: i64 = 1_800_000_000_000;
    /// 3 × the tunnel socket's 60 s check, the record's TTL.
    const TRAIL_MS: i64 = 180_000;

    fn now() -> DateTime {
        DateTime::from_millis(NOW_MS)
    }

    fn seen(ms_ago: i64) -> DateTime {
        DateTime::from_millis(NOW_MS - ms_ago)
    }

    /// Every input to one presence. A socket on this pod, or a record another
    /// pod holds, is online whatever the trail says. The trail speaks only
    /// when the directory could not answer: a client the directory says
    /// nobody holds is offline, even seconds after it closed.
    #[test]
    fn every_input_reads_one_presence() {
        use AgentPresence::{Offline, Online, Stale};
        let (fresh, old) = (seen(30_000), seen(10 * 60_000));
        let table = [
            // (socket on this pod, directory, trail, presence)
            (true, Some(true), fresh, Online),
            (true, Some(false), old, Online),
            (true, None, old, Online),
            (false, Some(true), fresh, Online),
            (false, Some(true), old, Online),
            (false, Some(false), fresh, Offline),
            (false, Some(false), old, Offline),
            (false, None, fresh, Stale),
            (false, None, old, Offline),
        ];
        for (local, claimed, last_seen, want) in table {
            let (presence, is_online) = tunnel_client_presence(local, claimed, last_seen, now());
            assert_eq!(
                presence, want,
                "local={local} claimed={claimed:?} last_seen={last_seen}"
            );
            assert_eq!(
                is_online,
                want == Online,
                "is_online is the online state only: local={local} claimed={claimed:?}"
            );
        }
    }

    /// The trail is fresh for the record's TTL and no longer; a trail ahead
    /// of this pod's clock (another pod's skew) is fresh.
    #[test]
    fn the_trail_is_fresh_for_three_checks() {
        let p = |ms_ago| tunnel_client_presence(false, None, seen(ms_ago), now()).0;
        assert_eq!(p(TRAIL_MS - 1), AgentPresence::Stale);
        assert_eq!(p(TRAIL_MS), AgentPresence::Offline);
        assert_eq!(p(-5_000), AgentPresence::Stale);
    }

    /// A client is live on this pod while any socket of it sits, and its
    /// sockets share ONE record token: a second socket keeps the token the
    /// first one minted, a socket closing while another sits releases
    /// nothing, and only the last one out hands the token back. A client new
    /// to the pod mints its own. The shutdown release takes each token once,
    /// and a token it took is refreshed no more.
    #[test]
    fn a_client_is_live_here_while_any_socket_of_it_sits() {
        use super::TunnelClientSockets;
        use bson::oid::ObjectId;
        use std::sync::Arc;

        let sockets = Arc::new(TunnelClientSockets::default());
        let (a, b) = (ObjectId::new(), ObjectId::new());
        assert!(!sockets.is_live(a));

        let (first, t1) = sockets.sit(a, || Some("t1".into()));
        let (second, t2) = sockets.sit(a, || unreachable!("a client here keeps its token"));
        assert_eq!(t1.as_deref(), Some("t1"));
        assert_eq!(
            t2.as_deref(),
            Some("t1"),
            "the second socket claims with it"
        );
        let (other, none) = sockets.sit(b, || None);
        assert_eq!(none, None, "a pod with no directory holds no token");
        assert!(sockets.is_live(a) && sockets.is_live(b));
        assert_eq!(sockets.token(a).as_deref(), Some("t1"));

        // The newer socket closes first: the record stays with the older one.
        assert_eq!(second.leave(), None, "another socket of the client sits");
        assert!(sockets.is_live(a));
        assert_eq!(sockets.token(a).as_deref(), Some("t1"));
        assert_eq!(
            first.leave().as_deref(),
            Some("t1"),
            "the last one releases"
        );
        assert!(!sockets.is_live(a));
        assert_eq!(sockets.token(a), None);

        // Back on this pod, with a new token; the shutdown release takes it.
        let (again, t3) = sockets.sit(a, || Some("t3".into()));
        assert_eq!(t3.as_deref(), Some("t3"));
        assert_eq!(sockets.take_tokens(), vec![(a, "t3".to_string())]);
        assert_eq!(sockets.token(a), None, "a taken token is refreshed no more");
        assert!(sockets.take_tokens().is_empty(), "each token is taken once");
        assert!(sockets.is_live(a), "taking the token leaves the socket");
        assert_eq!(again.leave(), None, "its token was released already");

        drop(other);
        assert!(
            !sockets.is_live(b),
            "a seat dropped without leave() leaves too"
        );
        assert!(
            sockets.clients.is_empty(),
            "the last socket out removes its client's entry"
        );
    }
}

#[cfg(test)]
mod push_deadline_tests {
    //! FR-156 P2a — a push's deadline, its id, and which of its targets wait
    //! for their live work. Everything is read as JSON, the shape the device
    //! and the dashboard see.
    use super::{Push, push_deadline};
    use bson::oid::ObjectId;
    use roomler_ai_remote_control::models::AgentCaps;
    use roomler_ai_remote_control::signaling::ServerMsg;
    use serde_json::Value;

    fn caps(rpc: &[&str]) -> AgentCaps {
        AgentCaps {
            rpc: rpc.iter().map(|word| word.to_string()).collect(),
            ..Default::default()
        }
    }

    /// One push to one target: the frame handed to its socket, which takes
    /// it when `live`, and the target's result.
    fn push_one(push: &Push, caps: &AgentCaps, live: bool) -> (Value, Value) {
        let mut sent = Value::Null;
        let result = push.to(ObjectId::new(), caps, |frame: ServerMsg| {
            sent = serde_json::to_value(&frame).unwrap();
            live
        });
        (sent, serde_json::to_value(&result).unwrap())
    }

    /// W11 — the default 900, `0`, the clamp; `waits` true only for
    /// `update-wait`; each push's own `push_id`, on the frame and on its
    /// target's result.
    #[test]
    fn a_push_carries_its_deadline_and_says_who_waits() {
        // The number: 900 when the body names none, `0` at once, the number
        // asked up to 7 h, and never more.
        assert_eq!(push_deadline(None, true), 900);
        assert_eq!(push_deadline(Some(0), true), 0);
        assert_eq!(push_deadline(Some(1_800), true), 1_800);
        assert_eq!(push_deadline(Some(25_200), true), 25_200);
        assert_eq!(push_deadline(Some(25_201), true), 25_200);
        assert_eq!(push_deadline(Some(u32::MAX), true), 25_200);

        let waits = caps(&["exec", "update-wait"]);
        let push = Push::new(None, None, true);
        let (frame, result) = push_one(&push, &waits, true);
        assert_eq!(frame["t"], "rc:agent.update");
        assert_eq!(
            frame["deadline_secs"], 900,
            "the frame names the number: {frame}"
        );
        assert!(
            frame["push_id"].as_str().is_some_and(|id| !id.is_empty()),
            "the frame names its push: {frame}"
        );
        assert_eq!(result["delivered"], true);
        assert_eq!(result["waits"], true, "update-wait: it waits: {result}");
        assert_eq!(
            result["push_id"], frame["push_id"],
            "the push the frame named"
        );
        assert_eq!(result["deadline_secs"], 900);

        // The number asked goes out as asked, clamped, on the frame and on
        // the result.
        for (asked, sent) in [(0, 0), (1_800, 1_800), (u32::MAX, 25_200)] {
            let (frame, result) = push_one(&Push::new(None, Some(asked), true), &waits, true);
            assert_eq!(frame["deadline_secs"], sent, "{asked}");
            assert_eq!(result["deadline_secs"], sent, "{asked}");
        }

        // `waits` is true only for `update-wait` itself, and only for a push
        // that reached a socket. A device that installs at once still has the
        // push's id: the row says it installs at once.
        for rpc in [
            &[][..],
            &["exec"][..],
            &["update"][..],
            &["update-waits"][..],
            &["update-notice"][..],
            &["tunnel-resume"][..],
        ] {
            let (_, result) = push_one(&push, &caps(rpc), true);
            assert_eq!(result["delivered"], true, "{rpc:?}");
            assert_eq!(result["waits"], false, "{rpc:?} installs at once: {result}");
            assert_eq!(result["push_id"], frame["push_id"], "{rpc:?}");
        }
        let (_, offline) = push_one(&push, &waits, false);
        assert_eq!(offline["delivered"], false);
        assert_eq!(offline["waits"], false, "no socket took it: {offline}");
        assert!(
            offline.get("push_id").is_none(),
            "no push to answer: {offline}"
        );
        assert!(offline.get("deadline_secs").is_none(), "{offline}");

        // Each push has its own id, and every target of one push the same.
        let (a, _) = push_one(&Push::new(None, None, true), &waits, true);
        let (b, _) = push_one(&Push::new(None, None, true), &waits, true);
        assert_ne!(a["push_id"], b["push_id"], "two pushes, two ids");
        let (other, _) = push_one(&push, &caps(&[]), true);
        assert_eq!(other["push_id"], frame["push_id"], "one push, one id");

        // A pin rides beside them, as before.
        let pinned = Push::new(Some("agent-v0.4.243".into()), None, true);
        let (frame, _) = push_one(&pinned, &waits, true);
        assert_eq!(frame["pin"], "agent-v0.4.243");
    }

    /// K2a — with `rc.update_wait` off every push goes out at once:
    /// `deadline_secs: 0`, whatever the body asked. Green on the seam by
    /// design, which sends every push at once.
    #[test]
    fn with_the_switch_off_every_push_goes_out_at_once() {
        for asked in [None, Some(0), Some(900), Some(25_200), Some(u32::MAX)] {
            assert_eq!(push_deadline(asked, false), 0, "{asked:?}");
            let (frame, _) = push_one(
                &Push::new(None, asked, false),
                &caps(&["update-wait"]),
                true,
            );
            assert_eq!(frame["deadline_secs"], 0, "{asked:?}: {frame}");
        }
    }
}
