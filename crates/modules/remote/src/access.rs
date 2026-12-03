// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 — a person's remote-control access ends with their membership of
//! the device's org, or with their right to control the device, on every pod
//! (`docs/fr/FR-163-access-ends-with-membership.md`).
//!
//! * **Who is admitted** is decided where every session is admitted: a new
//!   request ([`crate::controller::resolve_session_authz`]) and a resume, the
//!   device's claim and the viewer's rejoin ([`crate::controller::resume_gate`]).
//!   Owning a device admits its owner only while the owner is a member of the
//!   device's org ([`owner_admitted`]). That rule has no switch.
//! * **A change** ends what it does not admit. The membership hooks
//!   ([`AccessHooks`]): a removal from the org ends the person's sessions there;
//!   a change of who holds which role, of a role's permissions, or of a
//!   device's allow-list or owner (`org_roles_changed`) has every session on
//!   the org's devices decided again, in one pass per org at a time on each
//!   pod, [`PASS_DELAY`] after the change ([`PassQueue`]). Each pod decides the
//!   sessions its own hub holds ([`recheck_here`]), and asks every other pod
//!   that holds a socket of one of the org's devices to do the same
//!   ([`ACCESS_RECHECK`]), which answers at once and queues its pass. A pod that
//!   does not answer is logged (`alert = rc_access_unreached`) and never fails
//!   the change.
//! * **Each pod's re-check** ([`spawn_recheck`]): every `rc.access_recheck_secs`
//!   (60 s by default) every session its hub holds is decided again from the
//!   database, so a session ends even when the message about a change never
//!   reached its pod.
//! * **The lines**: every refusal and every end writes one INFO line,
//!   `rc access refused` or `rc access ended`, with the person (`user`), the
//!   device (`agent`), the session when there is one, and the `cause`
//!   ([`Cause`]).
//!
//! `rc.access_ends` is the kill switch of the ends (the hooks and the
//! re-check). The admission rule does not depend on it.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bson::oid::ObjectId;
use roomler_ai_mod_fleet::hub::AccessHolder;
use roomler_ai_remote_control::models::ConsentMode;
use roomler_ai_services::dao::base::DaoError;
use roomler_core::MembershipLifecycle;
use tracing::{info, warn};

use crate::RemoteState;
use crate::controller::{ResumeGate, access_decision};
use crate::pass_queue::{PASS_DELAY, PassQueue};

/// The `PodBus` class a pod asks another with: "decide again the sessions you
/// hold on this org's devices" (`tenant_id`, optionally narrowed to one
/// controller, `user_id`, with the change's `cause`). Answered at once, with
/// the pass queued ([`wire_recheck`]).
pub(crate) const ACCESS_RECHECK: &str = "rc.access_recheck";

/// The `alert` field of the line about a pod a change could not reach.
const ALERT_UNREACHED: &str = "rc_access_unreached";

/// What an access refusal or end answers to: the `cause` field of its line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cause {
    /// The person is not a member of the device's org.
    MemberRemoved,
    /// The person is a member without the right to control the device: the
    /// permission, or a place on the device's allow-list.
    RightRemoved,
    /// A pod's periodic re-check found the session not admitted.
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

    fn parse(s: &str) -> Option<Self> {
        match s {
            "member_removed" => Some(Cause::MemberRemoved),
            "right_removed" => Some(Cause::RightRemoved),
            "recheck" => Some(Cause::Recheck),
            _ => None,
        }
    }
}

/// FR-163 — owning the device admits its owner only while the owner is a
/// member of the device's org. `member` is the membership read: `Ok` for a
/// member, whatever the mask. Pure: the unit cells hand it any answer.
pub(crate) fn owner_admitted<T>(is_owner: bool, member: &Result<T, DaoError>) -> bool {
    is_owner && member.is_ok()
}

/// FR-163 — the consent mode a session request runs under, given the read of
/// whether the device's owner is a member of the device's org. A mode that
/// asks the owner (`email`, `push`, and `prompt_then_email`'s email) asks
/// them only while they are a member: a read that answers "not a member"
/// sends the request to the device's on-host prompt, as `prompt` does. A read
/// that fails decides nothing, and the mode stands: the consumer and the link
/// read the membership again before they send or count anything. Pure: the
/// unit cells hand it any answer.
pub(crate) fn consent_route(
    mode: ConsentMode,
    owner_is_member: &Result<bool, DaoError>,
) -> ConsentMode {
    match mode {
        ConsentMode::Email | ConsentMode::Push | ConsentMode::PromptThenEmail
            if matches!(owner_is_member, Ok(false)) =>
        {
            ConsentMode::Prompt
        }
        mode => mode,
    }
}

/// Does `mode` ask the device's owner? Only then is the owner's membership
/// read for a request.
pub(crate) fn asks_owner(mode: ConsentMode) -> bool {
    matches!(
        mode,
        ConsentMode::Email | ConsentMode::Push | ConsentMode::PromptThenEmail
    )
}

/// FR-163 — [`consent_route`] for one session request on `agent_id`: the
/// owner's membership of `tenant_id` is read only when `mode` asks the owner.
/// A read that fails leaves `mode` as it is, with one WARN line.
pub(crate) async fn consent_mode_for(
    state: &RemoteState,
    tenant_id: ObjectId,
    agent_id: ObjectId,
    owner: ObjectId,
    mode: ConsentMode,
) -> ConsentMode {
    if !asks_owner(mode) {
        return mode;
    }
    let member = state.tenants.is_member(tenant_id, owner).await;
    match &member {
        Ok(true) => {}
        Ok(false) => info!(agent = %agent_id, %owner, ?mode,
            "rc consent: the device's owner is not a member of its organization; the device's prompt asks"),
        Err(e) => warn!(agent = %agent_id, %owner, %e, ?mode,
            "rc consent: the owner's membership could not be read; the device's mode stands"),
    }
    consent_route(mode, &member)
}

/// The INFO line of a refusal: a request (no session yet), or a resume (the
/// session it would have resumed).
pub(crate) fn refused(
    user: ObjectId,
    agent: ObjectId,
    session: Option<ObjectId>,
    cause: Cause,
    why: &str,
) {
    match session {
        Some(session) => info!(
            %user, %agent, session = %session.to_hex(), cause = cause.as_str(), %why,
            "rc access refused"
        ),
        None => info!(%user, %agent, cause = cause.as_str(), %why, "rc access refused"),
    }
}

/// The INFO line of an end.
fn ended(h: &AccessHolder, cause: Cause, why: &str) {
    info!(
        user = %h.controller_user_id, agent = %h.agent_id, session = %h.session_id.to_hex(),
        cause = cause.as_str(), %why,
        "rc access ended"
    );
}

/// One pass over the sessions this pod's hub holds: those on `tenant`'s
/// devices when it is `Some`, and only `user`'s when that is. Each is decided
/// from the database ([`access_decision`], the decision a resume runs). A
/// refusal ends it here; a read that fails decides nothing, and the session
/// stands until the next pass. Returns how many ended.
pub(crate) async fn recheck_here(
    state: &RemoteState,
    tenant: Option<ObjectId>,
    user: Option<ObjectId>,
    cause: Cause,
) -> usize {
    let hub = &state.fleet.rc_hub;
    let mut ended_here = 0;
    for h in hub.access_holders(tenant) {
        if user.is_some_and(|u| u != h.controller_user_id) {
            continue;
        }
        match access_decision(state, h.controller_user_id, h.tenant_id, h.agent_id).await {
            ResumeGate::Allow { .. } => {}
            ResumeGate::Deny(why, _) => {
                if hub.end_for_access(&h) {
                    ended(&h, cause, &why);
                    ended_here += 1;
                }
            }
            ResumeGate::Unknown(why) => warn!(
                user = %h.controller_user_id, agent = %h.agent_id,
                session = %h.session_id.to_hex(), cause = cause.as_str(), %why,
                "rc access: the decision could not be read; the session stands until the next re-check"
            ),
        }
    }
    ended_here
}

/// The pods other than this one that hold the socket of one of `tenant`'s
/// devices: the ones whose hub may hold a session on them. Read from the
/// devices' presence records, for the ids of the org's live devices (read
/// alone, with a projection). Empty without Redis (one pod).
async fn other_pods(state: &RemoteState, tenant: ObjectId) -> Vec<String> {
    let Some(redis) = state.redis_pubsub.as_ref() else {
        return Vec::new();
    };
    let ids = match state.fleet.agents.live_ids_for_tenant(tenant).await {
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

/// Ask every other pod that holds one of `tenant`'s devices to run
/// [`recheck_here`] for the change: each answers at once and queues the pass
/// ([`wire_recheck`]). A pod that does not answer is logged, and its own
/// re-check is the floor.
async fn ask_other_pods(
    state: &RemoteState,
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
        if let Err(e) = bus.request(&pod, ACCESS_RECHECK, body.clone()).await {
            warn!(
                %tenant, user = ?user.map(|u| u.to_hex()), %pod, %e,
                cause = cause.as_str(), alert = ALERT_UNREACHED,
                "rc access: a pod holding a device of the org did not answer; its own re-check ends what the change does not admit"
            );
        }
    }
}

/// Answer [`ACCESS_RECHECK`] on this pod's bus. Called once, at the module's
/// init. A request is answered at once and its pass queued: one pass per
/// org, person and cause at a time on this pod, [`PASS_DELAY`] after the
/// request ([`PassQueue`]). The pass decides this pod's sessions alone, so
/// two pods never ask each other back.
pub(crate) fn wire_recheck(state: &RemoteState) {
    let Some(bus) = state.cluster_bus.clone() else {
        return;
    };
    let state = state.clone();
    let asked: PassQueue<(ObjectId, Option<ObjectId>, Cause)> = PassQueue::new(PASS_DELAY);
    bus.register(ACCESS_RECHECK, move |body| {
        let state = state.clone();
        let asked = asked.clone();
        Box::pin(async move {
            // FR-163's test seam: the message is dropped here, as one that
            // never arrived, so only this pod's own re-check can end it.
            if state.settings.rc.access_bus_drop {
                return Err("dropped".to_string());
            }
            let oid = |key: &str| {
                body.get(key)
                    .and_then(|v| v.as_str())
                    .and_then(|s| ObjectId::parse_str(s).ok())
            };
            let tenant = oid("tenant_id").ok_or_else(|| "bad tenant_id".to_string())?;
            let user = oid("user_id");
            let cause = body
                .get("cause")
                .and_then(|v| v.as_str())
                .and_then(Cause::parse)
                .ok_or_else(|| "bad cause".to_string())?;
            if !state.settings.rc.access_ends {
                return Ok(serde_json::json!({ "queued": false }));
            }
            asked.request((tenant, user, cause), move |(tenant, user, cause)| {
                let state = state.clone();
                async move {
                    recheck_here(&state, Some(tenant), user, cause).await;
                    state.access_passes.asked.fetch_add(1, Ordering::SeqCst);
                }
            });
            Ok(serde_json::json!({ "queued": true }))
        })
    });
}

/// FR-163 — this pod's re-check: every `rc.access_recheck_secs` (at least
/// 1 s), every session its hub holds is decided again from the database.
/// Not spawned while `rc.access_ends` is off.
pub(crate) fn spawn_recheck(state: &RemoteState) {
    if !state.settings.rc.access_ends {
        return;
    }
    let every = Duration::from_secs(state.settings.rc.access_recheck_secs.max(1));
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            recheck_here(&state, None, None, Cause::Recheck).await;
            state.access_passes.recheck.fetch_add(1, Ordering::SeqCst);
        }
    });
}

/// FR-163 — the passes this pod has finished, by kind, each counted as it
/// ends. The integration tests' counting seam: a cell asserts after a whole
/// pass rather than after a fixed wait. Nothing reads it in production.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct AccessPasses {
    /// This pod's re-checks ([`spawn_recheck`]).
    pub recheck: AtomicU64,
    /// The passes another pod's message asked for ([`wire_recheck`]).
    pub asked: AtomicU64,
}

/// The remote module's [`MembershipLifecycle`], registered by
/// `Module::hooks`.
pub struct AccessHooks {
    state: RemoteState,
    /// The passes a change of roles or rights asks for: one per org at a time
    /// on this pod, [`PASS_DELAY`] after the change ([`PassQueue`]). A burst of
    /// changes to one org costs at most two passes here: those that land
    /// during the wait join the pass, and those that land during it cost
    /// exactly one more. A pass of this queue and one another pod asked for
    /// ([`wire_recheck`]) may run at once for one org on one pod: each ends a
    /// session at most once, since the hub's end is idempotent
    /// (`Hub::end_for_access` removes the session only while it is there).
    passes: PassQueue<ObjectId>,
}

impl AccessHooks {
    pub fn new(state: RemoteState) -> Self {
        Self {
            state,
            passes: PassQueue::new(PASS_DELAY),
        }
    }
}

/// The hooks the remote module registers ([`AccessHooks`]).
pub fn hooks(state: &RemoteState) -> roomler_core::Hooks {
    roomler_core::Hooks {
        membership: Some(Arc::new(AccessHooks::new(state.clone()))),
        ..Default::default()
    }
}

#[async_trait]
impl MembershipLifecycle for AccessHooks {
    /// The person's sessions on the org's devices end, on this pod at once
    /// and on the others they are asked to. Never `Err`: what a pod could not
    /// end is its re-check's.
    async fn org_member_removed(
        &self,
        tenant_id: ObjectId,
        user_id: ObjectId,
    ) -> anyhow::Result<()> {
        if !self.state.settings.rc.access_ends {
            return Ok(());
        }
        recheck_here(
            &self.state,
            Some(tenant_id),
            Some(user_id),
            Cause::MemberRemoved,
        )
        .await;
        let state = self.state.clone();
        tokio::spawn(async move {
            ask_other_pods(&state, tenant_id, Some(user_id), Cause::MemberRemoved).await;
        });
        Ok(())
    }

    /// Every session on the org's devices is decided again: on this pod, then
    /// on every other pod that holds one of its devices. Scheduled, never
    /// inline, one pass per org at a time ([`PassQueue`]): every change is
    /// followed by a pass that started after it.
    async fn org_roles_changed(&self, tenant_id: ObjectId) {
        if !self.state.settings.rc.access_ends {
            return;
        }
        let state = self.state.clone();
        self.passes.request(tenant_id, move |tenant| {
            let state = state.clone();
            async move {
                recheck_here(&state, Some(tenant), None, Cause::RightRemoved).await;
                ask_other_pods(&state, tenant, None, Cause::RightRemoved).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_owner_counts_only_with_a_membership() {
        assert!(owner_admitted::<u64>(true, &Ok(0)));
        assert!(owner_admitted::<u64>(true, &Ok(u64::MAX)));
        assert!(!owner_admitted::<u64>(true, &Err(DaoError::NotAMember)));
        assert!(!owner_admitted::<u64>(true, &Err(DaoError::NotFound)));
        assert!(
            !owner_admitted::<u64>(true, &Err(DaoError::Validation("read failed".into()))),
            "a membership that could not be read admits no owner"
        );
        assert!(!owner_admitted::<u64>(false, &Ok(u64::MAX)));
    }

    #[test]
    fn a_mode_that_asks_the_owner_asks_only_a_member() {
        let failed = || Err(DaoError::Validation("read failed".into()));
        for mode in [
            ConsentMode::Email,
            ConsentMode::Push,
            ConsentMode::PromptThenEmail,
        ] {
            assert!(asks_owner(mode));
            assert_eq!(
                consent_route(mode, &Ok(true)),
                mode,
                "{mode:?} for a member"
            );
            assert_eq!(
                consent_route(mode, &Ok(false)),
                ConsentMode::Prompt,
                "{mode:?} for a non-member"
            );
            assert_eq!(
                consent_route(mode, &failed()),
                mode,
                "{mode:?} stands when the membership could not be read"
            );
        }
        for mode in [ConsentMode::Auto, ConsentMode::Prompt] {
            assert!(!asks_owner(mode));
            assert_eq!(consent_route(mode, &Ok(false)), mode);
            assert_eq!(consent_route(mode, &Ok(true)), mode);
            assert_eq!(consent_route(mode, &failed()), mode);
        }
    }

    #[test]
    fn a_cause_reads_back_as_it_is_written() {
        for cause in [Cause::MemberRemoved, Cause::RightRemoved, Cause::Recheck] {
            assert_eq!(Cause::parse(cause.as_str()), Some(cause));
        }
        assert_eq!(Cause::parse("ssh"), None);
    }
}
