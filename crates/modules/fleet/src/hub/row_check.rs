// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4704 — the hub's half of a pod's round over the rows of the device
//! sockets it holds (`crate::generation_check`).
//!
//! * **The entries** ([`Hub::held_entries`]): each connection this pod holds,
//!   with its channel, collected before the round reads the rows, so no guard
//!   is held while it reads.
//! * **The end** ([`Hub::end_for_its_row`]): the round read the device's row
//!   removed or quarantined, or two of its reads in a row did not return it.
//!   The entry leaves the hub only while it holds the same connection,
//!   checked under the shard's lock (`remove_if` on the channel's identity,
//!   as [`Hub::end_refused_registration`] does), so a connection registered
//!   after the read is left alone. Then the step a removal's kick runs
//!   ([`Hub::end_within_the_bound`]): the connection's `ServerEnded`, the end
//!   of the device's sessions, and its cancel once [`REMOVED_CLOSE_WITHIN`]
//!   has passed, with the reason the row read, so the disconnect line reads
//!   `by=removed` or `by=quarantined`. The goodbye the round chose is queued
//!   on the connection in the same call.

use bson::oid::ObjectId;
use roomler_ai_remote_control::signaling::{AgentCloseReason, ServerMsg};
use tracing::{info, warn};

use super::{
    CancelReason, ClientTx, ConnectedAgent, Hub, KickOutcome, REMOVED_CLOSE_WITHIN, ptr_eq,
};

/// The text of the goodbye a removal queues on the device's connection
/// (#2267): the kick's ([`Hub::kick_removed_agent`]), and a pod's round's for
/// a row it reads removed or does not read twice in a row
/// ([`removed_goodbye`]).
pub const REMOVED_GOODBYE: &str = "This device was removed from its organization. Re-enrol it \
     with a fresh enrollment token from the admin UI (`roomlerd re-enroll --token <jwt>`).";

/// `rc:goodbye AgentDeleted` with [`REMOVED_GOODBYE`]: the daemon stops on it
/// exactly as it does at a refused connection (exit 7).
pub fn removed_goodbye() -> ServerMsg {
    ServerMsg::Goodbye {
        reason: AgentCloseReason::AgentDeleted,
        message: REMOVED_GOODBYE.into(),
    }
}

/// One connection this pod holds, as the round reads it.
#[derive(Debug, Clone)]
pub struct HeldEntry {
    pub agent_id: ObjectId,
    pub tenant_id: ObjectId,
    /// The generation the connection was admitted under (FR-155).
    pub generation: u32,
    /// The connection's channel: its identity at the end.
    pub tx: ClientTx,
}

impl Hub {
    /// #4704 — each connection on this pod. Collected before it returns, so
    /// the caller holds no guard: the round awaits a read next.
    pub fn held_entries(&self) -> Vec<HeldEntry> {
        self.inner
            .agents
            .iter()
            .map(|a| HeldEntry {
                agent_id: a.agent_id,
                tenant_id: a.tenant_id,
                generation: a.generation,
                tx: a.tx.clone(),
            })
            .collect()
    }

    /// #4704 — end the connection whose channel is `tx`, for what its
    /// device's row reads: `reason` is [`CancelReason::Removed`] or
    /// [`CancelReason::Quarantined`]. The entry leaves the hub only while it
    /// holds that connection, checked under the shard's lock, so a newer
    /// connection of the device is never ended by it
    /// ([`KickOutcome::NotRegistered`]). `goodbye`, when given, is queued on
    /// the connection in the same call, behind whatever was queued to it
    /// before. Told or not, the connection ends within
    /// [`REMOVED_CLOSE_WITHIN`].
    pub fn end_for_its_row(
        &self,
        agent_id: ObjectId,
        tx: &ClientTx,
        reason: CancelReason,
        goodbye: Option<ServerMsg>,
    ) -> KickOutcome {
        let Some((_, entry)) = self
            .inner
            .agents
            .remove_if(&agent_id, |_, a| ptr_eq(&a.tx, tx))
        else {
            return KickOutcome::NotRegistered;
        };
        info!("agent {} offline (row {})", agent_id, reason.label());
        self.end_within_the_bound(agent_id, &entry, reason);
        let Some(msg) = goodbye else {
            return KickOutcome::NotTold;
        };
        match entry.tx.try_send(msg) {
            Ok(()) => KickOutcome::Told,
            Err(e) => {
                warn!(
                    %agent_id, %e, by = reason.label(),
                    within_s = REMOVED_CLOSE_WITHIN.as_secs(),
                    "device's goodbye not queued; its socket ends within the bound"
                );
                KickOutcome::GoodbyeLost
            }
        }
    }

    /// The step a removal's kick and a pod's round share, for an entry
    /// already out of the hub. The connection's `ServerEnded` is set before
    /// anything else reaches it, so what its arms send from here on, and its
    /// teardown, carry an end the server decided. Then the device's sessions
    /// end, none of them detached for a resume. Then the bound: once
    /// [`REMOVED_CLOSE_WITHIN`] has passed, the connection's cancel fires
    /// with `reason`, and the socket's teardown runs. The timer holds that
    /// connection's cancel and nothing else, so a connection the device opens
    /// later, with a cancel of its own, is never its to end.
    pub(super) fn end_within_the_bound(
        &self,
        agent_id: ObjectId,
        entry: &ConnectedAgent,
        reason: CancelReason,
    ) {
        entry.cancel.server_ended.set();
        self.end_agent_sessions(agent_id);
        // `notify_one` latches a permit for a loop that is mid-dispatch; on a
        // connection that already ended, nobody reads it.
        let cancel = entry.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(REMOVED_CLOSE_WITHIN).await;
            cancel.set_reason(reason);
            cancel.notify_one();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::AgentCancel;
    use super::*;

    /// Each reason a trigger records reads back as itself, and a value no
    /// trigger records reads `None` (`by=unknown`).
    #[test]
    fn every_cancel_reason_reads_back_as_the_one_recorded() {
        for (at, reason) in CancelReason::ALL.into_iter().enumerate() {
            assert_eq!(reason as usize, at + 1, "{reason:?}: in discriminant order");
            let cancel = AgentCancel::default();
            cancel.set_reason(reason);
            assert_eq!(cancel.reason(), Some(reason));
        }
        assert_eq!(AgentCancel::default().reason(), None, "nothing recorded");
        let past = u8::try_from(CancelReason::ALL.len() + 1).unwrap();
        assert_eq!(CancelReason::from_u8(past), None);
        assert_eq!(CancelReason::Quarantined.label(), "quarantined");
    }
}
