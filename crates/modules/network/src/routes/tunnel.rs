// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! REST surface for the `roomler` subsystem.
//!
//! Mirrors `crates/api/src/routes/remote_control.rs` for the
//! enrollment flow. The tunnel client (a laptop running
//! `roomler`) is enrolled in the same two-step shape as a
//! remote-control agent: admin issues a single-use `TunnelEnrollment`
//! token, then the operator runs `roomler enroll` which
//! exchanges it for a long-lived `TunnelClient` token.
//!
//! Signalling, forwarding, audit + policy CRUD land in T2.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
};
use bson::oid::ObjectId;
use roomler_ai_db::models::role::permissions;
use roomler_ai_mod_fleet::agent::{
    AgentPresence, derive_tunnel_client_presence, org_accepts_enrollment,
    tunnel_client_presence_batch,
};
use roomler_ai_remote_control::models::{
    AgentStatus, DestinationRule, NodeRef, OsKind, PolicySubject, PolicyTarget, TunnelClient,
};
use roomler_ai_services::auth::SpendPurpose;
use roomler_ai_services::dao::base::{DaoError, PaginationParams};
use roomler_ai_services::dao::tunnel_client::{Claim, ReviveScope};
use roomler_ai_services::quota;
use serde::{Deserialize, Serialize};

use roomler_core::guards::require_permission;
use roomler_core::{ApiError, extractors::auth::AuthUser};

use crate::NetworkState;
use crate::tunnel_admission;
use crate::tunnel_enrollment::{
    self, Action, By, Cap, Found, IfTaken, InstanceRead, KeyedBy, Need, Refusal, Scope, Step,
};

/// 10 minutes — same TTL as the agent enrollment token (see plan
/// §"Security model"; matches `ENROLLMENT_TTL_SECS` in
/// `routes/remote_control.rs`).
const TUNNEL_ENROLLMENT_TTL_SECS: u64 = 600;

// ────────────────────────────────────────────────────────────────────────────
// Tunnel-client enrollment
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct TunnelEnrollmentTokenResponse {
    pub enrollment_token: String,
    pub expires_in: u64,
    pub jti: String,
}

/// POST /api/tenant/{tenant_id}/tunnel-client/enroll-token —
/// a member issues a single-use token the operator pastes into
/// `roomler enroll`. Mirrors `issue_enrollment_token` for
/// agents. The token acts for the person who minted it: it enrolls a
/// new machine as theirs, and re-enrolls a known machine id only if
/// they may (`enroll_tunnel_client`).
pub async fn issue_tunnel_enrollment_token(
    State(state): State<NetworkState>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
) -> Result<Json<TunnelEnrollmentTokenResponse>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;

    if !state.tenants.is_member(tid, auth.user_id).await? {
        return Err(ApiError::NotAMember);
    }
    org_accepts_enrollment(&state.tenants, tid).await?;

    let (token, jti) =
        state
            .auth
            .issue_tunnel_enrollment_token(auth.user_id, tid, TUNNEL_ENROLLMENT_TTL_SECS)?;

    Ok(Json(TunnelEnrollmentTokenResponse {
        enrollment_token: token,
        expires_in: TUNNEL_ENROLLMENT_TTL_SECS,
        jti,
    }))
}

#[derive(Debug, Deserialize)]
pub struct TunnelEnrollRequest {
    pub enrollment_token: String,
    /// The id every server keys a client by: a hash of the client's name and
    /// its host (`derive_machine_id`). An FR-159 client goes on sending it,
    /// beside its `instance_id`, so the row it enrolled before is found (D2).
    pub machine_id: String,
    pub machine_name: String,
    pub os: OsKind,
    pub client_version: String,
    /// FR-159 — the id the install keeps on its machine: 32 lowercase hex.
    /// Absent, or `null`, from an older client.
    #[serde(default)]
    pub instance_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TunnelEnrollResponse {
    pub tunnel_client_id: String,
    pub tenant_id: String,
    pub tunnel_client_token: String,
    /// FR-159 — which id the row is found by again, told only to a request
    /// that carried an `instance_id` ([`tunnel_enrollment::keyed_by`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyed_by: Option<KeyedBy>,
}

/// What a re-enrollment of a LIVE tunnel client answers (409) when the
/// enrollment token was minted for someone who may not make it (#3328).
pub const SOMEONE_ELSES_TUNNEL_CLIENT: &str = "This machine is already enrolled as someone \
     else's tunnel client in this organization. Only its owner, or someone with the Manage \
     devices permission, can enroll it again. Enroll this machine under a different name, or \
     ask an organization administrator.";

/// What a re-enrollment answers (409) when the row the request's own
/// `instance_id` holds is someone else's live tunnel client (FR-159). The id
/// is the install's, not its name's, so another name changes nothing: the
/// sentence says what does.
pub const SOMEONE_ELSES_TUNNEL_INSTANCE: &str = "This tunnel client is already enrolled as \
     someone else's in this organization: the id its configuration keeps on this machine names \
     their client. Only its owner, or someone with the Manage devices permission, can enroll it \
     again. Enroll from another configuration, or ask the client's owner or an organization \
     administrator.";

/// What a re-enrollment of a REMOVED tunnel client answers (409) when the
/// enrollment token was minted for someone without `MANAGE_AGENTS`, its
/// owner included (#3328).
pub const REMOVED_TUNNEL_CLIENT: &str = "This machine's tunnel client was removed from this \
     organization, and only someone with the Manage devices permission can bring it back. Ask \
     an organization administrator for an enrollment token.";

/// What an enrollment answers (403) when the person its token was minted for
/// is no longer a member of the token's org: the token acts for them, and a
/// tunnel client ends with its owner's membership (`crate::membership`).
pub const ENROLLER_LEFT_THE_ORG: &str = "This enrollment token was issued to someone who is no \
     longer a member of this organization, so it cannot enroll a tunnel client. Ask a member of \
     the organization for a new enrollment token.";

/// POST /api/tunnel-client/enroll — public (no user JWT);
/// authenticates via the tunnel-enrollment token and returns a
/// long-lived TunnelClient JWT. Rehydrates an existing row if one is found
/// (covers soft-deleted tombstones too — see
/// [`TunnelClientDao::find_by_tenant_and_machine`]): for an older client, the
/// row with its `(tenant_id, machine_id)`; for an FR-159 client, the row its
/// `instance_id` holds, else an unclaimed row with its `machine_id`, which it
/// claims ([`tunnel_enrollment`]).
///
/// The request carries no user session, so the enrollment acts for the
/// person the token was minted for (its `sub`): a new row is theirs
/// (`owner_user_id`), and so is the minted token's owner.
///
/// #3328 — the order is the contract:
/// 0. FR-159 — an `instance_id` that is not 32 lowercase hex is a 400 while
///    `rc.tunnel_instance_id` is on: the request's shape, read before the
///    token, as the body's own parse is;
/// 1. the token is verified, and comes back unspent;
/// 2. the archived-org gate (#3042);
/// 3. the person the token was minted for is still a member of its org
///    (403 [`ENROLLER_LEFT_THE_ORG`] otherwise): a tunnel client acts for
///    them, and ends with their membership (`crate::membership`);
/// 4. the rows, by each id, and what to do with them
///    ([`tunnel_enrollment::decide`]): a row found again re-enrolls only for
///    its owner, while the client is live, or for a holder of
///    `MANAGE_AGENTS` ([`revive_scope`], 409 otherwise); a new row meets the
///    plan's tunnel-client cap (403). For an FR-159 client that met someone
///    else's live row by its `machine_id` alone, the new row is its own (D4),
///    and a claim reads the cap too, for the row a lost race makes;
/// 5. the token is spent on the used-token ledger: 401 if it was spent
///    before, a retryable 503 if the ledger cannot answer;
/// 6. the row is written; the membership is asked again (a removal that
///    lands between steps 3 and 6 has already listed the person's clients
///    and would not see this row, so a row written for someone who is no
///    longer a member is removed here and refused like step 3); and the
///    client's token is minted from the spent token.
///
/// Every refusal before step 5 leaves the token unspent and writes nothing.
/// After it, only a race refuses: a row that left the scope decided in step
/// 4 (409), or a claim lost to another install while the plan was at its cap
/// (403).
pub async fn enroll_tunnel_client(
    State(state): State<NetworkState>,
    Json(body): Json<TunnelEnrollRequest>,
) -> Result<Json<TunnelEnrollResponse>, ApiError> {
    // FR-159 — the request's own id first: a malformed one is refused 400
    // before anything is read or spent. With the switch off, a request that
    // carries one is read as an older client's.
    let read = tunnel_enrollment::read_instance_id(
        body.instance_id.as_deref(),
        state.fleet.settings.rc.tunnel_instance_id,
    )
    .map_err(|why| ApiError::BadRequest(why.to_string()))?;

    let token = state
        .auth
        .verify_tunnel_enrollment_token(&body.enrollment_token)?;
    let claims = token.claims();
    let tid = ObjectId::parse_str(&claims.tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id claim".to_string()))?;
    let enroller = ObjectId::parse_str(&claims.sub)
        .map_err(|_| ApiError::BadRequest("Invalid admin user id claim".to_string()))?;

    // #3042 — before the row below: this is the door that revives a tombstone.
    org_accepts_enrollment(&state.tenants, tid).await?;

    // The token acts for the person it was minted for (a pairing's: its
    // approver), so it enrolls nothing once they are no longer a member: the
    // membership's end removed their clients, and this must not write a new
    // one. A plain `Forbidden`, never `NotAMember` (the code a page leaves the
    // org on): this door is an installer's.
    if !state.tenants.is_member(tid, enroller).await? {
        tracing::info!(
            tenant_id = %tid, %enroller,
            "tunnel-client: enrollment refused: the token's person is no longer a member"
        );
        return Err(ApiError::Forbidden(ENROLLER_LEFT_THE_ORG.to_string()));
    }

    // The rows, by each id, live or removed: the install's own first, and the
    // legacy hash only when no row holds it. An older client has only the
    // hash.
    let by_instance = match read {
        InstanceRead::Used(instance_id) => {
            state
                .tunnel_clients
                .find_by_tenant_and_instance(tid, instance_id)
                .await?
        }
        InstanceRead::Absent | InstanceRead::Ignored => None,
    };
    let by_machine = match by_instance {
        Some(_) => None,
        None => {
            state
                .tunnel_clients
                .find_by_tenant_and_machine(tid, &body.machine_id)
                .await?
        }
    };
    let found = Found {
        by_instance: by_instance.as_ref().map(found_row).transpose()?,
        by_machine: by_machine.as_ref().map(found_row).transpose()?,
    };

    // What to do is one pure function of what was read. It asks for the
    // scope's answer, and then for the cap's, only when it needs one: an
    // owner's revival reads neither, and a cap read for a row nobody makes
    // would count a collision that never happened.
    let scope = match tunnel_enrollment::decide(read, &found, None, None) {
        Step::Need(Need::Scope(by)) => {
            let row = match by {
                By::Instance => by_instance.as_ref(),
                By::Machine => by_machine.as_ref(),
            }
            .ok_or_else(|| {
                ApiError::Internal("the enrollment asked the scope of no row".to_string())
            })?;
            Some(revive_scope(&state, tid, enroller, row).await?)
        }
        _ => None,
    };
    let cap = match tunnel_enrollment::decide(read, &found, scope, None) {
        Step::Need(Need::Cap) => Some(plan_cap(&state, tid).await?),
        _ => None,
    };
    let action = match tunnel_enrollment::decide(read, &found, scope, cap.as_ref()) {
        Step::Decided(Ok(action)) => action,
        Step::Decided(Err(refusal)) => {
            tracing::info!(
                tenant_id = %tid, %enroller, ?refusal,
                "tunnel-client: enrollment refused before the spend"
            );
            return Err(refused(refusal));
        }
        Step::Need(need) => {
            return Err(ApiError::Internal(format!(
                "the enrollment's decision still needs {need:?}"
            )));
        }
    };

    // #3328 — the token's one use, after every refusal above and before every
    // write below. On EVERY branch: a replay against a known machine id would
    // still mint a fresh year-long token for that client.
    let spent = state
        .used_tokens
        .spend(token, SpendPurpose::TunnelEnroll)
        .await?;

    // `None` from a revival: the row left the scope decided above in the
    // meantime (an admin removed it, say). The token is spent by now, but
    // bringing the client back would undo a removal this enrollment may not
    // undo, so it is refused like any other.
    let client = match action {
        Action::Revive { id, scope } => state
            .tunnel_clients
            .rehydrate(id, &body.machine_name, body.os, &body.client_version, scope)
            .await?
            .ok_or_else(|| ApiError::Conflict(REMOVED_TUNNEL_CLIENT.to_string()))?,
        Action::Claim {
            id,
            instance_id,
            scope,
            if_taken,
        } => match state
            .tunnel_clients
            .claim(
                id,
                instance_id,
                &body.machine_name,
                body.os,
                &body.client_version,
                scope,
            )
            .await?
        {
            Claim::Claimed(row) | Claim::Revived(row) => row,
            // Another install claimed it first: this one gets a row of its
            // own, under the cap read before the spend.
            Claim::TakenByAnother => match if_taken {
                IfTaken::Create => {
                    create_row(&state, tid, enroller, &body, Some(instance_id)).await?
                }
                IfTaken::Refuse(refusal) => return Err(refused(refusal)),
            },
            Claim::OutOfScope => {
                return Err(ApiError::Conflict(REMOVED_TUNNEL_CLIENT.to_string()));
            }
        },
        Action::Create { instance_id } => {
            create_row(&state, tid, enroller, &body, instance_id).await?
        }
    };

    let client_id = client
        .id
        .ok_or_else(|| ApiError::Internal("tunnel client missing _id".to_string()))?;
    // The membership again, now that the row exists. A removal deletes the
    // membership and THEN lists the person's clients to remove them: a write
    // that landed after that list landed after the delete, so this read sees
    // it, and the row is removed the way the removal would have removed it.
    // A read that fails mints: the check above passed a moment ago, and a
    // row the race and a fault left behind is what the operator step finds.
    match state.tenants.is_member(tid, enroller).await {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(
                tenant_id = %tid, %enroller, %client_id,
                "tunnel-client: the token's person stopped being a member during the enrollment; removing the row"
            );
            if let Err(e) =
                end_tunnel_client(&state, tid, client_id, &client.machine_id, ENROLLER_LEFT).await
            {
                tracing::error!(
                    tenant_id = %tid, %client_id, %e,
                    alert = crate::membership::ALERT,
                    "tunnel-client: could not remove a row written for a non-member; the operator step will find it"
                );
            }
            return Err(ApiError::Forbidden(ENROLLER_LEFT_THE_ORG.to_string()));
        }
        Err(e) => {
            tracing::warn!(
                tenant_id = %tid, %enroller, %client_id, %e,
                "tunnel-client: could not read the membership again after the write; minting on the first read"
            );
        }
    }
    // FR-103 — at the row's CURRENT generation, so a client revived after a
    // removal gets a token that is accepted, and its old ones are not. The
    // mint takes the spent token (#3328), and reads the org and the owner
    // from it.
    let tunnel_client_token = state.auth.issue_tunnel_client_token(
        spent,
        client_id,
        client.token_gen,
        Some(state.fleet.settings.rc.agent_token_ttl_secs),
    )?;

    Ok(Json(TunnelEnrollResponse {
        tunnel_client_id: client_id.to_hex(),
        tenant_id: tid.to_hex(),
        tunnel_client_token,
        keyed_by: tunnel_enrollment::keyed_by(read),
    }))
}

/// #3328 — may the person an enrollment token was minted for re-enroll a
/// tunnel client the org already has, found by either of the request's ids?
/// Its owner may, while the client is live. A holder of `MANAGE_AGENTS` may,
/// live or removed: a removed client comes back only through one, its owner
/// included, and comes back as theirs (the reviver owns it, as its new token
/// acts for them; a live client keeps its owner). Anyone else is out of
/// scope: [`tunnel_enrollment::decide`] refuses them 409 before the token is
/// spent, so nothing is written and the token can still enroll a machine of
/// its own. The one exception is FR-159's D4: an install that met someone
/// else's LIVE row by the legacy `machine_id` alone gets a row of its own.
///
/// The answer is also the scope the write holds (`ReviveScope`), so a
/// removal that lands between this read and that write is not undone.
///
/// The permission is read only when it decides something, so an owner
/// re-enrolling their own live client costs no extra read: the enroll route
/// asked whether they are still a member before this. A read that FAILED
/// refuses as the archived-org gate does (500), and the token stays unspent.
async fn revive_scope(
    state: &NetworkState,
    tid: ObjectId,
    enroller: ObjectId,
    row: &TunnelClient,
) -> Result<Scope, ApiError> {
    let removed = row.deleted_at.is_some();
    if !removed && row.owner_user_id == enroller {
        return Ok(Scope::In(ReviveScope::LiveOwnedBy(enroller)));
    }
    let manages_devices = match state.tenants.get_member_permissions(tid, enroller).await {
        Ok(held) => permissions::has(held, permissions::MANAGE_AGENTS),
        Err(DaoError::NotAMember) => false,
        Err(e) => return Err(e.into()),
    };
    if manages_devices {
        return Ok(Scope::In(ReviveScope::LiveOrRemoved(enroller)));
    }
    tracing::info!(
        tenant_id = %tid, tunnel_client_id = ?row.id, %enroller, removed,
        "tunnel-client: out of the enroller's scope: not the owner of a live client, and no MANAGE_AGENTS"
    );
    Ok(if removed {
        Scope::Removed
    } else {
        Scope::SomeoneElses
    })
}

/// S5 — the plan's tunnel-client cap, for a new row. Mirrors the device cap
/// in `enroll_agent`: only NEW rows consume a slot, so it is read only when
/// the decision can make one.
async fn plan_cap(state: &NetworkState, tid: ObjectId) -> Result<Cap, ApiError> {
    let tenant = state.tenants.base.find_by_id(tid).await?;
    let used = state.tunnel_clients.count_active_for_tenant(tid).await?;
    // FR-32: decision + record in `quota::check`. `MaxTunnelClients` is an
    // established limit, so it refuses whatever the mode says. FR-102 P4 —
    // through core, which also counts the collision per org.
    Ok(
        match roomler_core::quota::check(state, &tenant, quota::Limit::MaxTunnelClients, used) {
            Ok(()) => Cap::Room,
            Err(d) => Cap::Full(format!(
                "Tunnel-client limit reached for the {:?} plan ({} of {} used). \
                 Upgrade the plan or remove a tunnel client first.",
                d.plan, d.used, d.max
            )),
        },
    )
}

/// What the decision reads of a row the route found.
fn found_row(row: &TunnelClient) -> Result<tunnel_enrollment::Row<'_>, ApiError> {
    Ok(tunnel_enrollment::Row {
        id: row
            .id
            .ok_or_else(|| ApiError::Internal("tunnel client missing _id".to_string()))?,
        instance_id: row.instance_id.as_deref(),
    })
}

/// A refusal's answer, with its sentence.
fn refused(refusal: Refusal) -> ApiError {
    match refusal {
        Refusal::SomeoneElses => ApiError::Conflict(SOMEONE_ELSES_TUNNEL_CLIENT.to_string()),
        Refusal::SomeoneElsesInstance => {
            ApiError::Conflict(SOMEONE_ELSES_TUNNEL_INSTANCE.to_string())
        }
        Refusal::Removed => ApiError::Conflict(REMOVED_TUNNEL_CLIENT.to_string()),
        Refusal::Cap(why) => ApiError::Forbidden(why),
    }
}

/// A row of its own, the enroller's. An FR-159 client's row takes its
/// `instance_id` as its `machine_id` too: unique under the `machine_id`
/// index, and a value no older client sends. An older client's row keeps
/// the hash it sent.
async fn create_row(
    state: &NetworkState,
    tid: ObjectId,
    enroller: ObjectId,
    body: &TunnelEnrollRequest,
    instance_id: Option<&str>,
) -> Result<TunnelClient, ApiError> {
    let machine_id = instance_id.map_or_else(|| body.machine_id.clone(), str::to_string);
    Ok(state
        .tunnel_clients
        .create(
            tid,
            enroller,
            body.machine_name.clone(),
            machine_id,
            instance_id.map(str::to_string),
            body.os,
            body.client_version.clone(),
        )
        .await?)
}

// ────────────────────────────────────────────────────────────────────────────
// Tunnel-client agent roster (SOCKS mesh routing)
// ────────────────────────────────────────────────────────────────────────────

/// One agent in the tenant, for the SOCKS mesh's name → agent-id routing
/// and (Phase 2) subnet-router CIDR → agent-id routing.
#[derive(Debug, Serialize)]
pub struct TunnelAgentInfo {
    pub agent_id: String,
    pub name: String,
    pub online: bool,
    /// Subnet-router CIDRs this agent is a gateway for. The mesh
    /// longest-prefix-matches a LAN-IP target against these.
    pub routes: Vec<String>,
}

/// GET /api/tunnel-client/agents — the tenant's agent roster, so
/// `roomler socks5` (mesh mode) can route a CONNECT by friendly agent
/// name instead of the raw 24-hex id. Authenticated by the caller's TunnelClient
/// JWT (`Authorization: Bearer <token>`) and scoped to that token's tenant.
pub async fn list_tenant_agents(
    State(state): State<NetworkState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Vec<TunnelAgentInfo>>, ApiError> {
    let token = bearer_token(&headers)
        .ok_or_else(|| ApiError::Unauthorized("missing tunnel-client bearer token".to_string()))?;
    let claims = state
        .auth
        .verify_tunnel_client_token(token)
        .map_err(|_| ApiError::Unauthorized("invalid tunnel-client token".to_string()))?;
    // FR-103 — the row is the revocation list here too. This route used to
    // trust a valid signature alone, so a removed or quarantined client kept
    // reading the org's roster for the rest of its token's year.
    let client =
        accepted_tunnel_client(&state, &claims.sub, &claims.tenant_id, claims.generation).await?;
    let tid = client.tenant_id;

    // Tenants have tens of agents; one large page covers them.
    let params = PaginationParams {
        per_page: 500,
        ..Default::default()
    };
    let page = state.fleet.agents.list_for_tenant(tid, &params).await?;
    let agents = page
        .items
        .into_iter()
        .map(|a| {
            let online =
                a.id.map(|i| state.fleet.rc_hub.is_agent_online(i))
                    .unwrap_or(false);
            TunnelAgentInfo {
                agent_id: a.id.map(|i| i.to_hex()).unwrap_or_default(),
                name: a.name,
                online,
                routes: a.routes,
            }
        })
        .collect();
    Ok(Json(agents))
}

/// FR-103 — the tunnel-client twin of fleet's `accepted_agent`: the row the
/// claims name, refused with 401 and the rule's reason when the tunnel-client
/// admission rule ([`tunnel_admission::admission`]: the row and its owner's
/// membership, FR-163), asked with the token's generation, refuses it. It is
/// the rule the tunnel-client socket applies at its upgrade, at every 60 s
/// check and at each `rc:tunnel.open`. A lookup FAILURE, of the row or of the
/// membership, is a 500, never a 401: a database wobble must not tell a
/// healthy client its credential is dead. `NotFound` is the authoritative "no
/// such client".
async fn accepted_tunnel_client(
    state: &NetworkState,
    sub: &str,
    tenant: &str,
    generation: u32,
) -> Result<roomler_ai_remote_control::models::TunnelClient, ApiError> {
    let client_id = ObjectId::parse_str(sub)
        .map_err(|_| ApiError::Unauthorized("invalid tunnel-client id in claims".to_string()))?;
    let tenant_id = ObjectId::parse_str(tenant)
        .map_err(|_| ApiError::Unauthorized("invalid tenant_id in claims".to_string()))?;
    let client = state
        .tunnel_clients
        .find_any_in_tenant(tenant_id, client_id)
        .await
        .map_err(|e| match e {
            roomler_ai_services::dao::base::DaoError::NotFound => {
                ApiError::Unauthorized("no such tunnel client".to_string())
            }
            other => ApiError::Internal(format!("tunnel-client lookup: {other}")),
        })?;
    match tunnel_admission::admission(
        &state.tenants,
        &client,
        generation,
        state.fleet.settings.rc.token_generation_check,
    )
    .await
    {
        Ok(None) => Ok(client),
        Ok(Some(refusal)) => Err(ApiError::Unauthorized(refusal.reason().to_string())),
        Err(e) => Err(ApiError::Internal(format!(
            "tunnel-client owner's membership: {e}"
        ))),
    }
}

/// FR-103 — what `POST /api/tunnel-client/renew` answers.
#[derive(Debug, Serialize, Deserialize)]
pub struct RenewedTunnelClientToken {
    pub tunnel_client_token: String,
    /// RFC 3339.
    pub expires_at: String,
}

/// POST /api/tunnel-client/renew — FR-103: a `roomler` client buys a fresh
/// token with the one it holds, up to `RENEWAL_GRACE_SECS` past its `exp`.
/// The row is checked as on every tunnel-client route, and the new token keeps
/// the same owner. Idempotent; `rc.token_renewal = false` answers 404.
pub async fn renew_tunnel_client(
    State(state): State<NetworkState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<RenewedTunnelClientToken>, ApiError> {
    if !state.fleet.settings.rc.token_renewal {
        return Err(ApiError::NotFound(
            "token renewal is switched off on this server".to_string(),
        ));
    }
    let token = bearer_token(&headers)
        .ok_or_else(|| ApiError::Unauthorized("missing tunnel-client bearer token".to_string()))?;
    let claims = state
        .auth
        .verify_tunnel_client_token_for_renewal(token)
        .map_err(|e| ApiError::Unauthorized(e.to_string()))?;
    let owner = ObjectId::parse_str(&claims.owner_user_id)
        .map_err(|_| ApiError::Unauthorized("invalid owner in claims".to_string()))?;
    let client =
        accepted_tunnel_client(&state, &claims.sub, &claims.tenant_id, claims.generation).await?;
    let client_id = client
        .id
        .ok_or_else(|| ApiError::Internal("tunnel client missing _id".to_string()))?;
    let ttl = state.fleet.settings.rc.agent_token_ttl_secs;
    let tunnel_client_token = state.auth.renew_tunnel_client_token(
        client_id,
        client.tenant_id,
        owner,
        client.token_gen,
        Some(ttl),
    )?;
    let expires_at = bson::DateTime::from_millis(
        bson::DateTime::now()
            .timestamp_millis()
            .saturating_add((ttl as i64).saturating_mul(1000)),
    )
    .try_to_rfc3339_string()
    .unwrap_or_default();
    tracing::info!(
        tenant_id = %client.tenant_id, %client_id, token_gen = client.token_gen, %expires_at,
        "fr-103: tunnel-client token renewed"
    );
    Ok(Json(RenewedTunnelClientToken {
        tunnel_client_token,
        expires_at,
    }))
}

/// Extract the `Bearer <token>` value from the `Authorization` header.
fn bearer_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

// ────────────────────────────────────────────────────────────────────────────
// Tunnel-client listing (admin UI)
// ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct TunnelClientResponse {
    pub id: String,
    pub tenant_id: String,
    pub owner_user_id: String,
    pub name: String,
    /// Admin-set friendly label; display-only (see `AgentResponse`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Admin-set fleet labels.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub machine_id: String,
    pub os: OsKind,
    pub client_version: String,
    /// `online`/`offline` = active, written `offline` with the row; only a write
    /// to the database sets `quarantined` or `unenrolled` (#4671). Never presence (#4553).
    pub status: AgentStatus,
    pub last_seen_at: String,
    /// #4553 — `online` | `stale` | `offline`, from the client's live
    /// tunnel socket (`fleet::agent::derive_tunnel_client_presence`, the
    /// derivation the unified device list reads too).
    pub presence: AgentPresence,
    /// `presence == online`, as on an agent.
    pub is_online: bool,
}

fn to_tunnel_client_response(
    c: roomler_ai_remote_control::models::TunnelClient,
    presence: AgentPresence,
    is_online: bool,
) -> TunnelClientResponse {
    TunnelClientResponse {
        id: c.id.map(|i| i.to_hex()).unwrap_or_default(),
        tenant_id: c.tenant_id.to_hex(),
        owner_user_id: c.owner_user_id.to_hex(),
        name: c.name,
        display_name: c.display_name,
        tags: c.tags,
        machine_id: c.machine_id,
        os: c.os,
        client_version: c.client_version,
        status: c.status,
        last_seen_at: c.last_seen_at.try_to_rfc3339_string().unwrap_or_default(),
        presence,
        is_online,
    }
}

/// GET /api/tenant/{tenant_id}/tunnel-client — paginated list of
/// enrolled tunnel clients for the tenant. Mirrors `list_agents`: each row
/// carries its client's presence, read from its live socket (#4553).
pub async fn list_tunnel_clients(
    State(state): State<NetworkState>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    Query(params): Query<PaginationParams>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;

    if !state.tenants.is_member(tid, auth.user_id).await? {
        return Err(ApiError::NotAMember);
    }

    let page = state.tunnel_clients.list_for_tenant(tid, &params).await?;
    let directory = tunnel_client_presence_batch(&state.fleet, &page.items).await;
    let items: Vec<TunnelClientResponse> = page
        .items
        .into_iter()
        .map(|c| {
            let (presence, is_online) =
                derive_tunnel_client_presence(&state.fleet, &c, directory.as_ref());
            to_tunnel_client_response(c, presence, is_online)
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

#[derive(Debug, Deserialize)]
pub struct UpdateTunnelClientRequest {
    pub name: Option<String>,
    /// `Some("")` clears (same convention as the agent route).
    pub display_name: Option<String>,
    pub tags: Option<Vec<String>>,
}

/// PUT /api/tenant/{tenant_id}/tunnel-client/{client_id} — rename / relabel a
/// tunnel client SERVER-side. For an older client this is the only in-place
/// rename there is: its client-side rename derives a fresh machine_id and
/// enrolls a brand-new row. An FR-159 client keeps its `instance_id` across a
/// rename, so its re-enrollment renames its row in place, unless an admin set
/// the name (`name_admin_set`).
/// Mirrors `remote_control::update_agent` incl. the overlay/MagicDNS
/// propagation and the additive response envelope. `MANAGE_AGENTS`, decided
/// before the client id is parsed or the body read (#4218): a caller without
/// it gets the gate's answer whatever the id and the body are. A holder is
/// answered a body that does not parse as the `Json` extractor answered it
/// (`ApiError::JsonBody`), whatever the id.
pub async fn update_tunnel_client(
    State(state): State<NetworkState>,
    auth: AuthUser,
    Path((tenant_id, client_id)): Path<(String, String)>,
    body: Result<Json<UpdateTunnelClientRequest>, JsonRejection>,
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
    let cid = ObjectId::parse_str(&client_id)
        .map_err(|_| ApiError::BadRequest("Invalid client_id".to_string()))?;

    // Tenant-scope the target first, LIVE — a bogus, foreign or REMOVED id
    // 404s (#1829). The setters below are live-scoped on their own too; this
    // read is what makes a stale page's edit of a removed client a clean 404
    // rather than a silent no-op.
    state.tunnel_clients.find_live_in_tenant(tid, cid).await?;

    let mut dns_renamed: Option<bool> = None;
    let mut dns_name: Option<String> = None;
    if let Some(name) = body.name {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(ApiError::BadRequest("name must not be empty".to_string()));
        }
        state.tunnel_clients.rename(tid, cid, &name).await?;
        if let Some(node) = state
            .overlay_nodes
            .find_live_by_tunnel_client(tid, cid)
            .await?
        {
            match crate::overlay::propagate_node_rename(&state, &node, &name).await {
                Some(label) => {
                    dns_renamed = Some(true);
                    dns_name = Some(label);
                }
                None => dns_renamed = Some(false),
            }
        }
    }
    if let Some(display_name) = body.display_name {
        let trimmed = display_name.trim();
        state
            .tunnel_clients
            .set_display_name(tid, cid, (!trimmed.is_empty()).then_some(trimmed))
            .await?;
    }
    if let Some(tags) = body.tags {
        let normalized = roomler_ai_mod_fleet::agent::normalize_tags(tags)?;
        state.tunnel_clients.set_tags(tid, cid, &normalized).await?;
    }

    let client = state.tunnel_clients.find_live_in_tenant(tid, cid).await?;
    let directory = tunnel_client_presence_batch(&state.fleet, std::slice::from_ref(&client)).await;
    let (presence, is_online) =
        derive_tunnel_client_presence(&state.fleet, &client, directory.as_ref());
    Ok(Json(serde_json::json!({
        "updated": true,
        "client": to_tunnel_client_response(client, presence, is_online),
        "dns_renamed": dns_renamed,
        "dns_name": dns_name,
    })))
}

/// The reason a removal of a row an enrollment wrote for a non-member is
/// logged with (the overlay release's `reason`).
const ENROLLER_LEFT: &str = "enroller_left";

/// What removing one tunnel client did ([`end_tunnel_client`]).
pub(crate) struct EndedTunnelClient {
    /// This call tombstoned the row; `false` when it was removed already.
    pub tombstoned: bool,
    /// The overlay lease this call released, if the client held one.
    pub released: Option<crate::overlay::ReleasedNode>,
}

/// Remove one tunnel client, in the order every removal needs: tombstone the
/// row (`deleted_at`, and `token_gen` advanced so every token it holds is
/// refused), THEN release its overlay node (peers get a `removes` delta, its
/// address returns to the tenant pool).
///
/// The tombstone first: from there a join on the socket the client still
/// holds is refused (`handle_overlay_join`), so the release cannot be
/// followed by a fresh lease that nothing would release. The release reads
/// the node, not the row, and logs a failure rather than returning it
/// (`release_overlay_node`). A LIVE connection is closed by the 60 s
/// `spawn_revocation_check` sweep in `ws::tunnel`, which sees `deleted_at`.
///
/// The one way a tunnel client is removed: a device manager's DELETE, and
/// the end of its owner's org membership (`crate::membership`), both come
/// here.
pub(crate) async fn end_tunnel_client(
    state: &NetworkState,
    tenant_id: ObjectId,
    client_id: ObjectId,
    machine_id: &str,
    reason: &str,
) -> Result<EndedTunnelClient, DaoError> {
    let tombstoned = state
        .tunnel_clients
        .soft_delete(tenant_id, client_id)
        .await?;
    let released = crate::overlay::release_overlay_node_for(
        state,
        tenant_id,
        machine_id,
        &NodeRef::TunnelClient {
            tunnel_client_id: client_id,
        },
        reason,
    )
    .await;
    Ok(EndedTunnelClient {
        tombstoned,
        released,
    })
}

/// DELETE /api/tenant/{tenant_id}/tunnel-client/{client_id} — remove a tunnel
/// client from the fleet.
///
/// The mirror of `remote_control::delete_agent`: soft-deletes the client row,
/// then evicts its overlay node (peers get a `removes` delta, its address
/// returns to the tenant pool), through [`end_tunnel_client`]. Revocation of a
/// LIVE connection rides the existing 60 s `spawn_revocation_check` sweep in
/// `ws::tunnel`, which closes the socket once it sees `deleted_at`.
///
/// Gated on `MANAGE_AGENTS` — the device-management bit; there is no separate
/// tunnel-client permission and minting one would mean a role migration.
pub async fn delete_tunnel_client(
    State(state): State<NetworkState>,
    auth: AuthUser,
    Path((tenant_id, client_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;
    let cid = ObjectId::parse_str(&client_id)
        .map_err(|_| ApiError::BadRequest("Invalid client_id".to_string()))?;

    require_permission(
        &state,
        tid,
        auth.user_id,
        permissions::MANAGE_AGENTS,
        "MANAGE_AGENTS",
    )
    .await?;

    // Read first, LIVE — tenant-scopes the target and 404s a bogus id, and
    // makes a REPEAT delete a 404 too (#1829): re-finding the tombstone would
    // re-run the release on an already-released node, re-stamp `deleted_at`
    // (the removal time, lost) and report `deleted: true` for a removal
    // someone else did. 404 is the one answer that leaves the state alone.
    let client = state.tunnel_clients.find_live_in_tenant(tid, cid).await?;

    // Tombstone first, then the release: the order `end_tunnel_client` keeps.
    let ended =
        end_tunnel_client(&state, tid, cid, &client.machine_id, "tunnel_client_delete").await?;

    Ok(Json(serde_json::json!({
        "deleted": true,
        "overlay_released": ended.released.is_some(),
        "overlay_ip": ended.released.as_ref().map(|r| r.overlay_ip.clone()),
    })))
}

// ────────────────────────────────────────────────────────────────────────────
// Tunnel policy CRUD (admin UI)
// ────────────────────────────────────────────────────────────────────────────

/// The gate on EVERY tunnel-policy route, the reads included: `MANAGE_AGENTS`
/// in the path org, the bit the overlay ACL beside it already sits behind
/// (`overlay_policy::gate`). A tunnel policy is an access grant: it names who
/// may reach which `host:port` through which of the org's devices. Writing one
/// is a device-management action, and the list is the org's whole ACL, its
/// internal hosts and ports included. Membership alone authorizes neither
/// (security-baseline.md §3).
///
/// Decided FIRST, before the policy id is parsed, the body read or the policy
/// looked up (#4187). A member without the bit therefore gets one 403
/// `forbidden` whatever the id names (a policy of theirs, another org's,
/// nothing) and whatever the body is. It is never `not_a_member`, the one 403
/// the web app leaves the org on; someone outside the org still gets that,
/// from the membership read inside `require_permission`.
///
/// So the writes take their body as `Result<Json<T>, JsonRejection>` and read
/// it after this: as an extractor, `Json<T>` answered a body that does not
/// parse with a 400, 415 or 422 before the handler ran. A holder is answered
/// such a body as before (`ApiError::JsonBody`).
///
/// ⚠️ The forward itself (`crate::tunnel::handle_forward_request`) reads no
/// permission bit, and must not: the policy IS the grant. It exists to let
/// people who hold no management bit reach what a holder named them for, so a
/// bit there would either defeat it or repeat it.
async fn tunnel_policy_manager(
    state: &NetworkState,
    tenant_id: &str,
    auth: &AuthUser,
) -> Result<ObjectId, ApiError> {
    let tid = ObjectId::parse_str(tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;
    require_permission(
        state,
        tid,
        auth.user_id,
        permissions::MANAGE_AGENTS,
        "MANAGE_AGENTS",
    )
    .await?;
    Ok(tid)
}

/// Wire shape for create + update: the `roomler_ai_remote_control::models`
/// types as they deserialize. A subject or target is `{kind, id}`, a
/// catch-all `{kind}`; an id is the 24-hex string or bson's `{"$oid"}`,
/// both stored as an ObjectId. Answers carry the hex (`PolicySubjectView`).
#[derive(Debug, Deserialize)]
pub struct TunnelPolicyCreateRequest {
    pub name: String,
    pub subjects: Vec<PolicySubject>,
    pub targets: Vec<PolicyTarget>,
    pub allowlist: Vec<DestinationRule>,
    #[serde(default)]
    pub max_concurrent_flows: Option<u32>,
    #[serde(default)]
    pub max_bytes_per_session: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct TunnelPolicyUpdateRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub subjects: Option<Vec<PolicySubject>>,
    #[serde(default)]
    pub targets: Option<Vec<PolicyTarget>>,
    #[serde(default)]
    pub allowlist: Option<Vec<DestinationRule>>,
    /// `Some(None)` clears the ceiling; `Some(Some(v))` sets it;
    /// absent leaves it unchanged. Two-level Option matches the
    /// DAO's three-way intent. JSON wire: `null` to clear,
    /// integer to set, omit field to leave alone.
    #[serde(default, deserialize_with = "deserialize_clearable_u32")]
    pub max_concurrent_flows: Option<Option<u32>>,
    #[serde(default, deserialize_with = "deserialize_clearable_u64")]
    pub max_bytes_per_session: Option<Option<u64>>,
}

fn deserialize_clearable_u32<'de, D>(de: D) -> Result<Option<Option<u32>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<u32> = Option::deserialize(de)?;
    Ok(Some(v))
}

fn deserialize_clearable_u64<'de, D>(de: D) -> Result<Option<Option<u64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<u64> = Option::deserialize(de)?;
    Ok(Some(v))
}

#[derive(Debug, Serialize)]
pub struct TunnelPolicyResponse {
    pub id: String,
    pub tenant_id: String,
    pub name: String,
    pub subjects: Vec<PolicySubjectView>,
    pub targets: Vec<PolicyTargetView>,
    pub allowlist: Vec<DestinationRule>,
    pub max_concurrent_flows: Option<u32>,
    pub max_bytes_per_session: Option<u64>,
    pub created_at: String,
    pub updated_at: String,
}

impl From<roomler_ai_remote_control::models::TunnelPolicy> for TunnelPolicyResponse {
    fn from(p: roomler_ai_remote_control::models::TunnelPolicy) -> Self {
        Self {
            id: p.id.map(|i| i.to_hex()).unwrap_or_default(),
            tenant_id: p.tenant_id.to_hex(),
            name: p.name,
            subjects: p.subjects.into_iter().map(Into::into).collect(),
            targets: p.targets.into_iter().map(Into::into).collect(),
            allowlist: p.allowlist,
            max_concurrent_flows: p.max_concurrent_flows,
            max_bytes_per_session: p.max_bytes_per_session,
            created_at: p.created_at.try_to_rfc3339_string().unwrap_or_default(),
            updated_at: p.updated_at.try_to_rfc3339_string().unwrap_or_default(),
        }
    }
}

/// Reject empty / malformed inputs before they reach the DAO. Surface
/// a clean 400 rather than relying on Mongo to bounce malformed BSON.
fn validate_policy_input(
    name: &str,
    subjects: &[PolicySubject],
    targets: &[PolicyTarget],
    allowlist: &[DestinationRule],
) -> Result<(), ApiError> {
    if name.trim().is_empty() {
        return Err(ApiError::BadRequest("name must not be empty".into()));
    }
    if subjects.is_empty() {
        return Err(ApiError::BadRequest(
            "subjects must contain at least one entry (use AllUsers for catch-all)".into(),
        ));
    }
    if targets.is_empty() {
        return Err(ApiError::BadRequest(
            "targets must contain at least one entry (use AllAgents for catch-all)".into(),
        ));
    }
    if allowlist.is_empty() {
        return Err(ApiError::BadRequest(
            "allowlist must contain at least one DestinationRule".into(),
        ));
    }
    for r in allowlist {
        if r.port_range.low == 0 || r.port_range.high < r.port_range.low {
            return Err(ApiError::BadRequest(format!(
                "invalid port_range: low={}, high={}",
                r.port_range.low, r.port_range.high
            )));
        }
    }
    Ok(())
}

/// The role ids a policy's `RoleId` subjects name.
fn subject_role_ids(subjects: &[PolicySubject]) -> Vec<ObjectId> {
    subjects
        .iter()
        .filter_map(|s| match s {
            PolicySubject::RoleId { role_id } => Some(*role_id),
            _ => None,
        })
        .collect()
}

/// POST /api/tenant/{tenant_id}/tunnel-policy — create a new policy.
/// `MANAGE_AGENTS`, decided before the body is read
/// ([`tunnel_policy_manager`]). A role subject names a role of this org, or
/// the body is a 400 (`require_org_roles`).
pub async fn create_tunnel_policy(
    State(state): State<NetworkState>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    body: Result<Json<TunnelPolicyCreateRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<TunnelPolicyResponse>), ApiError> {
    let tid = tunnel_policy_manager(&state, &tenant_id, &auth).await?;
    let Json(body) = body?;
    validate_policy_input(&body.name, &body.subjects, &body.targets, &body.allowlist)?;
    roomler_core::guards::require_org_roles(&state, tid, &subject_role_ids(&body.subjects), &[])
        .await?;

    let policy = state
        .tunnel_policies
        .create(
            tid,
            body.name,
            body.subjects,
            body.targets,
            body.allowlist,
            body.max_concurrent_flows,
            body.max_bytes_per_session,
        )
        .await?;
    Ok((StatusCode::CREATED, Json(policy.into())))
}

/// GET /api/tenant/{tenant_id}/tunnel-policy — paginated list of live
/// policies for the tenant. Soft-deleted rows are excluded. `MANAGE_AGENTS`
/// like every route here: the list is the org's whole ACL
/// ([`tunnel_policy_manager`]).
pub async fn list_tunnel_policies(
    State(state): State<NetworkState>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    Query(params): Query<PaginationParams>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let tid = tunnel_policy_manager(&state, &tenant_id, &auth).await?;
    let page = state.tunnel_policies.list_for_tenant(tid, &params).await?;
    let items: Vec<TunnelPolicyResponse> = page.items.into_iter().map(Into::into).collect();
    Ok(Json(serde_json::json!({
        "items": items,
        "total": page.total,
        "page": page.page,
        "per_page": page.per_page,
        "total_pages": page.total_pages,
    })))
}

/// GET /api/tenant/{tenant_id}/tunnel-policy/{policy_id} — fetch one.
/// `MANAGE_AGENTS`, decided before the id is looked up
/// ([`tunnel_policy_manager`]).
pub async fn get_tunnel_policy(
    State(state): State<NetworkState>,
    auth: AuthUser,
    Path((tenant_id, policy_id)): Path<(String, String)>,
) -> Result<Json<TunnelPolicyResponse>, ApiError> {
    let tid = tunnel_policy_manager(&state, &tenant_id, &auth).await?;
    let pid = ObjectId::parse_str(&policy_id)
        .map_err(|_| ApiError::BadRequest("Invalid policy_id".to_string()))?;
    // LIVE: a deleted policy is a 404 here exactly as it is absent from the
    // listing and from the gate's compile set (#1829).
    let policy = state.tunnel_policies.find_live_in_tenant(tid, pid).await?;
    Ok(Json(policy.into()))
}

/// PUT /api/tenant/{tenant_id}/tunnel-policy/{policy_id} — partial
/// update. Any field omitted from the body stays unchanged.
///
/// A deleted policy is a 404 (#1829): the lookup below is live, and the
/// write underneath it is live-scoped on its own, so neither a stale page nor
/// a caller that skips the read can edit a tombstone back into service.
///
/// `MANAGE_AGENTS`, decided before the id is looked up or the body read
/// ([`tunnel_policy_manager`]): editing a policy's subjects is granting.
pub async fn update_tunnel_policy(
    State(state): State<NetworkState>,
    auth: AuthUser,
    Path((tenant_id, policy_id)): Path<(String, String)>,
    body: Result<Json<TunnelPolicyUpdateRequest>, JsonRejection>,
) -> Result<Json<TunnelPolicyResponse>, ApiError> {
    let tid = tunnel_policy_manager(&state, &tenant_id, &auth).await?;
    // Read straight after the gate, before the id: a holder is answered a
    // body that does not parse as before, whatever the id (#4187).
    let Json(body) = body?;
    let pid = ObjectId::parse_str(&policy_id)
        .map_err(|_| ApiError::BadRequest("Invalid policy_id".to_string()))?;
    // Resolve the target LIVE before touching it — a removed policy is a 404
    // whatever the body says, like a bogus or foreign id.
    let stored = state.tunnel_policies.find_live_in_tenant(tid, pid).await?;
    // A role subject names a role of this org; one the stored policy already
    // names is accepted back (`require_org_roles`).
    if let Some(s) = &body.subjects {
        roomler_core::guards::require_org_roles(
            &state,
            tid,
            &subject_role_ids(s),
            &subject_role_ids(&stored.subjects),
        )
        .await?;
    }
    // Validate only the fields that ARE being updated.
    if let Some(n) = &body.name
        && n.trim().is_empty()
    {
        return Err(ApiError::BadRequest("name must not be empty".into()));
    }
    if let Some(s) = &body.subjects
        && s.is_empty()
    {
        return Err(ApiError::BadRequest(
            "subjects must contain at least one entry".into(),
        ));
    }
    if let Some(t) = &body.targets
        && t.is_empty()
    {
        return Err(ApiError::BadRequest(
            "targets must contain at least one entry".into(),
        ));
    }
    if let Some(a) = &body.allowlist {
        if a.is_empty() {
            return Err(ApiError::BadRequest(
                "allowlist must contain at least one DestinationRule".into(),
            ));
        }
        for r in a {
            if r.port_range.low == 0 || r.port_range.high < r.port_range.low {
                return Err(ApiError::BadRequest(format!(
                    "invalid port_range: low={}, high={}",
                    r.port_range.low, r.port_range.high
                )));
            }
        }
    }
    let changed = state
        .tunnel_policies
        .update(
            tid,
            pid,
            body.name,
            body.subjects,
            body.targets,
            body.allowlist,
            body.max_concurrent_flows,
            body.max_bytes_per_session,
        )
        .await?;
    if !changed {
        // The live-scoped write matched nothing: the policy was removed
        // between the lookup above and here.
        return Err(ApiError::NotFound("Tunnel policy not found".into()));
    }
    let policy = state.tunnel_policies.find_live_in_tenant(tid, pid).await?;
    Ok(Json(policy.into()))
}

/// DELETE /api/tenant/{tenant_id}/tunnel-policy/{policy_id} —
/// soft-delete. A new `TcpForwardRequest` or `UdpForwardRequest` that only
/// this policy admitted is denied from the next policy fetch on (every
/// request — there's no cache, see `list_active_for_tenant`). FR-163 P2 — for
/// a live flow that only this policy admitted, its pod's next re-check
/// (`rc.access_recheck_secs`) sends its exit, when the exit advertises
/// `tunnel-flow-end`, the frame that ends it ([`crate::flows`]); the delete
/// itself starts no pass.
/// `MANAGE_AGENTS`, decided before the id is looked up
/// ([`tunnel_policy_manager`]).
pub async fn delete_tunnel_policy(
    State(state): State<NetworkState>,
    auth: AuthUser,
    Path((tenant_id, policy_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let tid = tunnel_policy_manager(&state, &tenant_id, &auth).await?;
    let pid = ObjectId::parse_str(&policy_id)
        .map_err(|_| ApiError::BadRequest("Invalid policy_id".to_string()))?;
    let deleted = state.tunnel_policies.soft_delete(tid, pid).await?;
    if !deleted {
        return Err(ApiError::NotFound("Tunnel policy not found".into()));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// A policy subject as a tunnel-policy answer carries it (#3636): its id the
/// 24-hex string `docs/api.md` promises, never bson's `{"$oid": …}`, which
/// the web app printed as `[object Object]` and could not edit. The kinds and
/// the `id` key are the model's (`PolicySubject`), so what a page saves back
/// is what the request types read. Serialize only, built at the route: what
/// Mongo stores and what the forward gate compiles stay the model's.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PolicySubjectView {
    UserId {
        #[serde(rename = "id")]
        user_id: String,
    },
    RoleId {
        #[serde(rename = "id")]
        role_id: String,
    },
    TunnelClientId {
        #[serde(rename = "id")]
        tunnel_client_id: String,
    },
    AgentId {
        #[serde(rename = "id")]
        agent_id: String,
    },
    AllUsers,
}

/// No `_` arm and no `..`: a subject kind or field the model gains does not
/// compile until its answer is written here.
impl From<PolicySubject> for PolicySubjectView {
    fn from(subject: PolicySubject) -> Self {
        match subject {
            PolicySubject::UserId { user_id } => Self::UserId {
                user_id: user_id.to_hex(),
            },
            PolicySubject::RoleId { role_id } => Self::RoleId {
                role_id: role_id.to_hex(),
            },
            PolicySubject::TunnelClientId { tunnel_client_id } => Self::TunnelClientId {
                tunnel_client_id: tunnel_client_id.to_hex(),
            },
            PolicySubject::AgentId { agent_id } => Self::AgentId {
                agent_id: agent_id.to_hex(),
            },
            PolicySubject::AllUsers => Self::AllUsers,
        }
    }
}

/// A policy target as an answer carries it; see [`PolicySubjectView`].
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PolicyTargetView {
    AgentId {
        #[serde(rename = "id")]
        agent_id: String,
    },
    AllAgents,
}

impl From<PolicyTarget> for PolicyTargetView {
    fn from(target: PolicyTarget) -> Self {
        match target {
            PolicyTarget::AgentId { agent_id } => Self::AgentId {
                agent_id: agent_id.to_hex(),
            },
            PolicyTarget::AllAgents => Self::AllAgents,
        }
    }
}

#[cfg(test)]
mod tests {
    //! #3636 — what a tunnel-policy answer carries on the wire. Every id is
    //! the 24-hex string `docs/api.md` promises: the web app reads it as a
    //! string, names the subject by it, and sends it back when it saves.

    use super::*;
    use bson::DateTime;
    use roomler_ai_remote_control::models::{HostPattern, PortRange, ProtocolKind, TunnelPolicy};
    use serde_json::{Value, json};

    /// A stored policy that names every subject and target kind there is:
    /// a user, a role, a tunnel client and a device as subjects, the two
    /// catch-alls, and the device as a target. The four ids, in that order.
    fn every_kind() -> (TunnelPolicy, [ObjectId; 4]) {
        let ids = [
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
        ];
        let [user, role, client, device] = ids;
        let now = DateTime::now();
        let policy = TunnelPolicy {
            id: Some(ObjectId::new()),
            tenant_id: ObjectId::new(),
            name: "every kind".into(),
            subjects: vec![
                PolicySubject::UserId { user_id: user },
                PolicySubject::RoleId { role_id: role },
                PolicySubject::TunnelClientId {
                    tunnel_client_id: client,
                },
                PolicySubject::AgentId { agent_id: device },
                PolicySubject::AllUsers,
            ],
            targets: vec![
                PolicyTarget::AgentId { agent_id: device },
                PolicyTarget::AllAgents,
            ],
            allowlist: vec![DestinationRule {
                host_pattern: HostPattern::Cidr("192.0.2.1/32".into()),
                port_range: PortRange { low: 9, high: 9 },
                proto: ProtocolKind::Tcp,
            }],
            max_concurrent_flows: None,
            max_bytes_per_session: None,
            created_at: now,
            updated_at: now,
            deleted_at: None,
        };
        (policy, ids)
    }

    fn is_hex24(s: &str) -> bool {
        s.len() == 24 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// What is wrong with `entries` as the browser reads them, against
    /// `want`: `(kind, the id)`, `None` for a catch-all. An id must be the
    /// 24-hex string of the stored one; a catch-all is the single key `kind`;
    /// nothing is lost, added or reordered.
    fn wire_problems(
        what: &str,
        entries: &Value,
        want: &[(&str, Option<ObjectId>)],
    ) -> Vec<String> {
        let Some(got) = entries.as_array() else {
            return vec![format!("{what}: not an array: {entries}")];
        };
        let mut wrong = Vec::new();
        if got.len() != want.len() {
            wrong.push(format!(
                "{what}: {} entries, want {}: {entries}",
                got.len(),
                want.len()
            ));
        }
        for (i, (entry, (kind, id))) in got.iter().zip(want).enumerate() {
            let at = format!("{what}[{i}] ({kind})");
            if entry["kind"] != *kind {
                wrong.push(format!("{at}: the kind is {}", entry["kind"]));
            }
            let keys = entry.as_object().map_or(0, |o| o.len());
            match id {
                None if keys != 1 => wrong.push(format!(
                    "{at}: a catch-all is the single key `kind`: {entry}"
                )),
                None => {}
                Some(id) => match entry["id"].as_str() {
                    None => wrong.push(format!("{at}: the id is not a string: {entry}")),
                    Some(s) if !is_hex24(s) => {
                        wrong.push(format!("{at}: the id is not 24 lowercase hex: {s}"))
                    }
                    Some(s) if s != id.to_hex() => {
                        wrong.push(format!("{at}: the id {s} is not the stored {id}"))
                    }
                    Some(_) if keys != 2 => {
                        wrong.push(format!("{at}: `kind` and `id` only: {entry}"))
                    }
                    Some(_) => {}
                },
            }
        }
        wrong
    }

    /// The answer of every tunnel-policy route (create, list, get, update)
    /// is a `TunnelPolicyResponse`: its subject and target ids are hex
    /// strings, never bson's extended JSON `{"$oid": …}`, which the web app
    /// printed as `[object Object]` and could not edit.
    #[test]
    fn a_policy_answer_names_every_subject_and_target_id_as_a_hex_string() {
        let (policy, [user, role, client, device]) = every_kind();
        let answer = serde_json::to_value(TunnelPolicyResponse::from(policy)).expect("serialises");
        let mut wrong = wire_problems(
            "subjects",
            &answer["subjects"],
            &[
                ("user_id", Some(user)),
                ("role_id", Some(role)),
                ("tunnel_client_id", Some(client)),
                ("agent_id", Some(device)),
                ("all_users", None),
            ],
        );
        wrong.extend(wire_problems(
            "targets",
            &answer["targets"],
            &[("agent_id", Some(device)), ("all_agents", None)],
        ));
        let text = answer.to_string();
        if text.contains("$oid") {
            wrong.push(format!("the answer carries `$oid`: {text}"));
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Every subject kind, with the JSON an answer carries for it, written
    /// out: the kind strings are a compatibility surface the web app matches.
    fn every_subject() -> Vec<(PolicySubject, Value)> {
        let [user, role, client, device] = [(); 4].map(|()| ObjectId::new());
        vec![
            (
                PolicySubject::UserId { user_id: user },
                json!({ "kind": "user_id", "id": user.to_hex() }),
            ),
            (
                PolicySubject::RoleId { role_id: role },
                json!({ "kind": "role_id", "id": role.to_hex() }),
            ),
            (
                PolicySubject::TunnelClientId {
                    tunnel_client_id: client,
                },
                json!({ "kind": "tunnel_client_id", "id": client.to_hex() }),
            ),
            (
                PolicySubject::AgentId { agent_id: device },
                json!({ "kind": "agent_id", "id": device.to_hex() }),
            ),
            (PolicySubject::AllUsers, json!({ "kind": "all_users" })),
        ]
    }

    /// Every target kind, as [`every_subject`].
    fn every_target() -> Vec<(PolicyTarget, Value)> {
        let device = ObjectId::new();
        vec![
            (
                PolicyTarget::AgentId { agent_id: device },
                json!({ "kind": "agent_id", "id": device.to_hex() }),
            ),
            (PolicyTarget::AllAgents, json!({ "kind": "all_agents" })),
        ]
    }

    fn subject_answer(subject: &PolicySubject) -> Value {
        serde_json::to_value(PolicySubjectView::from(subject.clone())).expect("serialises")
    }

    fn target_answer(target: &PolicyTarget) -> Value {
        serde_json::to_value(PolicyTargetView::from(target.clone())).expect("serialises")
    }

    #[test]
    fn each_subject_and_target_kind_answers_its_kind_and_its_hex_id() {
        for (subject, want) in every_subject() {
            assert_eq!(subject_answer(&subject), want, "{subject:?}");
        }
        for (target, want) in every_target() {
            assert_eq!(target_answer(&target), want, "{target:?}");
        }
    }

    /// The view writes the model's own kind and keys, so a kind the model
    /// renamed or a key it moved cannot leave the answers behind.
    #[test]
    fn an_answer_names_the_kind_and_the_keys_the_model_writes() {
        fn keys(v: &Value) -> Vec<&String> {
            v.as_object().expect("an object").keys().collect()
        }
        for (subject, _) in every_subject() {
            let (answer, model) = (
                subject_answer(&subject),
                serde_json::to_value(&subject).unwrap(),
            );
            assert_eq!(answer["kind"], model["kind"], "{subject:?}");
            assert_eq!(keys(&answer), keys(&model), "{subject:?}");
        }
        for (target, _) in every_target() {
            let (answer, model) = (
                target_answer(&target),
                serde_json::to_value(&target).unwrap(),
            );
            assert_eq!(answer["kind"], model["kind"], "{target:?}");
            assert_eq!(keys(&answer), keys(&model), "{target:?}");
        }
    }

    /// What an answer carries reads back through the request types as the
    /// stored value it came from: the editor's save is a round trip.
    #[test]
    fn an_answer_reads_back_as_the_subject_or_target_it_came_from() {
        for (subject, _) in every_subject() {
            let back: PolicySubject = serde_json::from_value(subject_answer(&subject)).unwrap();
            assert_eq!(back, subject);
        }
        for (target, _) in every_target() {
            let back: PolicyTarget = serde_json::from_value(target_answer(&target)).unwrap();
            assert_eq!(back, target);
        }
    }
}
