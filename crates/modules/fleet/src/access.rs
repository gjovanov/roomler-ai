// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 — what every module's access ends share, and fleet's own end: a
//! person's Fleet RPC calls in flight end with their membership of the
//! device's org, or with their right to run commands on it, on every pod
//! (`docs/fr/FR-163-access-ends-with-membership.md`, P2).
//!
//! * **Shared**: the cause an end answers to ([`Cause`]), the pods that hold
//!   a socket of one of an org's devices ([`other_pods`], [`ask_other_pods`],
//!   [`recheck_asked`]), the line of an end ([`ended`]) and the queue of
//!   passes ([`crate::pass_queue::PassQueue`]). The remote module's session
//!   ends use them through its re-exports.
//! * **Who is decided**: every call parked on this pod's hub
//!   ([`crate::hub::Hub::exec_holders`]), for its person alone, by the gates
//!   a new call passes ([`crate::agent_exec::authorize`]): a member of the
//!   device's org holding `EXEC_DEVICE` ([`the_right`]; `ADMINISTRATOR` holds
//!   every bit), and on the device's exec allow-list ([`the_allow_list`]). A
//!   read that fails decides nothing, and the call stands until the next
//!   pass.
//! * **The end** ([`end_call`]): the caller is answered at once, with
//!   `no_permission` or `caller_not_allowed`, by whichever of the end and the
//!   device's answer takes the waiter ([`crate::hub::Hub::end_exec_for_access`]);
//!   then a command the device's SYSTEM service would run is withdrawn from
//!   its queue, and the device is told `rc:rpc.cancel`, which ends the
//!   command at any point before its result.
//! * **When**: a removal from the org ends the person's calls on this pod at
//!   once and asks every other pod that holds one of the org's devices
//!   ([`EXEC_ACCESS_RECHECK`]); a change of roles, of a role's permissions,
//!   or of a device's allow-list or owner queues one pass per org at a time
//!   on each pod (`org_roles_changed`, [`crate::membership`]); and every
//!   `rc.access_recheck_secs` each pod decides every call its hub holds
//!   ([`spawn_exec_recheck`]).
//!
//! `rc.device_access_ends` is the kill switch of these ends. Who a new call
//! admits does not depend on it.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_db::models::role::permissions;
use roomler_ai_remote_control::models::{ExecDenyReason, ExecPolicy};
use roomler_ai_services::dao::base::DaoError;
use tracing::{info, warn};

use crate::FleetState;
use crate::hub::ExecHolder;
use crate::pass_queue::{PASS_DELAY, PassQueue};

/// The `PodBus` class a pod asks another with: "decide again the Fleet RPC
/// calls you hold on this org's devices" (`tenant_id`, optionally narrowed to
/// one person, `user_id`, with the change's `cause`). Answered at once, with
/// the pass queued ([`wire_exec_recheck`]).
pub const EXEC_ACCESS_RECHECK: &str = "rc.exec_access_recheck";

/// The `alert` field of a line about a pod a change or a flow's end did not reach.
pub const ALERT_UNREACHED: &str = "rc_access_unreached";

/// What an access refusal or end answers to: the `cause` field of its line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cause {
    /// The person is not a member of the device's org.
    MemberRemoved,
    /// The person is a member without the right: the permission, or a place
    /// on the device's allow-list.
    RightRemoved,
    /// A pod's periodic re-check found it not admitted.
    Recheck,
}

impl Cause {
    pub fn as_str(self) -> &'static str {
        match self {
            Cause::MemberRemoved => "member_removed",
            Cause::RightRemoved => "right_removed",
            Cause::Recheck => "recheck",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "member_removed" => Some(Cause::MemberRemoved),
            "right_removed" => Some(Cause::RightRemoved),
            "recheck" => Some(Cause::Recheck),
            _ => None,
        }
    }
}

/// What an end ended: the field its line names it by.
#[derive(Debug, Clone, Copy)]
pub enum Ended<'a> {
    /// A remote-control session (`session`).
    Session(ObjectId),
    /// A Fleet RPC call in flight (`exec_request`), by its request id.
    ExecRequest(&'a str),
    /// FR-163 P2 — a roomler SSH grant (`ssh_grant`), by its id: the device
    /// was told to end the sessions it admitted.
    SshGrant(&'a str),
    /// FR-163 P2 — one flow of a tunnel forward: its session (`session`), its
    /// id there (`flow`), its protocol (`proto`) and what it dialed (`dst`,
    /// `host:port`). The flow's exit, or its device origin, was told to end
    /// it.
    Flow {
        session: ObjectId,
        flow: u32,
        proto: &'a str,
        dst: &'a str,
    },
}

/// The INFO line of an end, `rc access ended`: the person (`user`), the
/// device (`agent`), what ended, the change it answers to (`cause`) and the
/// decision's words (`why`).
pub fn ended(user: ObjectId, agent: ObjectId, what: Ended<'_>, cause: Cause, why: &str) {
    match what {
        Ended::Session(session) => info!(
            %user, %agent, session = %session.to_hex(), cause = cause.as_str(), %why,
            "rc access ended"
        ),
        Ended::ExecRequest(request) => info!(
            %user, %agent, exec_request = %request, cause = cause.as_str(), %why,
            "rc access ended"
        ),
        Ended::SshGrant(grant) => info!(
            %user, %agent, ssh_grant = %grant, cause = cause.as_str(), %why,
            "rc access ended"
        ),
        Ended::Flow {
            session,
            flow,
            proto,
            dst,
        } => info!(
            %user, %agent, session = %session.to_hex(), flow, proto, dst,
            cause = cause.as_str(), %why, "rc access ended"
        ),
    }
}

/// The pods other than this one that hold the socket of one of `tenant`'s
/// devices: the ones whose hub may hold a session or a call on them. Read
/// from the devices' presence records, for the ids of the org's live devices
/// (read alone, with a projection). Empty without Redis (one pod).
pub async fn other_pods(state: &FleetState, tenant: ObjectId) -> Vec<String> {
    let Some(redis) = state.redis_pubsub.as_ref() else {
        return Vec::new();
    };
    let ids = match state.agents.live_ids_for_tenant(tenant).await {
        Ok(ids) => ids,
        Err(e) => {
            warn!(%tenant, %e, alert = ALERT_UNREACHED,
                "rc access: the org's devices could not be read; the other pods' re-checks end what the change does not admit");
            return Vec::new();
        }
    };
    let hexes: Vec<String> = ids.iter().map(|id| id.to_hex()).collect();
    let records = match redis.agent_presence_get_many(&hexes).await {
        Ok(records) => records,
        Err(e) => {
            warn!(%tenant, %e, alert = ALERT_UNREACHED,
                "rc access: the devices' presence could not be read; the other pods' re-checks end what the change does not admit");
            return Vec::new();
        }
    };
    let me = state.pod.pod_id.as_str();
    let pods: HashSet<String> = records
        .into_iter()
        .flatten()
        .filter_map(|raw| roomler_core::cluster::directory::OwnerRecord::parse(&raw))
        .map(|r| r.pod_id)
        .filter(|pod| !pod.is_empty() && pod != me)
        .collect();
    let mut pods: Vec<String> = pods.into_iter().collect();
    pods.sort();
    pods
}

/// Ask every other pod that holds one of `tenant`'s devices, on the `PodBus`
/// class `class`, to decide again what it holds there for the change: each
/// answers at once and queues its pass. A pod that does not answer is logged,
/// and its own re-check is the floor.
pub async fn ask_other_pods(
    state: &FleetState,
    class: &'static str,
    tenant: ObjectId,
    user: Option<ObjectId>,
    cause: Cause,
) {
    let Some(bus) = state.cluster_bus.clone() else {
        return;
    };
    let body = serde_json::json!({
        "tenant_id": tenant.to_hex(),
        "user_id": user.map(|u| u.to_hex()),
        "cause": cause.as_str(),
    });
    for pod in other_pods(state, tenant).await {
        if let Err(e) = bus.request(&pod, class, body.clone()).await {
            warn!(
                %tenant, user = ?user.map(|u| u.to_hex()), %pod, %e, class,
                cause = cause.as_str(), alert = ALERT_UNREACHED,
                "rc access: a pod holding a device of the org did not answer; its own re-check ends what the change does not admit"
            );
        }
    }
}

/// What a pod's request ([`ask_other_pods`]) asks for: the org, the person
/// when it names one, and the cause.
pub fn recheck_asked(
    body: &serde_json::Value,
) -> Result<(ObjectId, Option<ObjectId>, Cause), String> {
    let oid = |key: &str| {
        body.get(key)
            .and_then(|v| v.as_str())
            .and_then(|s| ObjectId::parse_str(s).ok())
    };
    let tenant = oid("tenant_id").ok_or_else(|| "bad tenant_id".to_string())?;
    let cause = body
        .get("cause")
        .and_then(|v| v.as_str())
        .and_then(Cause::parse)
        .ok_or_else(|| "bad cause".to_string())?;
    Ok((tenant, oid("user_id"), cause))
}

/// What the person's part of a Fleet RPC decision answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecDecision {
    /// Admitted.
    Keep,
    /// Refused: the reason the caller is answered, and the line's `why`.
    End(ExecDenyReason, &'static str),
    /// A read failed, so this decided nothing: a call in flight stands until
    /// the next pass, and a new call is refused with the reason.
    Unknown(ExecDenyReason, String),
}

/// Gate 2, the person's right, from the membership read
/// (`TenantDao::get_member_permissions`): `EXEC_DEVICE` in the device's org,
/// which `ADMINISTRATOR` holds too. Not a member is a refusal; a read that
/// fails is no answer. Pure: the unit cells hand it any answer.
pub fn the_right(member: &Result<u64, DaoError>) -> ExecDecision {
    match member {
        Ok(perms) if permissions::has(*perms, permissions::EXEC_DEVICE) => ExecDecision::Keep,
        Ok(_) => ExecDecision::End(
            ExecDenyReason::NoPermission,
            "does not hold EXEC_DEVICE in the device's organization",
        ),
        Err(DaoError::NotAMember) => ExecDecision::End(
            ExecDenyReason::NoPermission,
            "not a member of the device's organization",
        ),
        Err(e) => ExecDecision::Unknown(
            ExecDenyReason::NoPermission,
            format!("the membership could not be read: {e}"),
        ),
    }
}

/// Whether gate 3's allow-list needs the person's roles: it names roles, and
/// the users it names, if any, include the person.
pub fn wants_roles(policy: &ExecPolicy, user: ObjectId) -> bool {
    !policy.allowed_role_ids.is_empty()
        && (policy.allowed_user_ids.is_empty() || policy.allowed_user_ids.contains(&user))
}

/// Gate 3's allow-list, for the person: when it names users, the person is
/// one of them, and when it names roles, the person holds one of them in the
/// device's org now. `roles` is the read of the person's live roles there
/// (`TenantDao::member_live_role_ids`), made when [`wants_roles`] says so. A
/// read that fails is no answer. Pure: the unit cells hand it any answer.
pub fn the_allow_list(
    policy: &ExecPolicy,
    user: ObjectId,
    roles: Option<&Result<Vec<ObjectId>, DaoError>>,
) -> ExecDecision {
    if !policy.allowed_user_ids.is_empty() && !policy.allowed_user_ids.contains(&user) {
        return ExecDecision::End(
            ExecDenyReason::CallerNotAllowed,
            "not on the device's exec allow-list",
        );
    }
    if policy.allowed_role_ids.is_empty() {
        return ExecDecision::Keep;
    }
    match roles {
        Some(Ok(roles)) if roles.iter().any(|r| policy.allowed_role_ids.contains(r)) => {
            ExecDecision::Keep
        }
        Some(Ok(_)) => ExecDecision::End(
            ExecDenyReason::CallerNotAllowed,
            "holds no role the device's exec allow-list names",
        ),
        Some(Err(e)) => ExecDecision::Unknown(
            ExecDenyReason::CallerNotAllowed,
            format!("the member's roles could not be read: {e}"),
        ),
        None => ExecDecision::Unknown(
            ExecDenyReason::CallerNotAllowed,
            "the member's roles were not read".to_string(),
        ),
    }
}

/// The person's decision for one call, read from the database: their right
/// in the device's org, then the device's exec allow-list as its row holds it
/// now. Every read goes to the primary, whatever the connection string
/// prefers. The org's switch, the device's mode, its shells and the origin
/// device are not decided again.
async fn decision_for(state: &FleetState, h: &ExecHolder) -> ExecDecision {
    let member = state
        .tenants
        .get_member_permissions_on_the_primary(h.tenant_id, h.user_id)
        .await;
    let right = the_right(&member);
    if right != ExecDecision::Keep {
        return right;
    }
    let policy = match state
        .agents
        .find_live_in_tenant_on_the_primary(h.tenant_id, h.agent_id)
        .await
    {
        Ok(agent) => agent.exec_policy,
        Err(e) => {
            return ExecDecision::Unknown(
                ExecDenyReason::CallerNotAllowed,
                format!("the device could not be read: {e}"),
            );
        }
    };
    let roles = if wants_roles(&policy, h.user_id) {
        Some(
            state
                .tenants
                .member_live_role_ids_on_the_primary(h.tenant_id, h.user_id)
                .await,
        )
    } else {
        None
    };
    the_allow_list(&policy, h.user_id, roles.as_ref())
}

/// End `h`'s call, which its person's decision refuses with `reason`, when
/// this pod's hub holds its waiter for that person on that device.
/// Whichever of this end and the device's answer takes the waiter acts, and
/// only it ([`crate::hub::Hub::end_exec_for_access`]): the caller is answered
/// at once. Then, as the cancel route does, a command the device's SYSTEM
/// service would run is withdrawn from its queue, so a claim after this
/// cannot start it, and the device is told `rc:rpc.cancel`. `true` when it
/// ended here.
async fn end_call(state: &FleetState, h: &ExecHolder, reason: ExecDenyReason) -> bool {
    if !state.rc_hub.end_exec_for_access(h, reason) {
        return false;
    }
    if h.via_service
        && let Err(e) = state.exec_pending.cancel(&h.request_id, h.tenant_id).await
    {
        warn!(agent = %h.agent_id, exec_request = %h.request_id, %e,
            "rc access: the command could not be withdrawn from the device's SYSTEM service queue");
    }
    if let Err(e) = state
        .rc_hub
        .cancel_exec(h.agent_id, h.tenant_id, h.request_id.clone())
    {
        warn!(agent = %h.agent_id, exec_request = %h.request_id, %e,
            "rc access: the device could not be told to cancel the command");
    }
    true
}

/// One pass over the Fleet RPC calls this pod's hub holds: those on
/// `tenant`'s devices when it is `Some`, and only `user`'s when that is. Each
/// is decided for its person from the database ([`decision_for`]). A refusal
/// ends it here ([`end_call`]); a read that fails decides nothing, and the
/// call stands until the next pass. Returns how many ended.
pub async fn recheck_exec_here(
    state: &FleetState,
    tenant: Option<ObjectId>,
    user: Option<ObjectId>,
    cause: Cause,
) -> usize {
    let mut ended_here = 0;
    for h in state.rc_hub.exec_holders(tenant) {
        if user.is_some_and(|u| u != h.user_id) {
            continue;
        }
        match decision_for(state, &h).await {
            ExecDecision::Keep => {}
            ExecDecision::End(reason, why) => {
                if end_call(state, &h, reason).await {
                    ended(
                        h.user_id,
                        h.agent_id,
                        Ended::ExecRequest(&h.request_id),
                        cause,
                        why,
                    );
                    ended_here += 1;
                }
            }
            ExecDecision::Unknown(_, why) => warn!(
                user = %h.user_id, agent = %h.agent_id, exec_request = %h.request_id,
                cause = cause.as_str(), %why,
                "rc access: the decision could not be read; the call stands until the next re-check"
            ),
        }
    }
    ended_here
}

/// A removal from the org: the person's calls on the org's devices end, on
/// this pod at once and on the other pods they are asked to. Never fails:
/// what a pod could not end is its re-check's.
pub(crate) async fn member_removed(state: &FleetState, tenant: ObjectId, user: ObjectId) {
    if !state.settings.rc.device_access_ends {
        return;
    }
    recheck_exec_here(state, Some(tenant), Some(user), Cause::MemberRemoved).await;
    let state = state.clone();
    tokio::spawn(async move {
        ask_other_pods(
            &state,
            EXEC_ACCESS_RECHECK,
            tenant,
            Some(user),
            Cause::MemberRemoved,
        )
        .await;
    });
}

/// A change of roles or rights in the org, or of a device's exec allow-list:
/// every call on its devices is decided again, on this pod, then on every
/// other pod that holds one of its devices. Scheduled, never inline, one pass
/// per org at a time on this pod (`FleetState::exec_org_passes`,
/// [`PassQueue`]): every change is followed by a pass that started after it.
pub(crate) fn roles_changed(state: &FleetState, tenant: ObjectId) {
    if !state.settings.rc.device_access_ends {
        return;
    }
    let passes = state.exec_org_passes.clone();
    let state = state.clone();
    passes.request(tenant, move |tenant| {
        let state = state.clone();
        async move {
            recheck_exec_here(&state, Some(tenant), None, Cause::RightRemoved).await;
            ask_other_pods(
                &state,
                EXEC_ACCESS_RECHECK,
                tenant,
                None,
                Cause::RightRemoved,
            )
            .await;
        }
    });
}

/// Answer [`EXEC_ACCESS_RECHECK`] on this pod's bus. Called once, at the
/// module's init. A request is answered at once and its pass queued: one
/// pass per org, person and cause at a time on this pod, [`PASS_DELAY`]
/// after the request ([`PassQueue`]). The pass decides this pod's calls
/// alone, so two pods never ask each other back.
pub(crate) fn wire_exec_recheck(state: &FleetState) {
    let Some(bus) = state.cluster_bus.clone() else {
        return;
    };
    let state = state.clone();
    let asked: PassQueue<(ObjectId, Option<ObjectId>, Cause)> = PassQueue::new(PASS_DELAY);
    bus.register(EXEC_ACCESS_RECHECK, move |body| {
        let state = state.clone();
        let asked = asked.clone();
        Box::pin(async move {
            // FR-163's test seam: the message is dropped here, as one that
            // never arrived, so only this pod's own re-check can end the call.
            if state.settings.rc.access_bus_drop {
                return Err("dropped".to_string());
            }
            let (tenant, user, cause) = recheck_asked(&body)?;
            if !state.settings.rc.device_access_ends {
                return Ok(serde_json::json!({ "queued": false }));
            }
            asked.request((tenant, user, cause), move |(tenant, user, cause)| {
                let state = state.clone();
                async move {
                    recheck_exec_here(&state, Some(tenant), user, cause).await;
                    state
                        .exec_access_passes
                        .asked
                        .fetch_add(1, Ordering::SeqCst);
                }
            });
            Ok(serde_json::json!({ "queued": true }))
        })
    });
}

/// FR-163 — this pod's re-check of its calls: every `rc.access_recheck_secs`
/// (at least 1 s), every call its hub holds is decided again from the
/// database. Not spawned while `rc.device_access_ends` is off.
pub(crate) fn spawn_exec_recheck(state: &FleetState) {
    if !state.settings.rc.device_access_ends {
        return;
    }
    let every = Duration::from_secs(state.settings.rc.access_recheck_secs.max(1));
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            recheck_exec_here(&state, None, None, Cause::Recheck).await;
            state
                .exec_access_passes
                .recheck
                .fetch_add(1, Ordering::SeqCst);
        }
    });
}

/// FR-163 — the exec passes this pod has finished, by kind, each counted as
/// it ends, and the callers it parked again on a command its device's SYSTEM
/// service claimed, each counted once parked. The integration tests' counting
/// seam: a cell asserts after a whole pass, or once a caller is parked again,
/// rather than after a fixed wait. Nothing reads it in production.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct ExecAccessPasses {
    /// This pod's re-checks ([`spawn_exec_recheck`]).
    pub recheck: AtomicU64,
    /// The passes another pod's message asked for ([`wire_exec_recheck`]).
    pub asked: AtomicU64,
    /// The callers parked again on a row the service claimed
    /// ([`crate::exec_service::await_service_result`]).
    pub parked_again: AtomicU64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cause_reads_back_as_it_is_written() {
        for cause in [Cause::MemberRemoved, Cause::RightRemoved, Cause::Recheck] {
            assert_eq!(Cause::parse(cause.as_str()), Some(cause));
        }
        assert_eq!(Cause::parse("ssh"), None);
    }

    fn failed<T>() -> Result<T, DaoError> {
        Err(DaoError::Validation("read failed".into()))
    }

    /// The person's right decides three ways: kept, ended, or nothing decided
    /// when the membership could not be read.
    #[test]
    fn the_right_keeps_ends_or_decides_nothing() {
        for perms in [
            permissions::EXEC_DEVICE,
            permissions::EXEC_DEVICE | permissions::REMOTE_CONTROL,
            permissions::ADMINISTRATOR,
        ] {
            assert_eq!(the_right(&Ok(perms)), ExecDecision::Keep, "{perms:#x}");
        }
        for perms in [
            0,
            permissions::REMOTE_CONTROL | permissions::VIEW_EXEC_AUDIT,
        ] {
            assert!(
                matches!(
                    the_right(&Ok(perms)),
                    ExecDecision::End(ExecDenyReason::NoPermission, _)
                ),
                "{perms:#x}"
            );
        }
        assert!(matches!(
            the_right(&Err(DaoError::NotAMember)),
            ExecDecision::End(ExecDenyReason::NoPermission, _)
        ));
        assert!(matches!(
            the_right(&failed()),
            ExecDecision::Unknown(ExecDenyReason::NoPermission, _)
        ));
    }

    fn listing(users: &[ObjectId], roles: &[ObjectId]) -> ExecPolicy {
        ExecPolicy {
            allowed_user_ids: users.to_vec(),
            allowed_role_ids: roles.to_vec(),
            ..Default::default()
        }
    }

    /// The device's exec allow-list decides three ways, as a new call's gate
    /// 3 does: both lists must admit the person when both name someone.
    #[test]
    fn the_allow_list_keeps_ends_or_decides_nothing() {
        let (me, other) = (ObjectId::new(), ObjectId::new());
        let (role, other_role) = (ObjectId::new(), ObjectId::new());
        let not_allowed =
            |d: ExecDecision| matches!(d, ExecDecision::End(ExecDenyReason::CallerNotAllowed, _));

        let open = listing(&[], &[]);
        assert!(!wants_roles(&open, me));
        assert_eq!(the_allow_list(&open, me, None), ExecDecision::Keep);

        let users = listing(&[me], &[]);
        assert!(!wants_roles(&users, me));
        assert_eq!(the_allow_list(&users, me, None), ExecDecision::Keep);
        assert!(not_allowed(the_allow_list(&users, other, None)));

        let roles = listing(&[], &[role]);
        assert!(wants_roles(&roles, me));
        assert_eq!(
            the_allow_list(&roles, me, Some(&Ok(vec![other_role, role]))),
            ExecDecision::Keep
        );
        assert!(not_allowed(the_allow_list(
            &roles,
            me,
            Some(&Ok(vec![other_role]))
        )));
        assert!(not_allowed(the_allow_list(&roles, me, Some(&Ok(vec![])))));
        assert!(matches!(
            the_allow_list(&roles, me, Some(&failed())),
            ExecDecision::Unknown(ExecDenyReason::CallerNotAllowed, _)
        ));

        let both = listing(&[me], &[role]);
        assert!(wants_roles(&both, me));
        assert!(
            !wants_roles(&both, other),
            "no roles read for an unlisted person"
        );
        assert_eq!(
            the_allow_list(&both, me, Some(&Ok(vec![role]))),
            ExecDecision::Keep
        );
        assert!(not_allowed(the_allow_list(&both, me, Some(&Ok(vec![])))));
        assert!(not_allowed(the_allow_list(&both, other, None)));
    }

    #[test]
    fn a_pods_request_reads_back_as_it_is_asked() {
        let (tenant, user) = (ObjectId::new(), ObjectId::new());
        let body = serde_json::json!({
            "tenant_id": tenant.to_hex(),
            "user_id": user.to_hex(),
            "cause": Cause::MemberRemoved.as_str(),
        });
        assert_eq!(
            recheck_asked(&body),
            Ok((tenant, Some(user), Cause::MemberRemoved))
        );
        let body = serde_json::json!({
            "tenant_id": tenant.to_hex(),
            "user_id": null,
            "cause": Cause::RightRemoved.as_str(),
        });
        assert_eq!(
            recheck_asked(&body),
            Ok((tenant, None, Cause::RightRemoved))
        );
        assert!(recheck_asked(&serde_json::json!({ "cause": "recheck" })).is_err());
        let body = serde_json::json!({ "tenant_id": tenant.to_hex(), "cause": "ssh" });
        assert!(recheck_asked(&body).is_err());
    }
}
