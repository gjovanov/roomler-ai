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

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::EndReason;

use super::{EndWrite, Hub};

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
}
