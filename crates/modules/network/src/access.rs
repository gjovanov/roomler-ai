// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 P2 — a person's roomler SSH sessions end with their membership of
//! the device's org, their `SSH_DEVICE` right there, or their place on the
//! device's SSH allow-list, on every pod
//! (`docs/fr/FR-163-access-ends-with-membership.md`).
//!
//! * **The grants** ([`window_floor`], [`in_window`]): a pass reads the
//!   granted `ssh_audit` rows written before it began whose session may
//!   still be live; a grant written later is the next pass's. A row is
//!   written once the device holds its grant; a session authenticates at most
//!   `GRANT_TTL_SECS` after its grant arrived, and the device ends it the
//!   row's `session_secs` after it authenticated. [`SLACK_SECS`] more covers
//!   the time between the row and the grant's arrival, and the pods' clocks.
//! * **The decision** ([`ssh_right`], [`ssh_allow_list`]): the person alone,
//!   as a new request's gates 2 and 3 read them: a member of the device's org
//!   holding `SSH_DEVICE` (`ADMINISTRATOR` holds every bit), and on the
//!   device's SSH allow-list as its row holds it now. A read that fails
//!   decides nothing, and the grant stands until the next pass. The org's
//!   switch, the device's mode, the origin device and the rate limit are not
//!   decided again. Every read of a pass, the grants, the membership, the
//!   roles and the device's row, goes to the primary, whatever the
//!   connection string prefers.
//! * **The end** ([`pass_here`]): every refused grant of a device goes into
//!   one `rc:ssh.revoke`, sent only to a device connected to this pod that
//!   advertises `ssh-revoke`
//!   ([`roomler_ai_mod_fleet::hub::Hub::tell_ssh_revoke`]): a grant the
//!   device's worker holds once per connection, and a new connection is told
//!   again; a grant its SYSTEM service holds at every pass that refuses it,
//!   so the service ends it within one re-check period of that pass while the
//!   device stays connected and its SYSTEM service answers it. A grant the
//!   service has not claimed has no granted row and no pass names it; the first
//!   pass after its claim tells it, and every pass after that while it is
//!   refused. A device without the verb is sent nothing. The first time this
//!   pod tells a grant it writes one INFO line, `rc access ended`, with the
//!   grant (`ssh_grant`).
//! * **When**: a removal from the org queues a pass over the person's grants
//!   on this pod; a change of roles or rights in the org, and an edit of a
//!   device's SSH allow-list in its users or roles, queue one over the org's
//!   ([`PassQueue`], one per org at a time). Each asks every other pod that
//!   holds one of the org's devices to do the same ([`SSH_ACCESS_RECHECK`]),
//!   and every `rc.access_recheck_secs` each pod decides the grants of every
//!   device it holds ([`spawn_recheck`]).
//!
//! Each of these passes then decides a forward's live flows in the same scope
//! ([`crate::flows`]), so the SSH and the forwards ends share one queue and
//! one bus class.
//!
//! `rc.device_access_ends` is the kill switch of these ends. Who a new
//! request admits does not depend on it.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bson::DateTime;
use bson::oid::ObjectId;
use roomler_ai_db::models::role::permissions;
use roomler_ai_mod_fleet::access::{Cause, Ended, ask_other_pods, ended, recheck_asked};
use roomler_ai_mod_fleet::pass_queue::{PASS_DELAY, PassQueue};
use roomler_ai_remote_control::models::{SshGates, ssh_limits};
use roomler_ai_services::dao::base::DaoError;
use roomler_ai_services::dao::ssh_audit::{GrantedPair, GrantedRow};
use tracing::warn;

use crate::NetworkState;

/// The `PodBus` class a pod asks another with: "decide again the SSH grants
/// on this org's devices you hold" (`tenant_id`, optionally narrowed to one
/// person, `user_id`, with the change's `cause`). Answered at once, with the
/// pass queued ([`wire_recheck`]).
pub const SSH_ACCESS_RECHECK: &str = "net.access_recheck";

/// How long after a grant's last possible moment a pass still reads it: the
/// time between its row and its arrival at the device, and the pods' clocks.
pub const SLACK_SECS: u64 = 300;

/// The most (org, person, device) one pass decides. A pass that reaches it
/// says so, and the rest are decided at a later pass.
pub const MAX_PAIRS_PER_PASS: i64 = 10_000;

/// The most grants a pass reads for one person on one device it refuses,
/// newest first. Above what the window can hold: 20 grants a minute for one
/// caller and device (`ssh_limits::RATE_LIMIT_PER_MINUTE`) over 12 h 6 min is
/// 14 520.
pub const MAX_GRANTS_PER_PAIR: i64 = 20_000;

/// The most grants this pod remembers having written the INFO line for;
/// when it is full the oldest is forgotten first.
pub const MAX_LOGGED: usize = 16_384;

/// The `ran_as` of a grant the device's SYSTEM service serves (FR-105).
const VIA_SERVICE: [&str; 2] = ["system", "console_user"];

/// The oldest row a pass reads at `now`: a grant written before it cannot
/// admit a session that is still live.
pub fn window_floor(now: DateTime) -> DateTime {
    let span =
        (ssh_limits::MAX_SESSION_SECS + ssh_limits::GRANT_TTL_SECS + SLACK_SECS) as i64 * 1000;
    DateTime::from_millis(now.timestamp_millis().saturating_sub(span))
}

/// Whether `row`'s session may still be live at `now`: the row's time, plus
/// the grant's window, plus the session's bound (the ceiling when the row has
/// none), plus [`SLACK_SECS`], is not past.
pub fn in_window(row: &GrantedRow, now: DateTime) -> bool {
    let session = ssh_limits::clamp_session_secs(row.session_secs.unwrap_or(0));
    let span = (session + ssh_limits::GRANT_TTL_SECS + SLACK_SECS) as i64 * 1000;
    row.at.timestamp_millis().saturating_add(span) >= now.timestamp_millis()
}

/// What the person's part of an SSH decision answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshDecision {
    /// Admitted.
    Keep,
    /// Refused: the line's `why`.
    End(&'static str),
    /// A read failed, so this decided nothing: the grant stands until the
    /// next pass.
    Unknown(String),
}

/// Gate 2, the person's right, from the membership read
/// (`TenantDao::get_member_permissions`): `SSH_DEVICE` in the device's org,
/// which `ADMINISTRATOR` holds too. Not a member is a refusal; a read that
/// fails is no answer. Pure: the unit cells hand it any answer.
pub fn ssh_right(member: &Result<u64, DaoError>) -> SshDecision {
    match member {
        Ok(perms) if permissions::has(*perms, permissions::SSH_DEVICE) => SshDecision::Keep,
        Ok(_) => SshDecision::End("does not hold SSH_DEVICE in the device's organization"),
        Err(DaoError::NotAMember) => SshDecision::End("not a member of the device's organization"),
        Err(e) => SshDecision::Unknown(format!("the membership could not be read: {e}")),
    }
}

/// Whether gate 3's allow-list needs the person's roles: it names roles, and
/// the users it names, if any, include the person.
pub fn ssh_wants_roles(gates: &SshGates, user: ObjectId) -> bool {
    !gates.allowed_role_ids.is_empty()
        && (gates.allowed_user_ids.is_empty() || gates.allowed_user_ids.contains(&user))
}

/// Gate 3's allow-list, for the person, by the rule a new request's gate
/// applies ([`SshGates::allows_caller`]): when it names users, the person is
/// one of them, and when it names roles, the person holds one of them in the
/// device's org now. `roles` is the read of the person's live roles there
/// (`TenantDao::member_live_role_ids`), made when [`ssh_wants_roles`] says so. A
/// read that fails is no answer. Pure: the unit cells hand it any answer.
pub fn ssh_allow_list(
    gates: &SshGates,
    user: ObjectId,
    roles: Option<Result<&[ObjectId], &str>>,
) -> SshDecision {
    if !gates.allowed_user_ids.is_empty() && !gates.allowed_user_ids.contains(&user) {
        return SshDecision::End("not on the device's SSH allow-list");
    }
    if gates.allowed_role_ids.is_empty() {
        return SshDecision::Keep;
    }
    match roles {
        Some(Ok(roles)) if gates.allows_caller(&user, roles) => SshDecision::Keep,
        Some(Ok(_)) => SshDecision::End("holds no role the device's SSH allow-list names"),
        Some(Err(e)) => SshDecision::Unknown(format!("the member's roles could not be read: {e}")),
        None => SshDecision::Unknown("the member's roles were not read".to_string()),
    }
}

/// What one pass read, so each is read once in it: the person's right per
/// org, their roles per org, and each device's gates.
#[derive(Default)]
struct Reads {
    rights: HashMap<(ObjectId, ObjectId), SshDecision>,
    roles: HashMap<(ObjectId, ObjectId), Result<Vec<ObjectId>, String>>,
    gates: HashMap<ObjectId, Result<SshGates, String>>,
}

/// The person's decision on one device, read from the database: their right
/// in the device's org, then the device's SSH allow-list as its row holds it
/// now. Every read goes to the primary, whatever the connection string
/// prefers.
async fn ssh_decision_for(
    state: &NetworkState,
    pair: &GrantedPair,
    reads: &mut Reads,
) -> SshDecision {
    let person = (pair.tenant_id, pair.user_id);
    if let Entry::Vacant(read) = reads.rights.entry(person) {
        let member = state
            .tenants
            .get_member_permissions_on_the_primary(pair.tenant_id, pair.user_id)
            .await;
        read.insert(ssh_right(&member));
    }
    let right = &reads.rights[&person];
    if *right != SshDecision::Keep {
        return right.clone();
    }
    if let Entry::Vacant(read) = reads.gates.entry(pair.agent_id) {
        let gates = state
            .fleet
            .agents
            .find_live_in_tenant_on_the_primary(pair.tenant_id, pair.agent_id)
            .await
            .map(|agent| agent.ssh_policy.split().0)
            .map_err(|e| format!("the device could not be read: {e}"));
        read.insert(gates);
    }
    let gates = match &reads.gates[&pair.agent_id] {
        Ok(gates) => gates,
        Err(why) => return SshDecision::Unknown(why.clone()),
    };
    if !ssh_wants_roles(gates, pair.user_id) {
        return ssh_allow_list(gates, pair.user_id, None);
    }
    if let Entry::Vacant(read) = reads.roles.entry(person) {
        let roles = state
            .tenants
            .member_live_role_ids_on_the_primary(pair.tenant_id, pair.user_id)
            .await
            .map_err(|e| e.to_string());
        read.insert(roles);
    }
    let roles = reads.roles[&person]
        .as_ref()
        .map(Vec::as_slice)
        .map_err(String::as_str);
    ssh_allow_list(gates, pair.user_id, Some(roles))
}

/// What a pass decides: a person's grants on an org's devices, every grant on
/// an org's devices, or every grant on the devices this pod holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Scope {
    Person(ObjectId, ObjectId),
    Org(ObjectId),
    Held,
}

/// One refused grant, as the end reads it.
struct Refused {
    user: ObjectId,
    why: &'static str,
    via_service: bool,
}

/// One pass over the SSH grants of the devices this pod holds that advertise
/// `ssh-revoke`, in `scope`, written before the pass began. Each person is
/// decided once per device. Every grant of a refused person on a device, in
/// the window, goes into one `rc:ssh.revoke` to that device; a read that
/// fails decides nothing, and what it would have decided stands until the
/// next pass. Returns how many grants this pass told.
pub(crate) async fn pass_here(state: &NetworkState, scope: Scope, cause: Cause) -> usize {
    let (tenant, user) = match scope {
        Scope::Person(tenant, user) => (Some(tenant), Some(user)),
        Scope::Org(tenant) => (Some(tenant), None),
        Scope::Held => (None, None),
    };
    let devices = state.fleet.rc_hub.ssh_revoke_devices(tenant);
    if devices.is_empty() {
        return 0;
    }
    let orgs: HashMap<ObjectId, ObjectId> =
        devices.iter().map(|d| (d.agent_id, d.tenant_id)).collect();
    let ids: Vec<ObjectId> = devices.iter().map(|d| d.agent_id).collect();
    // Taken before the pass reads a grant or a decision: it reads only the
    // grants written before it, `at` in `[since, now)`, and a grant written
    // at or after it is the next pass's. The bound compares the clock of the
    // pod that wrote the row with this pod's.
    let now = DateTime::now();
    let since = window_floor(now);
    let pairs = match state
        .ssh_audit
        .granted_pairs(tenant, user, &ids, since, now, MAX_PAIRS_PER_PASS)
        .await
    {
        Ok(pairs) => pairs,
        Err(e) => {
            warn!(tenant = ?tenant.map(|t| t.to_hex()), cause = cause.as_str(), %e,
                "rc access: the SSH grants could not be read; they stand until the next re-check");
            return 0;
        }
    };
    if pairs.len() as i64 >= MAX_PAIRS_PER_PASS {
        warn!(tenant = ?tenant.map(|t| t.to_hex()), cause = cause.as_str(), bound = MAX_PAIRS_PER_PASS,
            "rc access: an SSH pass reached its bound of people and devices; the rest are decided at a later pass");
    }
    let mut reads = Reads::default();
    let mut refused: HashMap<ObjectId, Vec<(String, Refused)>> = HashMap::new();
    for pair in pairs {
        // A row of another org never decides for a device of this one.
        if orgs.get(&pair.agent_id) != Some(&pair.tenant_id) {
            continue;
        }
        let why = match ssh_decision_for(state, &pair, &mut reads).await {
            SshDecision::Keep => continue,
            SshDecision::End(why) => why,
            SshDecision::Unknown(why) => {
                warn!(
                    user = %pair.user_id, agent = %pair.agent_id, cause = cause.as_str(), %why,
                    "rc access: the decision could not be read; the SSH grants stand until the next re-check"
                );
                continue;
            }
        };
        let rows = match state
            .ssh_audit
            .granted_rows(pair, since, now, MAX_GRANTS_PER_PAIR)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                warn!(user = %pair.user_id, agent = %pair.agent_id, cause = cause.as_str(), %e,
                    "rc access: the person's SSH grants could not be read; they stand until the next re-check");
                continue;
            }
        };
        let grants = refused.entry(pair.agent_id).or_default();
        for row in rows.into_iter().filter(|row| in_window(row, now)) {
            let via_service = row
                .ran_as
                .as_deref()
                .is_some_and(|r| VIA_SERVICE.contains(&r));
            grants.push((
                row.grant_id,
                Refused {
                    user: pair.user_id,
                    why,
                    via_service,
                },
            ));
        }
    }
    let mut told_here = 0;
    for (agent, grants) in refused {
        if grants.is_empty() {
            continue;
        }
        let tenant = orgs[&agent];
        // A grant the device's worker holds is told once per connection; one
        // its SYSTEM service holds at every pass that refuses it.
        let grant_ids = |via_service: bool| -> Vec<String> {
            grants
                .iter()
                .filter(|(_, r)| r.via_service == via_service)
                .map(|(id, _)| id.clone())
                .collect()
        };
        let told = match state.fleet.rc_hub.tell_ssh_revoke(
            agent,
            tenant,
            &grant_ids(false),
            &grant_ids(true),
        ) {
            Ok(told) => told,
            Err(e) => {
                warn!(%agent, cause = cause.as_str(), %e,
                    "rc access: the device could not be told to end the SSH grants; the next pass tells it");
                continue;
            }
        };
        let by_id: HashMap<&str, &Refused> =
            grants.iter().map(|(id, r)| (id.as_str(), r)).collect();
        for grant in &told {
            let Some(r) = by_id.get(grant.as_str()) else {
                continue;
            };
            if state.ssh_access.first_told(grant) {
                ended(r.user, agent, Ended::SshGrant(grant), cause, r.why);
            }
        }
        told_here += told.len();
    }
    state
        .ssh_access
        .passes
        .told
        .fetch_add(told_here as u64, Ordering::SeqCst);
    told_here
}

/// A removal from the org: the person's grants on the org's devices end, on
/// this pod at a pass queued for them ([`PassQueue`]), then on every other
/// pod that holds one of the org's devices. Never fails: what a pod could
/// not end is its re-check's.
pub(crate) fn ssh_member_removed(state: &NetworkState, tenant: ObjectId, user: ObjectId) {
    if !state.settings.rc.device_access_ends {
        return;
    }
    let passes = state.ssh_access.member_passes.clone();
    let state = state.clone();
    passes.request((tenant, user), move |(tenant, user)| {
        let state = state.clone();
        async move {
            pass_here(&state, Scope::Person(tenant, user), Cause::MemberRemoved).await;
            crate::flows::pass_here(&state, Scope::Person(tenant, user), Cause::MemberRemoved)
                .await;
            state
                .ssh_access
                .passes
                .member
                .fetch_add(1, Ordering::SeqCst);
            ask_other_pods(
                &state.fleet,
                SSH_ACCESS_RECHECK,
                tenant,
                Some(user),
                Cause::MemberRemoved,
            )
            .await;
        }
    });
}

/// A change of roles or rights in the org, or of a device's SSH allow-list
/// in its users or roles: every grant on the org's devices is decided again,
/// on this pod, then on every other pod that holds one of its devices.
/// Scheduled, never inline, one pass per org at a time on this pod
/// ([`PassQueue`]): every change is followed by a pass that started after it.
pub(crate) fn ssh_roles_changed(state: &NetworkState, tenant: ObjectId) {
    if !state.settings.rc.device_access_ends {
        return;
    }
    let passes = state.ssh_access.org_passes.clone();
    let state = state.clone();
    passes.request(tenant, move |tenant| {
        let state = state.clone();
        async move {
            pass_here(&state, Scope::Org(tenant), Cause::RightRemoved).await;
            crate::flows::pass_here(&state, Scope::Org(tenant), Cause::RightRemoved).await;
            state.ssh_access.passes.org.fetch_add(1, Ordering::SeqCst);
            ask_other_pods(
                &state.fleet,
                SSH_ACCESS_RECHECK,
                tenant,
                None,
                Cause::RightRemoved,
            )
            .await;
        }
    });
}

/// Answer [`SSH_ACCESS_RECHECK`] on this pod's bus. Called once, at the
/// module's init. A request is answered at once and its pass queued: one pass
/// per org, person and cause at a time on this pod, [`PASS_DELAY`] after the
/// request ([`PassQueue`]). The pass decides this pod's devices alone, so two
/// pods never ask each other back.
pub(crate) fn wire_recheck(state: &NetworkState) {
    let Some(bus) = state.cluster_bus.clone() else {
        return;
    };
    let state = state.clone();
    let asked: PassQueue<(ObjectId, Option<ObjectId>, Cause)> = PassQueue::new(PASS_DELAY);
    bus.register(SSH_ACCESS_RECHECK, move |body| {
        let state = state.clone();
        let asked = asked.clone();
        Box::pin(async move {
            // FR-163's test seam: the message is dropped here, as one that
            // never arrived, so only this pod's own re-check can end it.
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
                    let scope = match user {
                        Some(user) => Scope::Person(tenant, user),
                        None => Scope::Org(tenant),
                    };
                    pass_here(&state, scope, cause).await;
                    crate::flows::pass_here(&state, scope, cause).await;
                    state.ssh_access.passes.asked.fetch_add(1, Ordering::SeqCst);
                }
            });
            Ok(serde_json::json!({ "queued": true }))
        })
    });
}

/// FR-163 P2 — this pod's re-check of the SSH grants: every
/// `rc.access_recheck_secs` (at least 1 s), the grants of every device this
/// pod holds that advertises `ssh-revoke` are decided again from the
/// database. Not spawned while `rc.device_access_ends` is off.
pub(crate) fn spawn_recheck(state: &NetworkState) {
    if !state.settings.rc.device_access_ends {
        return;
    }
    let every = Duration::from_secs(state.settings.rc.access_recheck_secs.max(1));
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            pass_here(&state, Scope::Held, Cause::Recheck).await;
            crate::flows::recheck_here(&state).await;
            state
                .ssh_access
                .passes
                .recheck
                .fetch_add(1, Ordering::SeqCst);
        }
    });
}

/// FR-163 P2 — network's SSH access ends on this pod: the passes a change
/// queues, the grants this pod wrote the INFO line for, and the tests'
/// counting seam.
pub struct SshAccess {
    /// The passes a change of roles or rights, or an SSH allow-list edit,
    /// asks for: one per org at a time on this pod ([`ssh_roles_changed`]).
    org_passes: PassQueue<ObjectId>,
    /// The passes a removal asks for: one per org and person at a time
    /// ([`ssh_member_removed`]).
    member_passes: PassQueue<(ObjectId, ObjectId)>,
    /// The grants this pod wrote `rc access ended` for, oldest first, at most
    /// [`MAX_LOGGED`].
    logged: Mutex<(VecDeque<String>, HashSet<String>)>,
    #[doc(hidden)]
    pub passes: SshAccessPasses,
}

impl Default for SshAccess {
    fn default() -> Self {
        Self {
            org_passes: PassQueue::new(PASS_DELAY),
            member_passes: PassQueue::new(PASS_DELAY),
            logged: Mutex::default(),
            passes: SshAccessPasses::default(),
        }
    }
}

impl SshAccess {
    /// Whether this is the first time this pod tells `grant`, as far as it
    /// remembers: `true` once, then `false` until the memory forgets it.
    fn first_told(&self, grant: &str) -> bool {
        let mut logged = self.logged.lock().unwrap_or_else(|e| e.into_inner());
        let (order, ids) = &mut *logged;
        if ids.contains(grant) {
            return false;
        }
        if order.len() >= MAX_LOGGED
            && let Some(oldest) = order.pop_front()
        {
            ids.remove(&oldest);
        }
        ids.insert(grant.to_string());
        order.push_back(grant.to_string());
        true
    }
}

/// FR-163 P2 — the passes this pod has finished, by kind, each counted as it
/// ends (a pass decides the SSH grants, then a forward's flows,
/// [`crate::flows`]), and the grants and flows it told. The integration
/// tests' counting seam: a cell asserts after a whole pass rather than after
/// a fixed wait. Nothing reads it in production.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct SshAccessPasses {
    /// A removal's passes ([`ssh_member_removed`]).
    pub member: AtomicU64,
    /// The passes of a change of roles or rights, or of an SSH allow-list
    /// edit ([`ssh_roles_changed`]).
    pub org: AtomicU64,
    /// The passes another pod's message asked for ([`wire_recheck`]).
    pub asked: AtomicU64,
    /// This pod's re-checks ([`spawn_recheck`]).
    pub recheck: AtomicU64,
    /// The grants this pod's passes told a device to end, each counted at
    /// every pass that tells it.
    pub told: AtomicU64,
    /// The flow ends this pod's passes sent, one per connection told.
    pub flows_told: AtomicU64,
    /// The refused flows a pass sent nothing for, because the device does
    /// not advertise `tunnel-flow-end`: one per refused flow and device, at
    /// every pass that refuses the flow.
    pub flows_unsent: AtomicU64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed<T>() -> Result<T, DaoError> {
        Err(DaoError::Validation("read failed".into()))
    }

    /// The person's right decides three ways: kept, ended, or nothing decided
    /// when the membership could not be read.
    #[test]
    fn ssh_right_keeps_ends_or_decides_nothing() {
        for perms in [
            permissions::SSH_DEVICE,
            permissions::SSH_DEVICE | permissions::REMOTE_CONTROL,
            permissions::ADMINISTRATOR,
        ] {
            assert_eq!(ssh_right(&Ok(perms)), SshDecision::Keep, "{perms:#x}");
        }
        for perms in [0, permissions::EXEC_DEVICE | permissions::REMOTE_CONTROL] {
            assert!(
                matches!(ssh_right(&Ok(perms)), SshDecision::End(_)),
                "{perms:#x}"
            );
        }
        assert!(matches!(
            ssh_right(&Err(DaoError::NotAMember)),
            SshDecision::End(_)
        ));
        assert!(matches!(ssh_right(&failed()), SshDecision::Unknown(_)));
    }

    fn gates(users: &[ObjectId], roles: &[ObjectId]) -> SshGates {
        SshGates {
            mode: Default::default(),
            can_originate: false,
            allowed_user_ids: users.to_vec(),
            allowed_role_ids: roles.to_vec(),
        }
    }

    /// The device's SSH allow-list decides three ways, as a new request's
    /// gate 3 does: both lists must admit the person when both name someone.
    #[test]
    fn ssh_allow_list_keeps_ends_or_decides_nothing() {
        let (me, other) = (ObjectId::new(), ObjectId::new());
        let (role, other_role) = (ObjectId::new(), ObjectId::new());
        let ended = |d: SshDecision| matches!(d, SshDecision::End(_));

        let open = gates(&[], &[]);
        assert!(!ssh_wants_roles(&open, me));
        assert_eq!(ssh_allow_list(&open, me, None), SshDecision::Keep);

        let users = gates(&[me], &[]);
        assert!(!ssh_wants_roles(&users, me));
        assert_eq!(ssh_allow_list(&users, me, None), SshDecision::Keep);
        assert!(ended(ssh_allow_list(&users, other, None)));

        let roles = gates(&[], &[role]);
        assert!(ssh_wants_roles(&roles, me));
        assert_eq!(
            ssh_allow_list(&roles, me, Some(Ok(&[other_role, role]))),
            SshDecision::Keep
        );
        assert!(ended(ssh_allow_list(&roles, me, Some(Ok(&[other_role])))));
        assert!(ended(ssh_allow_list(&roles, me, Some(Ok(&[])))));
        assert!(matches!(
            ssh_allow_list(&roles, me, Some(Err("read failed"))),
            SshDecision::Unknown(_)
        ));
        assert!(matches!(
            ssh_allow_list(&roles, me, None),
            SshDecision::Unknown(_)
        ));

        let both = gates(&[me], &[role]);
        assert!(ssh_wants_roles(&both, me));
        assert!(
            !ssh_wants_roles(&both, other),
            "no roles read for an unlisted person"
        );
        assert_eq!(
            ssh_allow_list(&both, me, Some(Ok(&[role]))),
            SshDecision::Keep
        );
        assert!(ended(ssh_allow_list(&both, me, Some(Ok(&[])))));
        assert!(ended(ssh_allow_list(&both, other, None)));
    }

    fn row(at: DateTime, session_secs: Option<u64>) -> GrantedRow {
        GrantedRow {
            grant_id: "507f1f77bcf86cd799439011".into(),
            at,
            session_secs,
            ran_as: None,
        }
    }

    /// A grant is read while its session may be live: its row's time, plus
    /// the grant's window, the session's bound (the ceiling when the row has
    /// none) and the slack. The floor is that span at the ceiling.
    #[test]
    fn the_window_ends_where_a_session_can_last() {
        let now = DateTime::from_millis(1_000_000_000_000);
        let ms = |secs: u64| secs as i64 * 1000;
        let ago = |secs: u64| DateTime::from_millis(now.timestamp_millis() - ms(secs));
        let tail = ssh_limits::GRANT_TTL_SECS + SLACK_SECS;

        assert_eq!(
            window_floor(now),
            ago(ssh_limits::MAX_SESSION_SECS + tail),
            "the floor is the longest a session can last"
        );
        assert!(in_window(&row(ago(600 + tail), Some(600)), now));
        assert!(!in_window(&row(ago(600 + tail + 1), Some(600)), now));
        let longest = ssh_limits::MAX_SESSION_SECS + tail;
        assert!(
            in_window(&row(ago(longest), None), now),
            "no bound: the ceiling"
        );
        assert!(!in_window(&row(ago(longest + 1), None), now));
        assert!(
            in_window(&row(ago(longest), Some(0)), now),
            "0: the ceiling"
        );
        assert!(
            !in_window(&row(ago(longest + 1), Some(u64::MAX)), now),
            "a bound past the ceiling is the ceiling"
        );
    }

    /// The INFO line is written the first time this pod tells a grant, and
    /// the memory of it is bounded.
    #[test]
    fn a_grant_is_logged_once_per_pod() {
        let access = SshAccess::default();
        assert!(access.first_told("a"));
        assert!(!access.first_told("a"));
        for n in 0..MAX_LOGGED {
            assert!(access.first_told(&format!("{n:024x}")));
        }
        assert!(access.first_told("a"), "forgotten once the memory was full");
        let logged = access.logged.lock().unwrap();
        assert_eq!((logged.0.len(), logged.1.len()), (MAX_LOGGED, MAX_LOGGED));
    }
}
