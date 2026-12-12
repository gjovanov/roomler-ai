// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! The agent socket's seam (FR-69 P5c): the module that OWNS the socket
//! (`fleet`) dispatches every message to the module that OWNS the message,
//! and lets the other modules keep per-connection state through a small
//! lifecycle — without naming them.
//!
//! One `/ws?role=agent` socket, one `rc:*` enum, one owner per variant
//! ([`ClientMsg::namespace`], P5b). The loop, the hello, the Hub
//! registration, presence and the teardown ORDER are fleet's; what `remote`
//! and `network` do with their messages, and what they set up on hello and
//! release on close, is theirs — registered here, invoked in
//! [`crate::hooks::HOOK_ORDER`]. Until those two are extracted the host
//! registers their handlers under their ids (the P5a shape for hooks).
//!
//! # The teardown order, written once
//!
//! 1. every lifecycle's [`AgentSocketLifecycle::closing`] (network: tear down
//!    the tunnel sessions this agent originated, terminate those targeting it);
//! 2. fleet: `Hub::unregister_agent` with the connection's own sender, which
//!    answers `removal_was_ours` — a displaced handler's late teardown must
//!    not evict the newer connection;
//! 3. every lifecycle's [`AgentSocketLifecycle::closed`] with that answer
//!    (network: the overlay leave, ONLY if ours);
//! 4. fleet, only if ours: the Offline write, the presence compare-DEL, the
//!    `device:presence` OFFLINE transition.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use axum::extract::ws::Message;
use bson::oid::ObjectId;
use roomler_ai_remote_control::{
    models::OsKind,
    signaling::{ClientMsg, KeptTunnel, ServerMsg},
};
use tokio::sync::mpsc;

use crate::hooks::HOOK_ORDER;
use crate::ws::writer::{Queued, WeakWsSender, WsSender};

/// What every arm of the agent socket needs about the connection it serves.
/// One value per CONNECTION (a displacing connection for the same agent gets
/// its own `conn_id`), cloned into the modules' handlers.
#[derive(Clone)]
pub struct AgentCtx {
    /// Unique per connection — the key a module uses for per-connection
    /// state, never `agent_id` (two connections of one agent overlap during
    /// a displacement, and the old one's teardown must not find the new
    /// one's state).
    pub conn_id: String,
    pub agent_id: ObjectId,
    pub tenant_id: ObjectId,
    pub owner_user_id: ObjectId,
    /// From the hello: what the device runs.
    pub agent_version: String,
    pub os: OsKind,
    /// PR-1 rehome — the (validated) affinity key this connection dialed
    /// with; `None` = a key-less dial that hashed on client IP.
    pub dialed_tid: Option<String>,
    pub conn_established_ms: i64,
    /// FR-155 P1e — the token generation this connection was admitted under
    /// (its Hub entry's), never the row's current one: what a DERP ticket
    /// minted to it carries.
    pub generation: u32,
    /// The Hub's outbound sender for this connection — how an arm answers
    /// the device (a reply routed through the Hub's pump, never a second
    /// writer on the socket).
    pub tx: mpsc::Sender<ServerMsg>,
    /// FR-158 P2b — the socket's own queue, which its one writer reads: an
    /// answer that waits for room rather than be dropped goes here
    /// ([`SocketQueue::send_when_room`]).
    pub socket: SocketQueue,
    /// FR-138 — the window this connection was announced and what its hello
    /// claims back. Empty for every connection announced none.
    pub resume: AgentResume,
    /// FR-158 P2 — the tunnel window this connection holds and the tunnel
    /// sessions its hello claims back.
    pub tunnel: TunnelResume,
    /// Set when the server ends this connection's agent itself (fleet's
    /// `Hub::kick_removed_agent`). Every clone shares it: an arm reads it when
    /// it acts, and [`AgentSocketLifecycle::closing`] reads how the socket
    /// ended.
    pub server_ended: ServerEnded,
}

/// FR-158 P2b — the agent socket's own queue, which its one writer reads
/// (fleet's `socket.rs`, #4675), as a handle that does not hold the queue
/// open: the socket's teardown closes it as before. The Hub's pump puts what
/// [`AgentCtx::tx`] carries on the same queue, and drops a message that finds
/// it full; a message sent here waits for room instead.
#[derive(Clone)]
pub struct SocketQueue(WeakWsSender);

impl SocketQueue {
    /// The queue `sender` puts messages on.
    pub fn new(sender: &WsSender) -> Self {
        Self(sender.downgrade())
    }

    /// Queue `msg` on the socket once its queue has room, behind what the
    /// queue holds ([`WsSender::send_when_room`]); a message the Hub's
    /// channel holds and its pump has not moved yet goes after it. Whether
    /// it was queued: not when the socket has ended or ends meanwhile, or
    /// when `msg` does not serialise. The caller bounds the wait, during
    /// which the queue is held open.
    pub async fn send_when_room(&self, msg: &ServerMsg) -> bool {
        let Some(sender) = self.0.upgrade() else {
            return false;
        };
        let Ok(json) = serde_json::to_string(msg) else {
            return false;
        };
        sender.send_when_room(Message::text(json)).await == Queued::Yes
    }
}

/// Whether the server ended a connection itself: one flag per connection,
/// shared by every clone, set once and never cleared.
#[derive(Clone, Debug, Default)]
pub struct ServerEnded(Arc<AtomicBool>);

impl ServerEnded {
    /// The server ends this connection itself.
    pub fn set(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Whether [`Self::set`] ran for this connection.
    pub fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// FR-158 P2 — the tunnel window one connection holds, in seconds (0: none).
/// One cell per connection, shared by every clone of its context and by the
/// Hub's entry for it: a scope change sets it while the connection lives, and
/// the connection's own teardown reads its own window, whoever holds the
/// device's slot by then.
#[derive(Clone, Debug, Default)]
pub struct TunnelWindow(Arc<AtomicU32>);

impl TunnelWindow {
    /// A cell holding `secs`.
    pub fn new(secs: u32) -> Self {
        Self(Arc::new(AtomicU32::new(secs)))
    }

    /// The window now; 0 when none is held.
    pub fn get(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }

    /// Hold `secs` from now on; 0 withdraws the window.
    pub fn set(&self, secs: u32) {
        self.0.store(secs, Ordering::Release);
    }
}

/// FR-158 P2 — what a connection's hello said about its tunnel sessions, as
/// the agent socket registered it. The module that owns tunnels answers each
/// claim in its [`AgentSocketLifecycle::hello`], before the read loop starts.
#[derive(Clone, Debug, Default)]
pub struct TunnelResume {
    /// The window this connection holds ([`TunnelWindow`]).
    pub window: TunnelWindow,
    /// The tunnel sessions the hello claims back, whatever the window: its
    /// first 256 ids (fleet's `MAX_TUNNEL_CLAIMS`), each once, in the hello's
    /// order; the ids past them are treated as absent. Each is answered
    /// once, from its record. A connection announced none still has its
    /// claims answered.
    pub claims: Vec<KeptTunnel>,
    /// The Hub's clock when it registered this connection, set when a tunnel
    /// window was announced: a record created before it belongs to an earlier
    /// connection.
    pub registered_at: Option<bson::DateTime>,
}

/// FR-138 — what an agent's hello claims back, as the Hub registered it
/// (spec §4.4, "The claim"). The module that owns remote sessions answers
/// each claim in its [`AgentSocketLifecycle::hello`], before the socket's read
/// loop starts, and the socket refuses whatever is still unanswered after
/// every lifecycle has run.
#[derive(Clone, Debug, Default)]
pub struct AgentResume {
    /// The window announced to this connection, in seconds: 0 when none was,
    /// and then nothing below is set and nothing reads the sessions.
    pub window_secs: u32,
    /// The sessions the hello claims back, each holding a place in the
    /// device's capacity until it is answered: deduplicated, at most the
    /// capacity.
    pub claims: Vec<ObjectId>,
    /// The Hub's clock when it registered this connection: a row created
    /// before it belongs to an earlier connection. `None` when no window was
    /// announced.
    pub registered_at: Option<bson::DateTime>,
    /// The sessions the Hub held for an earlier connection of this device
    /// and ended at this registration (its in-memory reap). Their ends are
    /// real, so the registration read leaves them alone.
    pub reaped: Vec<ObjectId>,
}

/// A module's handler for the client messages it owns. Returns the message
/// back when it did NOT consume it, so the socket can hand it to the Hub's
/// own dispatch (session signalling, consent, ping) exactly as before.
#[async_trait]
pub trait AgentMsgHandler: Send + Sync {
    async fn handle(&self, ctx: &AgentCtx, msg: ClientMsg) -> Option<ClientMsg>;
}

/// What a module sets up when an agent connects and releases when it goes —
/// the per-connection state its arms need. Every method is optional.
#[async_trait]
pub trait AgentSocketLifecycle: Send + Sync {
    /// The hello landed and the Hub registration succeeded: create what the
    /// arms will need, keyed by `ctx.conn_id`.
    async fn hello(&self, ctx: &AgentCtx) {
        let _ = ctx;
    }

    /// A heartbeat arrived (after the Hub saw it). `warm_relay` is what the
    /// device reported holding; a module mirroring it onto its own records
    /// does so here.
    async fn heartbeat(&self, ctx: &AgentCtx, warm_relay: Option<&str>) {
        let _ = (ctx, warm_relay);
    }

    /// The socket is closing, BEFORE the Hub unregistration: release what
    /// must go regardless of who owns the slot (tunnel sessions live on this
    /// connection's peers and die with it). `ctx.server_ended` says whether
    /// the server ended the connection itself.
    async fn closing(&self, ctx: &AgentCtx) {
        let _ = ctx;
    }

    /// The Hub answered whether this connection's removal was its own.
    /// Anything that must not run for a displaced connection (the overlay
    /// leave, which would ghost the replacing connection's node) checks
    /// `removal_was_ours`.
    async fn closed(&self, ctx: &AgentCtx, removal_was_ours: bool) {
        let _ = (ctx, removal_was_ours);
    }
}

/// What one module registers for the agent socket.
#[derive(Clone, Default)]
pub struct AgentSocketHooks {
    pub handler: Option<Arc<dyn AgentMsgHandler>>,
    pub lifecycle: Option<Arc<dyn AgentSocketLifecycle>>,
}

/// The registry on `Core` (`core.agent_socket`): handlers by owning module
/// id, lifecycles in [`HOOK_ORDER`]. Shared (an `Arc`) so a registration
/// made after a `Core` was cloned is visible to that clone.
#[derive(Clone, Default)]
pub struct AgentSocketRegistry {
    inner: Arc<RwLock<Vec<(&'static str, AgentSocketHooks)>>>,
}

impl std::fmt::Debug for AgentSocketRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<&'static str> = inner.iter().map(|(id, _)| *id).collect();
        f.debug_struct("AgentSocketRegistry")
            .field("modules", &ids)
            .finish()
    }
}

impl AgentSocketRegistry {
    /// Register a module's hooks. A second registration for the same id
    /// replaces the first.
    pub fn register(&self, module: &'static str, hooks: AgentSocketHooks) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.retain(|(id, _)| *id != module);
        inner.push((module, hooks));
    }

    /// The handler the module with this id registered, if any.
    pub fn handler(&self, module: &str) -> Option<Arc<dyn AgentMsgHandler>> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        inner
            .iter()
            .find(|(id, _)| *id == module)
            .and_then(|(_, h)| h.handler.clone())
    }

    /// Every registered lifecycle, in [`HOOK_ORDER`].
    pub fn lifecycles(&self) -> Vec<(&'static str, Arc<dyn AgentSocketLifecycle>)> {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        HOOK_ORDER
            .iter()
            .filter_map(|id| {
                inner
                    .iter()
                    .find(|(m, _)| m == id)
                    .and_then(|(_, h)| h.lifecycle.clone())
                    .map(|l| (*id, l))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Consumes;

    #[async_trait]
    impl AgentMsgHandler for Consumes {
        async fn handle(&self, _ctx: &AgentCtx, msg: ClientMsg) -> Option<ClientMsg> {
            match msg {
                ClientMsg::Ping { .. } => None,
                other => Some(other),
            }
        }
    }

    fn ctx() -> AgentCtx {
        let (tx, _rx) = mpsc::channel(1);
        AgentCtx {
            conn_id: "c1".into(),
            agent_id: ObjectId::new(),
            tenant_id: ObjectId::new(),
            owner_user_id: ObjectId::new(),
            agent_version: "0.4.63".into(),
            os: OsKind::Linux,
            dialed_tid: None,
            conn_established_ms: 0,
            generation: 0,
            tx,
            socket: SocketQueue::new(&WsSender::dropping(1, 1).0),
            resume: AgentResume::default(),
            tunnel: TunnelResume::default(),
            server_ended: ServerEnded::default(),
        }
    }

    #[test]
    fn server_ended_is_one_flag_every_clone_of_the_connection_reads() {
        let a = ctx();
        let b = a.clone();
        assert!(!a.server_ended.get(), "a connection starts unset");
        b.server_ended.set();
        assert!(a.server_ended.get(), "a clone sets the connection's flag");
        assert!(
            !ctx().server_ended.get(),
            "another connection keeps its own flag"
        );
    }

    #[tokio::test]
    async fn a_handler_returns_what_it_does_not_consume() {
        let reg = AgentSocketRegistry::default();
        reg.register(
            "network",
            AgentSocketHooks {
                handler: Some(Arc::new(Consumes)),
                lifecycle: None,
            },
        );
        let h = reg.handler("network").expect("registered");
        assert!(h.handle(&ctx(), ClientMsg::Ping { id: 1 }).await.is_none());
        assert!(
            h.handle(&ctx(), ClientMsg::OverlayLeave {}).await.is_some(),
            "an unowned message comes back for the Hub's dispatch"
        );
        assert!(reg.handler("remote").is_none());
    }

    #[test]
    fn lifecycles_come_out_in_hook_order_regardless_of_registration_order() {
        struct L;
        #[async_trait]
        impl AgentSocketLifecycle for L {}
        let reg = AgentSocketRegistry::default();
        for id in ["fleet", "network", "remote"] {
            reg.register(
                id,
                AgentSocketHooks {
                    handler: None,
                    lifecycle: Some(Arc::new(L)),
                },
            );
        }
        let order: Vec<&str> = reg.lifecycles().into_iter().map(|(id, _)| id).collect();
        assert_eq!(order, vec!["remote", "network", "fleet"]);
    }
}
