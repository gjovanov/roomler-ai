// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! `network`'s half of the agent socket (FR-69 P5c → P7b): what the module
//! registers through the core's `AgentSocketRegistry` from its init, so the
//! socket — the fleet module's — dispatches every message to its owner
//! without naming this crate. (`remote`'s half registers itself the same way.)
//!
//! The order inside the network handler is the socket's old pipeline
//! verbatim: the tunnel-client relay (this agent as an ORIGINATOR of
//! tunnels), the tunnel relay (this agent as a TARGET), the overlay relay,
//! then the five explicit arms. Each stage consumes what it owns and hands
//! the rest on; what none of them owns goes back to the socket for the Hub's
//! own dispatch, exactly as before.
//!
//! Per-connection state (the tunnel originator with its sessions and
//! transports, the probe-persist throttle) is keyed by the connection id the
//! socket minted — never by agent id: two connections of one agent overlap
//! during a displacement, and the old one's teardown must not find the new
//! one's sessions.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use bson::oid::ObjectId;
use dashmap::DashMap;
use roomler_ai_remote_control::signaling::ClientMsg;
use roomler_core::{AgentCtx, AgentMsgHandler, AgentSocketLifecycle};
use tokio::sync::Mutex;
use tracing::debug;

use crate::NetworkState;
use crate::agent_arms::{
    handle_agent_ssh_request, handle_derp_ticket_request, handle_relay_probe_report,
    record_key_rotation_report, record_ssh_activity, relay_tunnel_msg_from_agent,
};
use crate::overlay::NodeIdentity;
use crate::tunnel::{
    OriginQueue, Originator, TunnelSession, relay_tunnel_client_msg_from_agent,
    teardown_agent_originated_sessions, terminate_sessions_targeting_agent,
};

/// What the network arms keep per connection. The originator is shared
/// (`Arc`) so the teardown can take the sessions out from under a handler
/// call that still holds the lock, without a `Clone` on the originator.
struct NetConn {
    orig: Arc<Originator>,
    sessions: HashMap<ObjectId, TunnelSession>,
    transports: Vec<String>,
    last_probe_persist: Option<std::time::Instant>,
}

/// `network`'s half of the agent socket, over the host's tunnel, overlay,
/// relay, DERP-ticket, SSH and key-rotation code.
pub struct NetworkAgentSocket {
    state: NetworkState,
    conns: Arc<DashMap<String, Arc<Mutex<NetConn>>>>,
}

/// FR-158 P2b — the connections' session maps, as a tunnel claim moves a
/// client half's session into the claiming connection's.
#[derive(Clone)]
pub(crate) struct ClientSessions(Arc<DashMap<String, Arc<Mutex<NetConn>>>>);

impl ClientSessions {
    /// The claimed client half's `session` goes into `conn`'s map, out of the
    /// map of `from` (the connection on this pod that held the half until the
    /// claim, if any). `false` when `conn` has closed: the session is put in
    /// no map, so that connection's teardown never sees it, and the caller
    /// ends what that teardown would have. No map guard is held across the
    /// awaits (R4).
    pub(crate) async fn adopt(
        &self,
        conn: &str,
        session: TunnelSession,
        from: Option<&str>,
    ) -> bool {
        let sid = session.tunnel_session_id;
        let older = from
            .filter(|c| *c != conn)
            .and_then(|c| self.0.get(c).map(|e| e.value().clone()));
        if let Some(older) = older {
            older.lock().await.sessions.remove(&sid);
        }
        let Some(mine) = self.0.get(conn).map(|e| e.value().clone()) else {
            return false;
        };
        let mut map = mine.lock().await;
        // Under the connection's lock: a teardown takes the connection out
        // first and its map under this lock after, so a connection still
        // here now has a teardown that sees the session, and one gone has a
        // teardown that never does.
        if !self
            .0
            .get(conn)
            .is_some_and(|e| Arc::ptr_eq(e.value(), &mine))
        {
            return false;
        }
        map.sessions.insert(sid, session);
        true
    }

    /// Whether `conn` is still open on this pod: its teardown takes it out
    /// of these maps first.
    pub(crate) fn holds(&self, conn: &str) -> bool {
        self.0.contains_key(conn)
    }

    /// No connection at all (the unit cells').
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self(Arc::new(DashMap::new()))
    }
}

impl NetworkAgentSocket {
    pub fn new(state: NetworkState) -> Self {
        Self {
            state,
            conns: Arc::new(DashMap::new()),
        }
    }

    fn conn(&self, ctx: &AgentCtx) -> Option<Arc<Mutex<NetConn>>> {
        self.conns.get(&ctx.conn_id).map(|e| e.value().clone())
    }
}

#[async_trait]
impl AgentMsgHandler for NetworkAgentSocket {
    async fn handle(&self, ctx: &AgentCtx, msg: ClientMsg) -> Option<ClientMsg> {
        let state = &self.state;
        let Some(conn) = self.conn(ctx) else {
            // No hello ran for this connection (cannot happen: the socket
            // calls `hello` before it reads); hand the message back rather
            // than drop it silently.
            debug!(agent = %ctx.agent_id, conn = %ctx.conn_id, "network arm without a connection record");
            return Some(msg);
        };
        let mut conn = conn.lock().await;
        let NetConn {
            orig,
            sessions,
            transports,
            last_probe_persist,
        } = &mut *conn;
        // P3b-2 — this agent as a tunnel ORIGINATOR (declared routes).
        let msg =
            relay_tunnel_client_msg_from_agent(state, orig.as_ref(), sessions, transports, msg)
                .await?;
        // This agent as a tunnel TARGET. FR-158 P2: its ready keeps a session
        // and its own terminate ends a kept one, before the relay. Its end of
        // a kept session whose client is away ends the session there, and
        // with no client to tell, nothing is relayed.
        if crate::tunnel_resume::on_exit_frame(state, ctx, &msg) {
            return None;
        }
        let msg = relay_tunnel_msg_from_agent(state, ctx.agent_id, msg).await?;
        // The overlay node behind this socket.
        let msg = crate::overlay::relay_overlay_msg_from_node(
            state,
            NodeIdentity::Agent(ctx.agent_id),
            msg,
        )
        .await?;
        match msg {
            // FR-163 P2 (D6) — a resumed session's exit names its flows:
            // recorded for the access passes to decide, END-ONLY.
            ClientMsg::TunnelFlows { session_id, flows } => {
                let taken = crate::flows::take_report(
                    state,
                    ctx.agent_id,
                    ctx.tenant_id,
                    session_id,
                    &flows,
                );
                debug!(agent = %ctx.agent_id, session = %session_id, reported = flows.len(), ?taken, "rc:tunnel.flows");
                None
            }
            ClientMsg::RelayProbeReport { results } => {
                handle_relay_probe_report(state, ctx.agent_id, &results, last_probe_persist).await;
                None
            }
            ClientMsg::DerpTicketRequest {} => {
                handle_derp_ticket_request(
                    state,
                    ctx.agent_id,
                    ctx.tenant_id,
                    ctx.generation,
                    &ctx.tx,
                )
                .await;
                None
            }
            ClientMsg::SshRequest {
                request_id,
                target,
                public_key,
                session_secs,
                ssh_ticket,
            } => {
                let state = state.clone();
                let (tenant_id, agent_id, reply_tx) = (ctx.tenant_id, ctx.agent_id, ctx.tx.clone());
                tokio::spawn(async move {
                    handle_agent_ssh_request(
                        &state,
                        tenant_id,
                        agent_id,
                        request_id,
                        target,
                        public_key,
                        session_secs,
                        ssh_ticket,
                        reply_tx,
                    )
                    .await;
                });
                None
            }
            // FR-83 — the target's answer to a grant. The agent id is the
            // authenticated socket's, never the frame's: an ack confirms only
            // the grant that was pushed to THIS device.
            ClientMsg::SshGrantAck { grant_id, refused } => {
                if !state
                    .ssh_grant_acks
                    .deliver(&grant_id, ctx.agent_id, refused)
                {
                    // The caller gave up (past the bound) or never waited.
                    // Worth a line: a stream of these from one device says its
                    // control connection is slower than the bound.
                    debug!(
                        agent_id = %ctx.agent_id, %grant_id, ?refused,
                        "ssh: grant ack with no waiter — late, or not this device's grant"
                    );
                }
                None
            }
            ClientMsg::SshActivity {
                grant_id,
                caller,
                kind,
                detail,
                exit_code,
                allowed,
            } => {
                let state = state.clone();
                let (tenant_id, agent_id) = (ctx.tenant_id, ctx.agent_id);
                tokio::spawn(async move {
                    record_ssh_activity(
                        &state, tenant_id, agent_id, grant_id, caller, kind, detail, exit_code,
                        allowed,
                    )
                    .await;
                });
                None
            }
            ClientMsg::KeyRotated {
                request_id,
                outcome,
                old_public_key,
                new_public_key,
                key_epoch,
                detail,
            } => {
                let state = state.clone();
                let (tenant_id, agent_id) = (ctx.tenant_id, ctx.agent_id);
                tokio::spawn(async move {
                    record_key_rotation_report(
                        &state,
                        tenant_id,
                        agent_id,
                        request_id,
                        outcome,
                        old_public_key,
                        new_public_key,
                        key_epoch,
                        detail,
                    )
                    .await;
                });
                None
            }
            other => Some(other),
        }
    }
}

#[async_trait]
impl AgentSocketLifecycle for NetworkAgentSocket {
    async fn hello(&self, ctx: &AgentCtx) {
        let orig = Originator {
            principal: tunnel_core::policy::Principal::Agent(ctx.agent_id),
            tenant_id: ctx.tenant_id,
            owner_user_id: ctx.owner_user_id,
            client_version: ctx.agent_version.clone(),
            client_os: ctx.os,
            outbound_tx: ctx.tx.clone(),
            // #4662 — a session this device originates: a full queue drops
            // the frame, as the Hub's own sends to a device do.
            queue: OriginQueue::device_origin(ctx.agent_id, ctx.tx.clone()),
            dialed_tid: ctx.dialed_tid.clone(),
            conn_established_ms: ctx.conn_established_ms,
            server_ended: ctx.server_ended.clone(),
            reply_deadline: None,
            tunnel_window: ctx.tunnel.window.clone(),
            conn_id: ctx.conn_id.clone(),
            // #4749 — a device's row is judged by fleet's rule, which takes no
            // generation.
            admitted_gen: 0,
        };
        self.conns.insert(
            ctx.conn_id.clone(),
            Arc::new(Mutex::new(NetConn {
                orig: Arc::new(orig),
                sessions: HashMap::new(),
                transports: Vec::new(),
                last_probe_persist: None,
            })),
        );
        // FR-158 P2 — the hello's tunnel claims, each answered once before
        // the read loop starts (R2: decided within
        // `tunnel_resume::CLAIM_DEADLINE`). A claimed client half's session
        // moves into this connection's map.
        crate::tunnel_resume::answer_claims(&self.state, ctx, &ClientSessions(self.conns.clone()))
            .await;
    }

    /// The device's warm-relay choice mirrored onto its overlay node.
    async fn heartbeat(&self, ctx: &AgentCtx, warm_relay: Option<&str>) {
        if let Err(e) = self
            .state
            .overlay_nodes
            .set_warm_relay_for_agent(ctx.agent_id, warm_relay)
            .await
        {
            tracing::warn!(agent = %ctx.agent_id, %e, "overlay-node warm-relay mirror failed");
        }
    }

    /// Before the Hub unregistration, regardless of who owns the slot: the
    /// tunnel sessions this connection originated die with its peers (P3b-2),
    /// and every session targeting the agent is unrecoverable on a new
    /// connection instance (P7 flap resilience). FR-158 P2: a kept session
    /// this connection holds a half of is detached for its window instead
    /// ([`crate::tunnel_resume`]).
    async fn closing(&self, ctx: &AgentCtx) {
        if let Some((_, conn)) = self.conns.remove(&ctx.conn_id) {
            let conn = match Arc::try_unwrap(conn) {
                Ok(m) => m.into_inner(),
                Err(arc) => {
                    // A handler call still holds the lock: wait for it and
                    // take the state out from under it rather than skip the
                    // teardown.
                    let mut guard = arc.lock().await;
                    NetConn {
                        orig: guard.orig.clone(),
                        sessions: std::mem::take(&mut guard.sessions),
                        transports: std::mem::take(&mut guard.transports),
                        last_probe_persist: guard.last_probe_persist.take(),
                    }
                }
            };
            teardown_agent_originated_sessions(&self.state, conn.orig.as_ref(), conn.sessions)
                .await;
        }
        crate::tunnel_resume::on_exit_teardown(&self.state, ctx);
        terminate_sessions_targeting_agent(&self.state, ctx.agent_id).await;
    }

    /// The overlay leave, ONLY if the Hub removal was this connection's:
    /// unconditional, a displaced connection's late teardown would mark the
    /// node Offline after the replacing connection's re-join set it Online
    /// (rc.307 B).
    async fn closed(&self, ctx: &AgentCtx, removal_was_ours: bool) {
        if removal_was_ours {
            crate::overlay::handle_overlay_leave(&self.state, NodeIdentity::Agent(ctx.agent_id))
                .await;
        }
    }
}
