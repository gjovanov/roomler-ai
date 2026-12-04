// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 — the hub's half of "a person's access ends with their membership
//! or their right" (`docs/fr/FR-163-access-ends-with-membership.md`). The
//! remote module decides who may hold a session; the hub lists the
//! sessions and ends the ones it is told to.
//!
//! * **The holders** ([`Hub::access_holders`]): every session this hub holds
//!   that a person controls as a member, in any phase, a held one included.
//!   An external session (FR-52) is not one: it has gates of its own. They are
//!   collected before anything is read, so no guard is held while the remote
//!   module reads the database.
//! * **The end** ([`Hub::end_for_access`]): the session leaves the hub only
//!   while it still names the same controller and the same device, checked
//!   under the shard's lock (`remove_if`). Then it ends as every session this
//!   hub holds ends ([`Hub::end_removed`]): its slot back, both ends told
//!   `rc:terminate` with `admin_terminated` and the limit
//!   [`LIMIT_ACCESS_ENDED`], and the end written fenced at the number this hub
//!   holds, so a session another pod resumed is that pod's to end.
//! * **Fleet RPC calls** (P2): every caller parked here on its command's
//!   `rc:rpc.result` ([`Hub::exec_holders`]), and the end of one that
//!   fleet's decision refuses ([`Hub::end_exec_for_access`]). The end and the
//!   device's answer each take the waiter out under the shard's lock, so
//!   whichever comes first answers the caller, and only it.

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::{EndReason, ExecDenyReason, ExecOutcome};

use super::{EndWrite, ExecCall, Hub, StartedExec};

/// The `limit` an access end names, beside the reason `admin_terminated`, on
/// both ends' `rc:terminate` and in the audit's `session_ended`: what tells
/// this end from an admin's. A device only logs a limit, and a viewer that
/// does not know it shows the reason's own words. Wire-stable, do not reword.
pub const LIMIT_ACCESS_ENDED: &str = "access_ended";

/// One session as the access decision reads it: who controls it, on which
/// device of which org.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessHolder {
    pub session_id: ObjectId,
    pub agent_id: ObjectId,
    pub tenant_id: ObjectId,
    pub controller_user_id: ObjectId,
}

impl Hub {
    /// FR-163 — every session this hub holds that a person controls as a
    /// member: all but the external ones, in any phase. Only those of
    /// `tenant_id`'s devices when it is `Some`.
    pub fn access_holders(&self, tenant_id: Option<ObjectId>) -> Vec<AccessHolder> {
        self.inner
            .sessions
            .iter()
            .filter_map(|e| {
                let s = e.value().lock();
                let in_scope = tenant_id.is_none_or(|t| t == s.tenant_id);
                (!s.external && in_scope).then(|| AccessHolder {
                    session_id: *e.key(),
                    agent_id: s.agent_id,
                    tenant_id: s.tenant_id,
                    controller_user_id: s.controller_user_id,
                })
            })
            .collect()
    }

    /// FR-163 — end `holder`'s session, whose controller the remote module's
    /// decision does not admit, when this hub holds it for that person on
    /// that device. `true` when it ended here.
    pub fn end_for_access(&self, holder: &AccessHolder) -> bool {
        let Some((_, arc)) = self.inner.sessions.remove_if(&holder.session_id, |_, arc| {
            let s = arc.lock();
            s.controller_user_id == holder.controller_user_id && s.agent_id == holder.agent_id
        }) else {
            return false;
        };
        self.end_removed(
            holder.session_id,
            &arc,
            EndReason::AdminTerminated,
            Some(LIMIT_ACCESS_ENDED),
            EndWrite::Own,
        );
        true
    }

    /// FR-163 P2 — every Fleet RPC caller parked on this hub: who asked, on
    /// which device of which org, and whether the device's SYSTEM service
    /// runs the command. Only those of `tenant_id`'s devices when it is
    /// `Some`. Collected before anything is read, so no guard is held while
    /// fleet reads the database.
    pub fn exec_holders(&self, tenant_id: Option<ObjectId>) -> Vec<ExecHolder> {
        self.inner
            .exec_waiters
            .0
            .iter()
            .filter(|e| tenant_id.is_none_or(|t| t == e.value().call.tenant_id))
            .map(|e| {
                let call = e.value().call;
                ExecHolder {
                    request_id: e.key().clone(),
                    agent_id: call.agent_id,
                    tenant_id: call.tenant_id,
                    user_id: call.user_id,
                    via_service: call.via_service,
                }
            })
            .collect()
    }

    /// FR-163 P2 — answer `holder`'s caller with `reason`, when its waiter is
    /// still parked here for that person on that device. The check and the
    /// removal are one step (`remove_if`, under the shard's lock), as the
    /// device's answer takes it ([`Hub::deliver_exec_result`]): whichever
    /// takes the waiter answers the caller, and the other finds nothing.
    /// `true` when it took it, so the caller of this end goes on to end the
    /// command on the device.
    pub fn end_exec_for_access(&self, holder: &ExecHolder, reason: ExecDenyReason) -> bool {
        let Some((_, waiter)) = self
            .inner
            .exec_waiters
            .0
            .remove_if(&holder.request_id, |_, w| {
                w.call.agent_id == holder.agent_id && w.call.user_id == holder.user_id
            })
        else {
            return false;
        };
        // A caller that left meanwhile is not there to read it; the command
        // still ends on the device.
        let _ = waiter.tx.send(ExecAnswer::Ended(reason));
        true
    }

    /// FR-163 P2 — park `started`'s caller again on its request, for the same
    /// person on the same device of the same org, the device's SYSTEM service
    /// running the command: a caller that waits on the row once the service
    /// claimed the command and the worker's answer took the first waiter
    /// ([`crate::exec_service::await_service_result`]). Every later pass
    /// lists the call ([`Self::exec_holders`]) and can end it, and the row's
    /// result takes this waiter as it takes the first. `started`'s guard,
    /// keyed by the same request, removes it on every exit.
    pub fn park_service_exec_again(
        &self,
        started: &mut StartedExec,
        agent_id: ObjectId,
        tenant_id: ObjectId,
        user_id: ObjectId,
    ) {
        let call = ExecCall::new(agent_id, tenant_id, user_id, true);
        started.rx = self
            .inner
            .exec_waiters
            .park(started._guard.request_id.clone(), call);
    }
}

/// FR-163 P2 — one Fleet RPC call in flight, as the access decision reads
/// it: who asked, on which device of which org.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecHolder {
    pub request_id: String,
    pub agent_id: ObjectId,
    pub tenant_id: ObjectId,
    pub user_id: ObjectId,
    /// The device's SYSTEM service runs the command (FR-94): its pending row
    /// is withdrawn too when the call ends.
    pub via_service: bool,
}

/// What a caller parked on its command's `rc:rpc.result` is answered with.
#[derive(Debug)]
pub enum ExecAnswer {
    /// The device's answer.
    Result(ExecOutcome),
    /// FR-163 P2 — the person's access to the device ended while the caller
    /// waited ([`Hub::end_exec_for_access`]): the reason the call is refused
    /// with.
    Ended(ExecDenyReason),
}
