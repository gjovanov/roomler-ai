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
//! * **Roomler SSH grants** (P2): the devices connected here that end a
//!   grant's sessions on `rc:ssh.revoke` ([`Hub::ssh_revoke_devices`]), and
//!   the frame the network module's decision sends one
//!   ([`Hub::tell_ssh_revoke`]): a grant the device's worker holds once per
//!   connection, the send and the connection's memory of it one step under
//!   the entry's lock, and a grant its SYSTEM service holds at every pass
//!   that refuses it.
//! * **A forward's flows** (P2): whether a connection ends one flow of a
//!   tunnel session on `rc:tunnel.tcp.end` / `rc:tunnel.udp.end`
//!   ([`Hub::agent_ends_flows`]), and the frame the network module's decision
//!   sends it ([`Hub::tell_flow_end`]): a flow once per connection, the send
//!   and the connection's memory of it one step under the entry's lock.

use std::borrow::Borrow;
use std::collections::{HashSet, VecDeque};
use std::hash::Hash;

use bson::oid::ObjectId;
use roomler_ai_remote_control::error::{Error, Result};
use roomler_ai_remote_control::models::{EndReason, ExecDenyReason, ExecOutcome};
use roomler_ai_remote_control::signaling::ServerMsg;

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

    /// FR-163 P2 — record whether this connection ends a grant's sessions on
    /// `rc:ssh.revoke` (`ssh-revoke`): at registration, and again at each caps
    /// announcement. The device reads its switch at each announcement, and the
    /// switch changes only with the daemon's environment or config, so at a
    /// restart. Equality-matched by the caller: `ssh` is its prefix.
    pub fn set_agent_ssh_revoke(&self, agent_id: ObjectId, revokes: bool) {
        if let Some(mut entry) = self.inner.agents.get_mut(&agent_id) {
            entry.ssh_revoke.revokes = revokes;
        }
    }

    /// FR-163 P2 — the devices connected to this hub that advertise
    /// `ssh-revoke`, of `tenant_id` when it is `Some`. A device without the
    /// word is not listed: a pass reads nothing for it and sends it nothing.
    pub fn ssh_revoke_devices(&self, tenant_id: Option<ObjectId>) -> Vec<SshRevokeDevice> {
        self.inner
            .agents
            .iter()
            .filter(|e| e.ssh_revoke.revokes && tenant_id.is_none_or(|t| t == e.tenant_id))
            .map(|e| SshRevokeDevice {
                agent_id: *e.key(),
                tenant_id: e.tenant_id,
            })
            .collect()
    }

    /// FR-163 P2 — tell `agent_id`'s connection, a device of `tenant_id`, to
    /// end the sessions of grants, in one `rc:ssh.revoke`: each of
    /// `once_per_connection` it was not told yet, and each of `every_call`
    /// whether it was or not.
    ///
    /// A grant the device's worker holds goes in `once_per_connection`: the
    /// worker ends it in its own tables, so the connection is told it once
    /// (D8). The send and the connection's memory of it are one step under
    /// the entry's lock, so two passes at once tell such a grant once, and
    /// one whose send failed is not remembered and is told at the next pass.
    /// A grant the device's SYSTEM service holds goes in `every_call`: it is
    /// named at every pass that refuses it and never remembered, so the service
    /// ends it within one re-check period of the pass that refuses it, while
    /// the device stays connected and its SYSTEM service answers it.
    ///
    /// A device of another org, or one without the word, is sent nothing.
    /// Returns the grants this call told, `once_per_connection`'s first, each
    /// in the order given.
    pub fn tell_ssh_revoke(
        &self,
        agent_id: ObjectId,
        tenant_id: ObjectId,
        once_per_connection: &[String],
        every_call: &[String],
    ) -> Result<Vec<String>> {
        let mut entry = self
            .inner
            .agents
            .get_mut(&agent_id)
            .ok_or_else(|| Error::AgentOffline(agent_id.to_hex()))?;
        if entry.tenant_id != tenant_id || !entry.ssh_revoke.revokes {
            return Ok(Vec::new());
        }
        let mut seen = HashSet::new();
        let fresh: Vec<String> = once_per_connection
            .iter()
            .filter(|id| !entry.ssh_revoke.told.contains(id.as_str()) && seen.insert(id.as_str()))
            .cloned()
            .collect();
        let again: Vec<String> = every_call
            .iter()
            .filter(|id| seen.insert(id.as_str()))
            .cloned()
            .collect();
        if fresh.is_empty() && again.is_empty() {
            return Ok(Vec::new());
        }
        let mut told = fresh.clone();
        told.extend(again);
        entry
            .tx
            .try_send(ServerMsg::SshRevoke {
                grant_ids: told.clone(),
            })
            .map_err(|e| match e {
                tokio::sync::mpsc::error::TrySendError::Full(_) => Error::SendFailed,
                tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                    Error::AgentOffline(agent_id.to_hex())
                }
            })?;
        for id in fresh {
            entry.ssh_revoke.told.remember(id);
        }
        Ok(told)
    }

    /// FR-163 P2 — record whether this connection ends one flow of a tunnel
    /// session on `rc:tunnel.tcp.end` / `rc:tunnel.udp.end`
    /// (`tunnel-flow-end`): at registration, and again at each caps
    /// announcement, as [`Self::set_agent_ssh_revoke`] records its word.
    /// Equality-matched by the caller.
    pub fn set_agent_flow_end(&self, agent_id: ObjectId, ends: bool) {
        if let Some(mut entry) = self.inner.agents.get_mut(&agent_id) {
            entry.flow_end.ends = ends;
        }
    }

    /// FR-163 P2 — whether `agent_id`'s connection to this hub advertises
    /// `tunnel-flow-end`. `false` while it is not connected here.
    pub fn agent_ends_flows(&self, agent_id: ObjectId) -> bool {
        self.inner
            .agents
            .get(&agent_id)
            .is_some_and(|entry| entry.flow_end.ends)
    }

    /// FR-163 P2 — tell `agent_id`'s connection, a device of `tenant_id`, to
    /// end one flow (`rc:tunnel.tcp.end` / `rc:tunnel.udp.end`), once per
    /// connection (D8): the send and the connection's memory of it are one
    /// step under the entry's lock, so two passes at once tell a flow once,
    /// and one whose send failed is not remembered and is told at the next
    /// pass. A device's next connection is told again. A device of another
    /// org, or one without the word, is sent nothing ([`FlowTold::NoVerb`]).
    /// `Err` when the device is not connected here or its queue is full.
    pub fn tell_flow_end(
        &self,
        agent_id: ObjectId,
        tenant_id: ObjectId,
        flow: FlowKey,
    ) -> Result<FlowTold> {
        let mut entry = self
            .inner
            .agents
            .get_mut(&agent_id)
            .ok_or_else(|| Error::AgentOffline(agent_id.to_hex()))?;
        if entry.tenant_id != tenant_id || !entry.flow_end.ends {
            return Ok(FlowTold::NoVerb);
        }
        if entry.flow_end.told.contains(&flow) {
            return Ok(FlowTold::AlreadyTold);
        }
        entry.tx.try_send(flow.end_msg()).map_err(|e| match e {
            tokio::sync::mpsc::error::TrySendError::Full(_) => Error::SendFailed,
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                Error::AgentOffline(agent_id.to_hex())
            }
        })?;
        entry.flow_end.told.remember(flow);
        Ok(FlowTold::Sent)
    }
}

/// FR-163 P2 — the most grants, and the most flows, one connection's memory
/// of what it was told holds ([`Hub::tell_ssh_revoke`],
/// [`Hub::tell_flow_end`]). When it is full the oldest is forgotten first,
/// and a forgotten grant or flow may be told again, which the device takes as
/// it took the first (its revoke and its flow end are idempotent). A grant id
/// is 24 bytes and a flow 17, so this is at most about 100 KiB of each on a
/// connection, and gone with it.
pub const TOLD_PER_CONNECTION: usize = 4096;

/// FR-163 P2 — a connection's half of the SSH access end: whether it ends a
/// grant's sessions on `rc:ssh.revoke`, and the grants it was told to end.
#[derive(Debug, Default)]
pub struct SshRevokeConn {
    /// The connection advertises `ssh-revoke` ([`Hub::set_agent_ssh_revoke`]).
    pub revokes: bool,
    /// The grants this connection was told to end ([`Hub::tell_ssh_revoke`]).
    /// It lives in the hub entry, which is built for each connection, so a
    /// device's next connection starts with none and is told again (FR-163
    /// D8).
    pub told: ToldGrants,
}

/// FR-163 P2 — what one connection was told to end, oldest first, at most
/// [`TOLD_PER_CONNECTION`]: grant ids ([`ToldGrants`]) or flows
/// ([`ToldFlows`]).
#[derive(Debug)]
pub struct Told<K> {
    order: VecDeque<K>,
    ids: HashSet<K>,
}

impl<K> Default for Told<K> {
    fn default() -> Self {
        Self {
            order: VecDeque::new(),
            ids: HashSet::new(),
        }
    }
}

impl<K: Clone + Eq + Hash> Told<K> {
    /// Was the connection told `key`, and does it still remember it?
    pub fn contains<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.ids.contains(key)
    }

    /// Remember `key`; a full memory forgets its oldest first.
    fn remember(&mut self, key: K) {
        if self.ids.contains(&key) {
            return;
        }
        if self.order.len() >= TOLD_PER_CONNECTION
            && let Some(oldest) = self.order.pop_front()
        {
            self.ids.remove(&oldest);
        }
        self.ids.insert(key.clone());
        self.order.push_back(key);
    }
}

/// FR-163 P2 — the grant ids a connection was told to end on
/// `rc:ssh.revoke`.
pub type ToldGrants = Told<String>;

/// FR-163 P2 — the flows a connection was told to end on
/// `rc:tunnel.tcp.end` / `rc:tunnel.udp.end`.
pub type ToldFlows = Told<FlowKey>;

/// FR-163 P2 — one flow of a tunnel session, as a flow end names it: the
/// session, the flow id the session's origin chose, and the protocol (a TCP
/// and a UDP flow may share an id).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FlowKey {
    pub session_id: ObjectId,
    pub flow_id: u32,
    pub udp: bool,
}

impl FlowKey {
    /// The frame that tells a device to end this flow.
    pub fn end_msg(self) -> ServerMsg {
        let (session_id, flow_id) = (self.session_id, self.flow_id);
        if self.udp {
            ServerMsg::UdpFlowEnd {
                session_id,
                flow_id,
            }
        } else {
            ServerMsg::TcpFlowEnd {
                session_id,
                flow_id,
            }
        }
    }
}

/// FR-163 P2 — a connection's half of a forward's flow end: whether it ends
/// one flow of a tunnel session on `rc:tunnel.tcp.end` /
/// `rc:tunnel.udp.end`, and the flows it was told to end.
#[derive(Debug, Default)]
pub struct FlowEndConn {
    /// The connection advertises `tunnel-flow-end`
    /// ([`Hub::set_agent_flow_end`]).
    pub ends: bool,
    /// The flows this connection was told to end ([`Hub::tell_flow_end`]).
    /// It lives in the hub entry, which is built for each connection, so a
    /// device's next connection starts with none and is told again (FR-163
    /// D8).
    pub told: ToldFlows,
}

/// FR-163 P2 — what [`Hub::tell_flow_end`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowTold {
    /// The frame was queued on the connection.
    Sent,
    /// This connection was told already: nothing was sent.
    AlreadyTold,
    /// The connection does not advertise `tunnel-flow-end`, or names another
    /// org: nothing was sent.
    NoVerb,
}

/// FR-163 P2 — a device connected to this hub that advertises `ssh-revoke`
/// ([`Hub::ssh_revoke_devices`]), and its org.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SshRevokeDevice {
    pub agent_id: ObjectId,
    pub tenant_id: ObjectId,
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

#[cfg(test)]
mod tests {
    use roomler_ai_remote_control::audit::AuditSink;
    use roomler_ai_remote_control::models::OsKind;
    use tokio::sync::mpsc;

    use super::*;

    async fn hub() -> Hub {
        // The client connects lazily, and nothing here writes the audit.
        let client = mongodb::Client::with_uri_str("mongodb://localhost:27017")
            .await
            .expect("a client for tests");
        let (audit, _task) = AuditSink::spawn(client.database("rc_test"));
        Hub::new(audit, None)
    }

    fn grant(n: u8) -> String {
        format!("{n:024x}")
    }

    /// The next `rc:ssh.revoke` on a connection's queue, past anything else
    /// the registration put there; `None` when there is none.
    fn next_revoke(rx: &mut mpsc::Receiver<ServerMsg>) -> Option<Vec<String>> {
        while let Ok(msg) = rx.try_recv() {
            if let ServerMsg::SshRevoke { grant_ids } = msg {
                return Some(grant_ids);
            }
        }
        None
    }

    /// Each grant is told once per connection, a copy within one call is
    /// told once, and a new connection of the device is told again. A device
    /// without the word, or named with another org, is sent nothing.
    #[tokio::test]
    async fn a_grant_is_told_once_per_connection() {
        let hub = hub().await;
        let (agent, tenant, owner) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        let (a, b, c) = (grant(1), grant(2), grant(3));
        let (_tx, _cancel, mut rx) =
            hub.register_agent(agent, tenant, owner, OsKind::Linux, 1, false, false);

        assert!(hub.ssh_revoke_devices(None).is_empty());
        assert!(
            hub.tell_ssh_revoke(agent, tenant, std::slice::from_ref(&a), &[])
                .unwrap()
                .is_empty()
        );
        assert_eq!(next_revoke(&mut rx), None, "a device without the word");

        hub.set_agent_ssh_revoke(agent, true);
        let first = hub.ssh_revoke_devices(Some(tenant));
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].agent_id, first[0].tenant_id), (agent, tenant));
        assert!(hub.ssh_revoke_devices(Some(ObjectId::new())).is_empty());
        assert!(
            hub.tell_ssh_revoke(agent, ObjectId::new(), &[], std::slice::from_ref(&a))
                .unwrap()
                .is_empty()
        );
        assert_eq!(next_revoke(&mut rx), None, "named with another org");

        let told = hub
            .tell_ssh_revoke(agent, tenant, &[a.clone(), b.clone(), a.clone()], &[])
            .unwrap();
        assert_eq!(told, vec![a.clone(), b.clone()]);
        assert_eq!(next_revoke(&mut rx), Some(vec![a.clone(), b.clone()]));
        let told = hub
            .tell_ssh_revoke(agent, tenant, &[a.clone(), b.clone(), c.clone()], &[])
            .unwrap();
        assert_eq!(told, vec![c.clone()], "told once on this connection");
        assert_eq!(next_revoke(&mut rx), Some(vec![c.clone()]));
        assert!(
            hub.tell_ssh_revoke(agent, tenant, &[a.clone(), b.clone(), c.clone()], &[])
                .unwrap()
                .is_empty()
        );
        assert_eq!(next_revoke(&mut rx), None);

        let (_tx2, _cancel2, mut rx2) =
            hub.register_agent(agent, tenant, owner, OsKind::Linux, 1, false, false);
        hub.set_agent_ssh_revoke(agent, true);
        assert_eq!(
            hub.ssh_revoke_devices(Some(tenant)),
            first,
            "the device, on its new connection"
        );
        let told = hub
            .tell_ssh_revoke(agent, tenant, &[a.clone(), b.clone(), c.clone()], &[])
            .unwrap();
        assert_eq!(told, vec![a.clone(), b.clone(), c.clone()], "told again");
        assert_eq!(next_revoke(&mut rx2), Some(vec![a, b, c]));

        hub.set_agent_ssh_revoke(agent, false);
        assert!(
            hub.ssh_revoke_devices(None).is_empty(),
            "the word withdrawn"
        );
    }

    /// A send that fails remembers nothing, so the grant is told once the
    /// connection's queue has room.
    #[tokio::test]
    async fn a_grant_whose_send_failed_is_told_at_the_next_pass() {
        let hub = hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let (_tx, _cancel, mut rx) = hub.register_agent(
            agent,
            tenant,
            ObjectId::new(),
            OsKind::Linux,
            1,
            false,
            false,
        );
        hub.set_agent_ssh_revoke(agent, true);
        while hub.send_to_agent(agent, ServerMsg::Pong { id: 0 }).is_ok() {}
        assert!(matches!(
            hub.tell_ssh_revoke(agent, tenant, &[grant(1)], &[]),
            Err(Error::SendFailed)
        ));
        let _ = rx.try_recv();
        assert_eq!(
            hub.tell_ssh_revoke(agent, tenant, &[grant(1)], &[])
                .unwrap(),
            vec![grant(1)]
        );
    }

    /// On one connection, a grant the device's SYSTEM service holds is told
    /// at every call and never remembered, and a grant the worker holds is
    /// told once.
    #[tokio::test]
    async fn on_one_connection_a_service_grant_is_told_at_every_call_and_a_worker_grant_once() {
        let hub = hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let (_tx, _cancel, mut rx) = hub.register_agent(
            agent,
            tenant,
            ObjectId::new(),
            OsKind::Windows,
            1,
            false,
            false,
        );
        hub.set_agent_ssh_revoke(agent, true);
        let (worker, service) = (grant(1), grant(2));
        let workers = std::slice::from_ref(&worker);
        let services = std::slice::from_ref(&service);

        let told = hub
            .tell_ssh_revoke(agent, tenant, workers, services)
            .unwrap();
        assert_eq!(told, vec![worker.clone(), service.clone()]);
        assert_eq!(next_revoke(&mut rx), Some(told));
        for pass in 2..=3 {
            let told = hub
                .tell_ssh_revoke(agent, tenant, workers, services)
                .unwrap();
            assert_eq!(
                told,
                vec![service.clone()],
                "pass {pass}: the service's grant again, and the worker's not"
            );
            assert_eq!(next_revoke(&mut rx), Some(told));
        }
        let entry = hub.inner.agents.get(&agent).unwrap();
        assert!(entry.ssh_revoke.told.contains(&worker));
        assert!(
            !entry.ssh_revoke.told.contains(&service),
            "the service's grant is not remembered"
        );
    }

    /// The next flow end on a connection's queue, past anything else the
    /// registration put there; `None` when there is none.
    fn next_flow_end(rx: &mut mpsc::Receiver<ServerMsg>) -> Option<FlowKey> {
        while let Ok(msg) = rx.try_recv() {
            match msg {
                ServerMsg::TcpFlowEnd {
                    session_id,
                    flow_id,
                } => {
                    return Some(FlowKey {
                        session_id,
                        flow_id,
                        udp: false,
                    });
                }
                ServerMsg::UdpFlowEnd {
                    session_id,
                    flow_id,
                } => {
                    return Some(FlowKey {
                        session_id,
                        flow_id,
                        udp: true,
                    });
                }
                _ => {}
            }
        }
        None
    }

    /// FR-163 P2 — each flow is told once per connection, a TCP and a UDP
    /// flow of one id each in its own frame, and a new connection of the
    /// device is told again. A device without the word, or named with another
    /// org, is sent nothing; one not connected here is an error.
    #[tokio::test]
    async fn a_flow_is_told_once_per_connection() {
        let hub = hub().await;
        let (agent, tenant, owner) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        let session_id = ObjectId::new();
        let tcp = FlowKey {
            session_id,
            flow_id: 7,
            udp: false,
        };
        let udp = FlowKey { udp: true, ..tcp };

        assert!(matches!(
            hub.tell_flow_end(agent, tenant, tcp),
            Err(Error::AgentOffline(_))
        ));
        let (_tx, _cancel, mut rx) =
            hub.register_agent(agent, tenant, owner, OsKind::Linux, 1, false, false);
        assert!(!hub.agent_ends_flows(agent));
        assert_eq!(
            hub.tell_flow_end(agent, tenant, tcp).unwrap(),
            FlowTold::NoVerb
        );
        assert_eq!(next_flow_end(&mut rx), None, "a device without the word");

        hub.set_agent_flow_end(agent, true);
        assert!(hub.agent_ends_flows(agent));
        assert_eq!(
            hub.tell_flow_end(agent, ObjectId::new(), tcp).unwrap(),
            FlowTold::NoVerb
        );
        assert_eq!(next_flow_end(&mut rx), None, "named with another org");

        assert_eq!(
            hub.tell_flow_end(agent, tenant, tcp).unwrap(),
            FlowTold::Sent
        );
        assert_eq!(next_flow_end(&mut rx), Some(tcp));
        assert_eq!(
            hub.tell_flow_end(agent, tenant, tcp).unwrap(),
            FlowTold::AlreadyTold
        );
        assert_eq!(next_flow_end(&mut rx), None, "told once on this connection");
        assert_eq!(
            hub.tell_flow_end(agent, tenant, udp).unwrap(),
            FlowTold::Sent
        );
        assert_eq!(next_flow_end(&mut rx), Some(udp), "the UDP flow of that id");

        let (_tx2, _cancel2, mut rx2) =
            hub.register_agent(agent, tenant, owner, OsKind::Linux, 1, false, false);
        assert!(
            !hub.agent_ends_flows(agent),
            "a new connection's word is its own"
        );
        hub.set_agent_flow_end(agent, true);
        assert_eq!(
            hub.tell_flow_end(agent, tenant, tcp).unwrap(),
            FlowTold::Sent
        );
        assert_eq!(next_flow_end(&mut rx2), Some(tcp), "told again");

        hub.set_agent_flow_end(agent, false);
        assert_eq!(
            hub.tell_flow_end(agent, tenant, udp).unwrap(),
            FlowTold::NoVerb,
            "the word withdrawn"
        );
        assert_eq!(next_flow_end(&mut rx2), None);
    }

    /// FR-163 P2 — a flow end whose send failed is not remembered, so the
    /// flow is told once the connection's queue has room.
    #[tokio::test]
    async fn a_flow_whose_send_failed_is_told_at_the_next_pass() {
        let hub = hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let (_tx, _cancel, mut rx) = hub.register_agent(
            agent,
            tenant,
            ObjectId::new(),
            OsKind::Linux,
            1,
            false,
            false,
        );
        hub.set_agent_flow_end(agent, true);
        let flow = FlowKey {
            session_id: ObjectId::new(),
            flow_id: 1,
            udp: false,
        };
        while hub.send_to_agent(agent, ServerMsg::Pong { id: 0 }).is_ok() {}
        assert!(matches!(
            hub.tell_flow_end(agent, tenant, flow),
            Err(Error::SendFailed)
        ));
        let _ = rx.try_recv();
        assert_eq!(
            hub.tell_flow_end(agent, tenant, flow).unwrap(),
            FlowTold::Sent
        );
    }

    /// One connection remembers at most [`TOLD_PER_CONNECTION`] grants, and
    /// forgets the oldest first.
    #[test]
    fn a_connections_memory_is_bounded() {
        let mut told = ToldGrants::default();
        for n in 0..=TOLD_PER_CONNECTION {
            told.remember(format!("{n:024x}"));
        }
        assert_eq!(told.order.len(), TOLD_PER_CONNECTION);
        assert_eq!(told.ids.len(), TOLD_PER_CONNECTION);
        assert!(
            !told.contains(&format!("{:024x}", 0)),
            "the oldest is forgotten"
        );
        assert!(told.contains(&format!("{:024x}", 1)));
        assert!(told.contains(&format!("{TOLD_PER_CONNECTION:024x}")));
        told.remember(format!("{:024x}", 1));
        assert_eq!(
            told.order.len(),
            TOLD_PER_CONNECTION,
            "a known id is not added twice"
        );
    }
}
