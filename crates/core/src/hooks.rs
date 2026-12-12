// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! The inverse edges (FR-69 D6): what a module does when core — or the
//! module that owns a record — tells it that record is going away.
//!
//! The call graph is a DAG (`conference → chat`, `remote → fleet`,
//! `network → fleet`), so the module that OWNS a record can never call the
//! modules that hold state about it: fleet cannot ask network to release an
//! overlay lease, or remote to terminate a session. Those flows exist today
//! as direct calls inside the host; here they are **typed hook traits**,
//! registered at composition time and invoked in [`HOOK_ORDER`] — session
//! holders → lease holders → the record owner — by whoever runs the cascade.
//!
//! Hooks must be idempotent: a cascade can be re-run after a crash mid-way
//! (already true of the code they replace). A hook a profile does not
//! compile is simply not registered, and the cascade skips it.
//!
//! # Registry
//!
//! [`HookRegistry`] lives on `Core` (`core.hooks`) and is shared through
//! every `Core` clone, so a module built BEFORE the host finished composing
//! still sees the hooks registered after it. The host registers each mounted
//! module's [`Module::hooks`](crate::Module::hooks) under the module's id; until
//! a module is extracted, the host registers its own implementation of that
//! module's hooks under the same id (the transitional shape P5a introduced —
//! the network steps of the agent cascade run from host code, but through
//! this registry, in this order).

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use bson::oid::ObjectId;

/// The order the cascade runs in: session holders (`remote`) release first,
/// then lease holders (`network`), then the record owner (`fleet`); the
/// collaboration modules and `saas` follow, in composition order.
pub const HOOK_ORDER: &[&str] = &["remote", "network", "fleet", "conference", "chat", "saas"];

/// What a lease holder freed when an agent was removed — the one piece of
/// hook output a caller reports back (the admin delete route answers with
/// the overlay address it released).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedLease {
    pub overlay_ip: String,
}

/// What a derived-label holder did with an agent rename. Three outcomes on
/// purpose: the agent route reports "no live node" and "propagation failed"
/// differently, and folding them would lose that on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenamePropagation {
    /// The holder has nothing live for this agent — nothing to propagate.
    NoLiveNode,
    /// A live record exists but the new label could not be applied.
    Failed,
    /// The label the record carries now.
    Propagated(String),
}

/// What the holders did when a tenant was archived — summed across them by
/// [`HookRegistry::tenant_archived`], because the archive route reports the
/// counts (P7b: fleet revokes the devices, network releases the mesh and
/// quarantines the block).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantArchived {
    pub devices_revoked: u64,
    pub nodes_released: u64,
    /// The overlay block quarantined, as a CIDR, if the tenant held one.
    pub block_quarantined: Option<String>,
}

/// Hooks core invokes on tenant events.
#[async_trait]
pub trait TenantLifecycle: Send + Sync {
    /// The tenant was archived: the flag is already set, so nothing new can
    /// enroll or start; tear down what you hold for it and say how much.
    async fn tenant_archived(
        &self,
        tenant_id: ObjectId,
        reason: &str,
    ) -> anyhow::Result<TenantArchived> {
        let _ = (tenant_id, reason);
        Ok(TenantArchived::default())
    }
}

/// Hooks `fleet` invokes on agent events. Implemented by the modules that hold
/// state ABOUT an agent (`remote`: sessions; `network`: the overlay lease,
/// tunnels, the MagicDNS label) — never by fleet itself, which is the caller.
#[async_trait]
pub trait FleetLifecycle: Send + Sync {
    /// The agent is being removed (admin delete, self-unenroll, the ephemeral
    /// reaper). Release what you hold for it. Runs BEFORE the row is deleted
    /// or tombstoned and BEFORE the socket is kicked, while the device is
    /// still addressable: a holder's last frame to it is queued before the
    /// kick. A failing holder stops the removal before the row goes. Return
    /// the lease you freed, if any.
    async fn agent_removed(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        machine_id: &str,
        reason: &str,
    ) -> anyhow::Result<Option<ReleasedLease>> {
        let _ = (tenant_id, agent_id, machine_id, reason);
        Ok(None)
    }

    /// The agent's row is gone: tombstoned, or hard-deleted for a temporary
    /// device (#4674). Runs AFTER the row and BEFORE the kick. Release once
    /// more what you hold for the agent: `network` releases the machine's live
    /// overlay node that belongs to the agent, through the one release, as
    /// [`Self::agent_removed`] does. Normally there is none, and nothing
    /// happens. With an overlay join's check of its owner after its write,
    /// this makes a removal and a join agree in any order.
    ///
    /// The row is gone whatever a holder answers, so an error here stops
    /// neither the removal nor the other holders: fleet logs it.
    async fn agent_row_removed(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        machine_id: &str,
        reason: &str,
    ) -> anyhow::Result<()> {
        let _ = (tenant_id, agent_id, machine_id, reason);
        Ok(())
    }

    /// A REMOVED agent's machine is enrolling again, and its row is about to
    /// come back as a new device (`AgentDao::revive`, #3627): drop whatever you hold
    /// that names the removed device and would apply to the revived one,
    /// because a new enrollment would not have it. `network` releases a
    /// lease the removal did not, and takes the device out of the org's
    /// tunnel policies.
    ///
    /// Runs BEFORE the row is revived, and a failing holder stops the
    /// enrollment, so the row never turns live beside a grant that was meant
    /// for the removed device. Idempotent: an enrollment that lost a race runs
    /// it again.
    async fn agent_revived(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        machine_id: &str,
    ) -> anyhow::Result<()> {
        let _ = (tenant_id, agent_id, machine_id);
        Ok(())
    }

    /// The agent's name changed. A holder of a derived label (the overlay
    /// node's MagicDNS name) propagates it and says what happened.
    async fn agent_renamed(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        name: &str,
    ) -> anyhow::Result<RenamePropagation> {
        let _ = (tenant_id, agent_id, name);
        Ok(RenamePropagation::NoLiveNode)
    }

    async fn agent_offline(&self, tenant_id: ObjectId, agent_id: ObjectId) -> anyhow::Result<()> {
        let _ = (tenant_id, agent_id);
        Ok(())
    }

    /// Is the agent doing something a holder would lose if its socket were
    /// cycled? Fleet's owner-side rehome nudge asks this before cycling an
    /// idle-looking agent (P7b): `network` answers while tunnel sessions
    /// target the agent (`"tunnel_busy"`) or were originated by it
    /// (`"origin_busy"`, PR-1 — the per-connection session map is invisible
    /// to fleet, and without this a routes-only agent read as IDLE and got
    /// its WS cycled). The string is the refusal reason the nudge reply
    /// carries, verbatim.
    async fn agent_busy(&self, agent_id: ObjectId) -> Option<&'static str> {
        let _ = agent_id;
        None
    }

    /// FR-128 — can both ends reach the far TURN over UDP, by their last
    /// measurement? Asked by `remote`'s authz gate for a session whose device
    /// is set to `rc_overlay = auto`: the device a session targets, and every
    /// device the browser runs on (D8: one per relay it found, FR-121 P3b).
    /// `network` answers from each overlay node's last netcheck:
    /// `Some(false)` when either end measured it dead, `Some(true)` when both
    /// measured it alive. `None` = not measured, or no holder knows, which
    /// the agent reads as "it works".
    async fn far_turn_udp(
        &self,
        tenant_id: ObjectId,
        target: ObjectId,
        viewers: &[ObjectId],
    ) -> Option<bool> {
        let _ = (tenant_id, target, viewers);
        None
    }

    /// FR-155 P1d — the agent's token rotated to `generation`, and the
    /// rotation committed on this pod. Fleet calls it once, on that pod,
    /// after it ended the agent's control sockets below `generation` on
    /// every pod, and before it answers the new token. `network` takes the
    /// overlay node offline, ends the agent's DERP registrations below
    /// `generation` on this pod, and orders the device to rotate its overlay
    /// key (FR-40, trigger `credential_rotation`). An error is logged,
    /// counted and audited by fleet, and the new token is answered all the
    /// same: it is the device's only working credential now.
    async fn agent_credentials_rotated(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        generation: u32,
    ) -> anyhow::Result<()> {
        let _ = (tenant_id, agent_id, generation);
        Ok(())
    }

    /// FR-155 P1d — a rotation of the agent's token to `generation`
    /// committed on another pod: end what you admitted for the agent below
    /// `generation` on this pod, and admit nothing below it while the floor
    /// you keep for it lasts. Fleet calls it on every pod that applies the
    /// control event `end_below_generation`, beside the hub's own end; sync,
    /// as that handler is. `network` ends the agent's DERP registrations.
    /// Returns how many connections ended.
    fn end_below_generation(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        generation: u32,
    ) -> usize {
        let _ = (tenant_id, agent_id, generation);
        0
    }
}

/// Hooks the owner of a membership invokes when someone stops being a member.
///
/// The host owns org membership (`DELETE …/member/{user_id}`: removed by an
/// admin, or left), `chat` owns room membership (`POST …/room/{room_id}/leave`)
/// and the room itself (`DELETE …/room/{room_id}`, which ends every membership
/// of the room at once). A module that admitted something on a membership
/// withdraws it here: `remote` the remote-control sessions the person controls
/// on the org's devices (FR-163), `network` the person's tunnel clients in the
/// org, `fleet`
/// the enrollment keys they minted there, `conference` the call seats they hold
/// (`media:join` admitted them as a member) and the call of a deleted room,
/// `chat` their room memberships.
///
/// Invoked AFTER the membership is gone, so nothing can be admitted on it
/// again while a holder withdraws what it admitted. Idempotent, like every
/// hook: a second call finds nothing left to withdraw.
#[async_trait]
pub trait MembershipLifecycle: Send + Sync {
    /// `user_id` is no longer a member of the org `tenant_id`.
    async fn org_member_removed(
        &self,
        tenant_id: ObjectId,
        user_id: ObjectId,
    ) -> anyhow::Result<()> {
        let _ = (tenant_id, user_id);
        Ok(())
    }

    /// `user_id` is no longer a member of the room `room_id` of `tenant_id`.
    async fn room_member_removed(
        &self,
        tenant_id: ObjectId,
        room_id: ObjectId,
        user_id: ObjectId,
    ) -> anyhow::Result<()> {
        let _ = (tenant_id, room_id, user_id);
        Ok(())
    }

    /// The room `room_id` of `tenant_id` was deleted, and every membership of
    /// it went with it. Called AFTER the delete by the room's owner (`chat`),
    /// so nothing new is admitted on the room while a holder ends what the
    /// room held. A join or a start already on its way when the room went can
    /// still land, so a holder's admission looks again once it has built what
    /// it admits. The members are gone by then, so a holder ends what it keeps
    /// by the room: `conference` the call running in it, for everyone in it.
    /// A holder trusts the caller's pairing of `tenant_id` and `room_id` (the
    /// caller resolved the room within its org): what it ends may be keyed by
    /// the room alone, as conference's media is. Unlike the other cascades, a
    /// holder that answers an error does not stop the ones after it: the room
    /// is gone either way ([`HookRegistry::room_removed`]). A holder that
    /// panics does stop them: no unwind is caught.
    async fn room_removed(&self, tenant_id: ObjectId, room_id: ObjectId) -> anyhow::Result<()> {
        let _ = (tenant_id, room_id);
        Ok(())
    }

    /// Who holds which role in the org `tenant_id` changed, a role of it was
    /// deleted, or what a role or a device admits changed: called AFTER the
    /// write, by every writer of a member's roles (assign, unassign, delete, a
    /// member added with roles, an invite redeemed), of a role's permissions,
    /// and of a device's allow-list or owner (FR-163). A holder that compiled
    /// role-scoped rules ahead of their use recompiles them, and one that
    /// admitted someone on them decides again.
    ///
    /// ⚠️ It must return at once and cannot fail the write that already
    /// happened: an implementation schedules its work (and coalesces a
    /// burst), it never does it inline.
    async fn org_roles_changed(&self, tenant_id: ObjectId) {
        let _ = tenant_id;
    }
}

/// What one module registers: the hook traits it implements.
#[derive(Clone, Default)]
pub struct Hooks {
    pub tenant: Option<Arc<dyn TenantLifecycle>>,
    pub fleet: Option<Arc<dyn FleetLifecycle>>,
    pub membership: Option<Arc<dyn MembershipLifecycle>>,
}

impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hooks")
            .field("tenant", &self.tenant.is_some())
            .field("fleet", &self.fleet.is_some())
            .field("membership", &self.membership.is_some())
            .finish()
    }
}

/// Every registered module's hooks, keyed by module id, invoked in
/// [`HOOK_ORDER`]. Shared (an `Arc`) so a registration made after a `Core`
/// was cloned is visible to that clone.
#[derive(Clone, Default)]
pub struct HookRegistry {
    inner: Arc<RwLock<Vec<(&'static str, Hooks)>>>,
}

impl std::fmt::Debug for HookRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids: Vec<&'static str> = self.registered();
        f.debug_struct("HookRegistry")
            .field("modules", &ids)
            .finish()
    }
}

impl HookRegistry {
    /// Register `hooks` under a module id. A second registration for the same
    /// id replaces the first (a module's hooks are one object).
    pub fn register(&self, module: &'static str, hooks: Hooks) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.retain(|(id, _)| *id != module);
        inner.push((module, hooks));
    }

    /// The module ids with hooks registered, in [`HOOK_ORDER`].
    pub fn registered(&self) -> Vec<&'static str> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        HOOK_ORDER
            .iter()
            .copied()
            .filter(|id| inner.iter().any(|(m, _)| m == id))
            .collect()
    }

    /// The registered [`FleetLifecycle`] hooks, in [`HOOK_ORDER`].
    pub fn fleet_lifecycles(&self) -> Vec<(&'static str, Arc<dyn FleetLifecycle>)> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        HOOK_ORDER
            .iter()
            .filter_map(|id| {
                inner
                    .iter()
                    .find(|(m, _)| m == id)
                    .and_then(|(_, h)| h.fleet.clone())
                    .map(|h| (*id, h))
            })
            .collect()
    }

    /// The registered [`TenantLifecycle`] hooks, in [`HOOK_ORDER`].
    pub fn tenant_lifecycles(&self) -> Vec<(&'static str, Arc<dyn TenantLifecycle>)> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        HOOK_ORDER
            .iter()
            .filter_map(|id| {
                inner
                    .iter()
                    .find(|(m, _)| m == id)
                    .and_then(|(_, h)| h.tenant.clone())
                    .map(|h| (*id, h))
            })
            .collect()
    }

    /// The registered [`MembershipLifecycle`] hooks, in [`HOOK_ORDER`].
    pub fn membership_lifecycles(&self) -> Vec<(&'static str, Arc<dyn MembershipLifecycle>)> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        HOOK_ORDER
            .iter()
            .filter_map(|id| {
                inner
                    .iter()
                    .find(|(m, _)| m == id)
                    .and_then(|(_, h)| h.membership.clone())
                    .map(|h| (*id, h))
            })
            .collect()
    }

    /// Run every `org_member_removed` hook in order, once the membership is
    /// gone. A failing holder stops the cascade, and the caller reports it.
    pub async fn org_member_removed(
        &self,
        tenant_id: ObjectId,
        user_id: ObjectId,
    ) -> anyhow::Result<()> {
        for (module, hook) in self.membership_lifecycles() {
            hook.org_member_removed(tenant_id, user_id)
                .await
                .map_err(|e| anyhow::anyhow!("{module}: org_member_removed: {e}"))?;
        }
        Ok(())
    }

    /// Tell every holder that who holds which role in `tenant_id` changed
    /// ([`MembershipLifecycle::org_roles_changed`]), after the write. Each
    /// holder only schedules its work, so this returns at once and never
    /// fails the request that made the change.
    pub async fn org_roles_changed(&self, tenant_id: ObjectId) {
        for (_, hook) in self.membership_lifecycles() {
            hook.org_roles_changed(tenant_id).await;
        }
    }

    /// Run every `room_member_removed` hook in order, once the membership is
    /// gone. A failing holder stops the cascade, and the caller reports it.
    pub async fn room_member_removed(
        &self,
        tenant_id: ObjectId,
        room_id: ObjectId,
        user_id: ObjectId,
    ) -> anyhow::Result<()> {
        for (module, hook) in self.membership_lifecycles() {
            hook.room_member_removed(tenant_id, room_id, user_id)
                .await
                .map_err(|e| anyhow::anyhow!("{module}: room_member_removed: {e}"))?;
        }
        Ok(())
    }

    /// Run every `room_removed` hook in order, once the room is gone. The room
    /// is gone whatever a holder answers, so a holder that answers an error
    /// does not stop the others: every holder runs, and the caller reports
    /// what failed, the first failure first. A panic is not caught: it ends
    /// the run where it happens (chat's room delete runs this in a task of its
    /// own, and logs the panic).
    pub async fn room_removed(&self, tenant_id: ObjectId, room_id: ObjectId) -> anyhow::Result<()> {
        let mut failed = Vec::new();
        for (module, hook) in self.membership_lifecycles() {
            if let Err(e) = hook.room_removed(tenant_id, room_id).await {
                failed.push(format!("{module}: room_removed: {e}"));
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(anyhow::anyhow!(failed.join("; ")))
        }
    }

    /// Run every `agent_removed` hook in order. The first lease a holder
    /// reports is the cascade's answer; a failing hook stops the cascade —
    /// removing the row while a holder still has the lease is exactly the
    /// state this order exists to prevent.
    pub async fn agent_removed(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        machine_id: &str,
        reason: &str,
    ) -> anyhow::Result<Option<ReleasedLease>> {
        let mut released = None;
        for (module, hook) in self.fleet_lifecycles() {
            let out = hook
                .agent_removed(tenant_id, agent_id, machine_id, reason)
                .await
                .map_err(|e| anyhow::anyhow!("{module}: agent_removed: {e}"))?;
            if released.is_none() {
                released = out;
            }
        }
        Ok(released)
    }

    /// Run every `agent_row_removed` hook in order, once the agent's row is
    /// gone (#4674). The row is gone whatever a holder answers, so one that
    /// answers an error does not stop the others: every holder runs, and the
    /// answer names each that failed, with its error, in order.
    pub async fn agent_row_removed(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        machine_id: &str,
        reason: &str,
    ) -> Vec<(&'static str, anyhow::Error)> {
        let mut failed = Vec::new();
        for (module, hook) in self.fleet_lifecycles() {
            if let Err(e) = hook
                .agent_row_removed(tenant_id, agent_id, machine_id, reason)
                .await
            {
                failed.push((module, e));
            }
        }
        failed
    }

    /// Run every `agent_revived` hook in order, before a removed agent's row
    /// comes back for a new enrollment. A failing holder stops the cascade and
    /// the enrollment: reviving the row beside a grant a holder could not drop
    /// would hand the removed device's grant to the new one.
    pub async fn agent_revived(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        machine_id: &str,
    ) -> anyhow::Result<()> {
        for (module, hook) in self.fleet_lifecycles() {
            hook.agent_revived(tenant_id, agent_id, machine_id)
                .await
                .map_err(|e| anyhow::anyhow!("{module}: agent_revived: {e}"))?;
        }
        Ok(())
    }

    /// Run every `agent_renamed` hook in order; the first holder that had a
    /// live record decides the outcome. A failing hook is an error for the
    /// caller to report — a rename that did not reach the mesh must not read
    /// as one that did.
    pub async fn agent_renamed(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        name: &str,
    ) -> anyhow::Result<RenamePropagation> {
        let mut outcome = RenamePropagation::NoLiveNode;
        for (module, hook) in self.fleet_lifecycles() {
            let out = hook
                .agent_renamed(tenant_id, agent_id, name)
                .await
                .map_err(|e| anyhow::anyhow!("{module}: agent_renamed: {e}"))?;
            if outcome == RenamePropagation::NoLiveNode {
                outcome = out;
            }
        }
        Ok(outcome)
    }

    /// The first holder that would lose work if the agent's socket were
    /// cycled, with its reason; `None` = every holder reads the agent idle.
    pub async fn agent_busy(&self, agent_id: ObjectId) -> Option<&'static str> {
        for (_, hook) in self.fleet_lifecycles() {
            if let Some(reason) = hook.agent_busy(agent_id).await {
                return Some(reason);
            }
        }
        None
    }

    /// FR-128 — the first holder's answer to [`FleetLifecycle::far_turn_udp`];
    /// `None` when no holder knows (no `network` mounted, or nothing
    /// measured).
    pub async fn far_turn_udp(
        &self,
        tenant_id: ObjectId,
        target: ObjectId,
        viewers: &[ObjectId],
    ) -> Option<bool> {
        for (_, hook) in self.fleet_lifecycles() {
            if let Some(verdict) = hook.far_turn_udp(tenant_id, target, viewers).await {
                return Some(verdict);
            }
        }
        None
    }

    /// FR-155 P1d — run every `agent_credentials_rotated` hook in order, once
    /// a rotation committed. The rotation is made whatever a module answers,
    /// so one that answers an error does not stop the others: every one
    /// runs, and the answer names each that failed, with its error, in order.
    pub async fn agent_credentials_rotated(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        generation: u32,
    ) -> Vec<(&'static str, anyhow::Error)> {
        let mut failed = Vec::new();
        for (module, hook) in self.fleet_lifecycles() {
            if let Err(e) = hook
                .agent_credentials_rotated(tenant_id, agent_id, generation)
                .await
            {
                failed.push((module, e));
            }
        }
        failed
    }

    /// FR-155 P1d — run every `end_below_generation` hook in order: how many
    /// connections they ended.
    pub fn end_below_generation(
        &self,
        tenant_id: ObjectId,
        agent_id: ObjectId,
        generation: u32,
    ) -> usize {
        self.fleet_lifecycles()
            .iter()
            .map(|(_, hook)| hook.end_below_generation(tenant_id, agent_id, generation))
            .sum()
    }

    /// Run every `tenant_archived` hook in order and sum what they did. A
    /// failing holder stops the cascade — the caller reports the error
    /// rather than an archive that silently left a pillar's state behind.
    pub async fn tenant_archived(
        &self,
        tenant_id: ObjectId,
        reason: &str,
    ) -> anyhow::Result<TenantArchived> {
        let mut total = TenantArchived::default();
        for (module, hook) in self.tenant_lifecycles() {
            let out = hook
                .tenant_archived(tenant_id, reason)
                .await
                .map_err(|e| anyhow::anyhow!("{module}: tenant_archived: {e}"))?;
            total.devices_revoked += out.devices_revoked;
            total.nodes_released += out.nodes_released;
            if total.block_quarantined.is_none() {
                total.block_quarantined = out.block_quarantined;
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::MODULES;

    #[test]
    fn hook_order_covers_every_module_exactly_once() {
        let mut sorted: Vec<&str> = HOOK_ORDER.to_vec();
        sorted.sort_unstable();
        let mut modules: Vec<&str> = MODULES.to_vec();
        modules.sort_unstable();
        assert_eq!(sorted, modules);
    }

    #[test]
    fn session_holders_run_before_lease_holders_before_the_record_owner() {
        let pos = |id: &str| HOOK_ORDER.iter().position(|m| *m == id).unwrap();
        assert!(pos("remote") < pos("network"));
        assert!(pos("network") < pos("fleet"));
    }

    struct Releases(&'static str);

    #[async_trait]
    impl FleetLifecycle for Releases {
        async fn agent_removed(
            &self,
            _tenant_id: ObjectId,
            _agent_id: ObjectId,
            _machine_id: &str,
            _reason: &str,
        ) -> anyhow::Result<Option<ReleasedLease>> {
            Ok(Some(ReleasedLease {
                overlay_ip: self.0.to_string(),
            }))
        }
    }

    struct Fails;

    #[async_trait]
    impl FleetLifecycle for Fails {
        async fn agent_removed(
            &self,
            _tenant_id: ObjectId,
            _agent_id: ObjectId,
            _machine_id: &str,
            _reason: &str,
        ) -> anyhow::Result<Option<ReleasedLease>> {
            anyhow::bail!("lease still held")
        }

        async fn agent_revived(
            &self,
            _tenant_id: ObjectId,
            _agent_id: ObjectId,
            _machine_id: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("policy store unreachable")
        }

        async fn agent_row_removed(
            &self,
            _tenant_id: ObjectId,
            _agent_id: ObjectId,
            _machine_id: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("node store unreachable")
        }
    }

    /// Records which holders were told an agent's row is gone, in order.
    struct AfterTheRow(&'static str, Arc<std::sync::Mutex<Vec<&'static str>>>);

    #[async_trait]
    impl FleetLifecycle for AfterTheRow {
        async fn agent_row_removed(
            &self,
            _tenant_id: ObjectId,
            _agent_id: ObjectId,
            _machine_id: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            self.1.lock().unwrap().push(self.0);
            Ok(())
        }
    }

    /// #4674 — after the row, every holder is told in hook order, and one that
    /// fails stops none of the others: the row is already gone. The answer
    /// names the holder that failed.
    #[tokio::test]
    async fn after_the_row_every_holder_runs_and_a_failing_one_stops_none() {
        let told = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reg = HookRegistry::default();
        reg.register(
            "fleet",
            Hooks {
                fleet: Some(Arc::new(AfterTheRow("fleet", told.clone()))),
                ..Default::default()
            },
        );
        reg.register(
            "network",
            Hooks {
                fleet: Some(Arc::new(AfterTheRow("network", told.clone()))),
                ..Default::default()
            },
        );
        reg.register(
            "remote",
            Hooks {
                fleet: Some(Arc::new(Fails)),
                ..Default::default()
            },
        );
        let failed = reg
            .agent_row_removed(ObjectId::new(), ObjectId::new(), "m", "test")
            .await;
        assert_eq!(*told.lock().unwrap(), vec!["network", "fleet"]);
        assert_eq!(failed.len(), 1, "one holder failed: {failed:?}");
        assert_eq!(failed[0].0, "remote");
        assert!(failed[0].1.to_string().contains("node store unreachable"));
    }

    /// Records which holders were asked to forget a revived agent, in order.
    struct Forgets(&'static str, Arc<std::sync::Mutex<Vec<&'static str>>>);

    #[async_trait]
    impl FleetLifecycle for Forgets {
        async fn agent_revived(
            &self,
            _tenant_id: ObjectId,
            _agent_id: ObjectId,
            _machine_id: &str,
        ) -> anyhow::Result<()> {
            self.1.lock().unwrap().push(self.0);
            Ok(())
        }
    }

    /// A revive asks every holder in hook order, and one that cannot drop
    /// what it holds stops the enrollment (named in the error).
    #[tokio::test]
    async fn a_revive_asks_every_holder_and_a_failing_one_stops_it() {
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reg = HookRegistry::default();
        reg.register(
            "fleet",
            Hooks {
                fleet: Some(Arc::new(Forgets("fleet", asked.clone()))),
                ..Default::default()
            },
        );
        reg.register(
            "network",
            Hooks {
                fleet: Some(Arc::new(Forgets("network", asked.clone()))),
                ..Default::default()
            },
        );
        reg.agent_revived(ObjectId::new(), ObjectId::new(), "m")
            .await
            .unwrap();
        assert_eq!(*asked.lock().unwrap(), vec!["network", "fleet"]);

        let failing = HookRegistry::default();
        failing.register(
            "network",
            Hooks {
                fleet: Some(Arc::new(Fails)),
                ..Default::default()
            },
        );
        let err = failing
            .agent_revived(ObjectId::new(), ObjectId::new(), "m")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("network: agent_revived"));
    }

    #[tokio::test]
    async fn hooks_run_in_hook_order_regardless_of_registration_order() {
        let reg = HookRegistry::default();
        reg.register(
            "fleet",
            Hooks {
                fleet: Some(Arc::new(Releases("from-fleet"))),
                ..Default::default()
            },
        );
        reg.register(
            "network",
            Hooks {
                fleet: Some(Arc::new(Releases("100.65.4.2"))),
                ..Default::default()
            },
        );
        assert_eq!(reg.registered(), vec!["network", "fleet"]);
        // network runs before fleet, so its lease is the cascade's answer.
        let out = reg
            .agent_removed(ObjectId::new(), ObjectId::new(), "m", "test")
            .await
            .unwrap();
        assert_eq!(out.map(|r| r.overlay_ip).as_deref(), Some("100.65.4.2"));
    }

    #[tokio::test]
    async fn a_failing_holder_stops_the_cascade() {
        let reg = HookRegistry::default();
        reg.register(
            "network",
            Hooks {
                fleet: Some(Arc::new(Fails)),
                ..Default::default()
            },
        );
        let err = reg
            .agent_removed(ObjectId::new(), ObjectId::new(), "m", "test")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("network: agent_removed"));
    }

    #[test]
    fn a_re_registration_replaces_the_first() {
        let reg = HookRegistry::default();
        reg.register("network", Hooks::default());
        reg.register("network", Hooks::default());
        assert_eq!(reg.registered(), vec!["network"]);
    }

    #[tokio::test]
    async fn an_empty_registry_is_a_no_op_cascade() {
        let reg = HookRegistry::default();
        let out = reg
            .agent_removed(ObjectId::new(), ObjectId::new(), "m", "test")
            .await
            .unwrap();
        assert!(out.is_none());
        assert!(
            reg.agent_row_removed(ObjectId::new(), ObjectId::new(), "m", "test")
                .await
                .is_empty()
        );
        reg.agent_revived(ObjectId::new(), ObjectId::new(), "m")
            .await
            .unwrap();
        assert_eq!(
            reg.agent_renamed(ObjectId::new(), ObjectId::new(), "n")
                .await
                .unwrap(),
            RenamePropagation::NoLiveNode
        );
        assert_eq!(
            reg.far_turn_udp(ObjectId::new(), ObjectId::new(), &[ObjectId::new()])
                .await,
            None,
            "FR-128: no holder means not measured"
        );
    }

    /// Records what a membership holder was told.
    #[derive(Default)]
    struct Withdraws(std::sync::Mutex<Vec<String>>);

    #[async_trait]
    impl MembershipLifecycle for Withdraws {
        async fn org_member_removed(&self, t: ObjectId, u: ObjectId) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(format!("org {t} {u}"));
            Ok(())
        }

        async fn room_member_removed(
            &self,
            t: ObjectId,
            r: ObjectId,
            u: ObjectId,
        ) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(format!("room {t} {r} {u}"));
            Ok(())
        }

        async fn room_removed(&self, t: ObjectId, r: ObjectId) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(format!("removed {t} {r}"));
            Ok(())
        }
    }

    struct FailsToWithdraw;

    #[async_trait]
    impl MembershipLifecycle for FailsToWithdraw {
        async fn room_member_removed(
            &self,
            _t: ObjectId,
            _r: ObjectId,
            _u: ObjectId,
        ) -> anyhow::Result<()> {
            anyhow::bail!("owner pod unreachable")
        }
    }

    /// The membership cascade reaches the holder with the ids it needs, a
    /// failing holder is named in the error, and a module that registers no
    /// membership hook (here a bare `Hooks::default()`) is skipped.
    #[tokio::test]
    async fn a_lost_membership_reaches_its_holders() {
        let reg = HookRegistry::default();
        let holder = Arc::new(Withdraws::default());
        reg.register(
            "conference",
            Hooks {
                membership: Some(holder.clone()),
                ..Default::default()
            },
        );
        reg.register("fleet", Hooks::default());
        let (t, r, u) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        reg.org_member_removed(t, u).await.unwrap();
        reg.room_member_removed(t, r, u).await.unwrap();
        assert_eq!(
            *holder.0.lock().unwrap(),
            vec![format!("org {t} {u}"), format!("room {t} {r} {u}")]
        );

        reg.register(
            "conference",
            Hooks {
                membership: Some(Arc::new(FailsToWithdraw)),
                ..Default::default()
            },
        );
        let err = reg.room_member_removed(t, r, u).await.unwrap_err();
        assert!(err.to_string().contains("conference: room_member_removed"));
        // The default body withdraws nothing and succeeds.
        reg.org_member_removed(t, u).await.unwrap();
        reg.room_removed(t, r).await.unwrap();
    }

    /// A deleted room reaches its holders with the org and the room, and a
    /// module that registers no membership hook is skipped.
    #[tokio::test]
    async fn a_deleted_room_reaches_its_holders() {
        let reg = HookRegistry::default();
        let holder = Arc::new(Withdraws::default());
        reg.register(
            "conference",
            Hooks {
                membership: Some(holder.clone()),
                ..Default::default()
            },
        );
        reg.register("chat", Hooks::default());
        let (t, r) = (ObjectId::new(), ObjectId::new());
        reg.room_removed(t, r).await.unwrap();
        assert_eq!(*holder.0.lock().unwrap(), vec![format!("removed {t} {r}")]);
    }

    struct FailsToEnd(&'static str);

    #[async_trait]
    impl MembershipLifecycle for FailsToEnd {
        async fn room_removed(&self, _t: ObjectId, _r: ObjectId) -> anyhow::Result<()> {
            anyhow::bail!("{}", self.0)
        }
    }

    /// The room is gone whatever a holder answers, so a holder that fails to
    /// end what the room held does not stop the holders after it: each runs,
    /// and the error names every failure, the first first.
    #[tokio::test]
    async fn a_holder_that_fails_a_deleted_room_does_not_stop_the_others() {
        let reg = HookRegistry::default();
        let holder = Arc::new(Withdraws::default());
        reg.register(
            "network",
            Hooks {
                membership: Some(Arc::new(FailsToEnd("first"))),
                ..Default::default()
            },
        );
        reg.register(
            "conference",
            Hooks {
                membership: Some(Arc::new(FailsToEnd("owner pod unreachable"))),
                ..Default::default()
            },
        );
        reg.register(
            "chat",
            Hooks {
                membership: Some(holder.clone()),
                ..Default::default()
            },
        );
        let (t, r) = (ObjectId::new(), ObjectId::new());
        let err = reg.room_removed(t, r).await.unwrap_err().to_string();
        assert_eq!(
            *holder.0.lock().unwrap(),
            vec![format!("removed {t} {r}")],
            "the holder after the failing ones was not told"
        );
        assert_eq!(
            err,
            "network: room_removed: first; conference: room_removed: owner pod unreachable"
        );
    }

    struct FarTurn(Option<bool>);

    #[async_trait]
    impl FleetLifecycle for FarTurn {
        async fn far_turn_udp(&self, _t: ObjectId, _a: ObjectId, _v: &[ObjectId]) -> Option<bool> {
            self.0
        }
    }

    /// FR-128 — the first holder with an answer gives it, in hook order; a
    /// holder that does not know (`None`, the default) is skipped, never read
    /// as "dead".
    #[tokio::test]
    async fn far_turn_udp_is_the_first_holder_that_knows() {
        let reg = HookRegistry::default();
        reg.register(
            "remote",
            Hooks {
                fleet: Some(Arc::new(FarTurn(None))),
                ..Default::default()
            },
        );
        reg.register(
            "network",
            Hooks {
                fleet: Some(Arc::new(FarTurn(Some(false)))),
                ..Default::default()
            },
        );
        let ids = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        assert_eq!(reg.far_turn_udp(ids.0, ids.1, &[ids.2]).await, Some(false));
    }
}
