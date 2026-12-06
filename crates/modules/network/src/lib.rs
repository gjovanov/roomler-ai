// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! `network` — pillar 2's server side as a module (FR-69 P7a): the overlay
//! mesh (IPAM, netmaps, leases, the L3 ACL, relay grants, the DERP ACL
//! cache), tunnels (clients, policies, audit), peer relays (FR-19), Roomler
//! SSH (the grant decision, its audit and the device-reported activity) and
//! overlay-key rotation.
//!
//! Built on `fleet` (the P6 `Module::Deps` seam): the Hub, the agent rows and
//! the nudge machinery are one live object each. `network → fleet` is the
//! graph edge; nothing here names the host.
//!
//! # What P7a moves, and what waits for P7b
//!
//! P7a is the ENGINE, the ROUTES and the HOOKS: everything a request or a
//! socket arm calls into. The sockets themselves — the tunnel-client loop,
//! the `/derp` upgrade with its cluster convergence and census, the
//! ephemeral-node reaper, the network half of the agent socket — are still
//! the host's and reach the engine through `AppState::network()`; that is
//! why the host links this crate unconditionally until P7b, when they move
//! and `network` becomes a feature.

use std::sync::Arc;

use crate::tunnel::OriginQueue;
use axum::{
    Router,
    extract::FromRef,
    routing::{delete, get, post, put},
};
use bson::oid::ObjectId;
use dashmap::DashMap;
use roomler_ai_config::Settings;
use roomler_ai_db::indexes::{
    IndexOp, IndexSet, index, index_ttl, index_unique, index_unique_partial,
    index_unique_partial_named,
};
use roomler_ai_mod_fleet::FleetState;
use roomler_ai_services::dao::{
    key_rotation_audit::KeyRotationAuditDao, overlay_network::OverlayNetworkDao,
    overlay_node::OverlayNodeDao, overlay_policy::OverlayPolicyDao,
    peer_relay_audit::PeerRelayAuditDao, ssh_activity::SshActivityDao, ssh_audit::SshAuditDao,
    ssh_pending::SshPendingDao, tunnel_audit::TunnelAuditDao, tunnel_client::TunnelClientDao,
    tunnel_policy::TunnelPolicyDao, tunnel_session::TunnelSessionDao,
};
use roomler_core::{
    Capabilities, Core, Hooks, Module, TenantCtx, WsRegistration, rate_limit::RateLimiter,
    ws::UpgradeSpec,
};
use std::collections::HashSet;
use tokio::sync::mpsc;

pub mod access;
pub mod agent_arms;
pub mod agent_socket;
pub mod credential_rotation;
pub mod derp;
pub mod derp_acl;
mod derp_budget;
pub mod derp_cluster;
pub mod derp_rotation;
pub mod derp_types;
pub mod ephemeral;
pub mod flows;
pub mod hooks;
pub mod membership;
pub mod org_relay;
pub mod overlay;
pub mod relay_allowance;
mod socket_wait;
pub mod ssh_grant_acks;
pub mod tunnel;
pub mod tunnel_admission;
pub mod tunnel_enrollment;
pub mod tunnel_resume;
pub mod turn_usage;
pub mod routes {
    pub mod agent_ssh;
    pub mod overlay_block;
    pub mod overlay_key;
    pub mod overlay_policy;
    pub mod overlay_route;
    pub mod peer_relay;
    pub mod tunnel;
}

/// A connection's queue, as the server's other parts reach it ([`OriginQueue`]):
/// a tunnel client's own, by its id, in `overlay_nodes_by_id`; a session's
/// originator's, by the session's id, in `tunnel_clients_by_session`.
pub type TunnelClientOutbound = Arc<DashMap<ObjectId, OriginQueue>>;

/// The module's state: the core, the fleet module it is built on, and what
/// network owns.
#[derive(Clone)]
pub struct NetworkState {
    pub core: Core,
    /// `network → fleet`: the Hub (agent nodes are reached through it), the
    /// agent rows, presence, the nudge machinery.
    pub fleet: FleetState,

    // tunnel subsystem
    pub tunnel_clients: Arc<TunnelClientDao>,
    pub tunnel_policies: Arc<TunnelPolicyDao>,
    pub tunnel_audit: Arc<TunnelAuditDao>,
    /// FR-158 P2 — one record per tunnel session kept across its sockets'
    /// drops ([`tunnel_resume`]).
    pub tunnel_sessions: Arc<TunnelSessionDao>,

    // Overlay-network subsystem (Tailscale-style L3 mesh)
    pub overlay_networks: Arc<OverlayNetworkDao>,
    pub overlay_nodes: Arc<OverlayNodeDao>,
    /// Overlay L3 ACL. Read on every netmap event (join / leave / admin edit),
    /// not per flow — the overlay data plane never touches the server.
    pub overlay_policies: Arc<OverlayPolicyDao>,
    /// Connection-lifetime WS outbound channels for **tunnel-client**
    /// overlay nodes, keyed by `tunnel_client_id` (agent nodes are reached
    /// via the Hub's `send_to_agent`). Used by the overlay broker to fan
    /// netmaps/deltas to client nodes.
    pub overlay_nodes_by_id: TunnelClientOutbound,
    /// DERP relay registry: `(network_id, wg_pubkey)` → the outbound frame
    /// sender for that node's live `/derp` WS. The pubkey-addressed
    /// forwarding map for the both-UDP-blocked carrier tier. The relay that
    /// fills it is the host's until P7b.
    pub derp_registry: derp_types::DerpRegistry,
    /// Overlay ACL — per-network relay allow tables consulted by the DERP
    /// forward path. Precomputed because forwarding is a synchronous
    /// per-datagram path; a missing entry fails OPEN. See [`derp_acl`].
    pub derp_acl: derp_acl::DerpAclCache,
    /// C-5 — per-connection rehome-close signals (cluster convergence).
    pub derp_cancels: derp_types::DerpCancelRegistry,
    /// FR-155 P1d — this pod's DERP connections with the generation each
    /// was admitted under, and the floors a token rotation keeps
    /// ([`derp_rotation`]).
    pub derp_generations: Arc<derp_rotation::DerpGenerations>,
    /// P7 — per-pair TURN-relay churn state for the forced-DERP escalation,
    /// keyed by the symmetric `pair_key`. Manual TTL (checked on access) +
    /// a size-capped retain sweep — see [`overlay::PairChurn`].
    pub relay_pair_churn: Arc<DashMap<String, overlay::PairChurn>>,
    /// #2992 — nodes whose last relay request reported `derp_mux_failed`
    /// (they cannot hold `/derp`), with when they said so. FR-115 P4c-1 does
    /// not keep such a node's pairs on DERP: the server remembers the report
    /// per node, because the wire carries it only on a relay request. Cleared
    /// by the node's next request that reports `/derp` up; read with a TTL
    /// (`overlay::DERP_REPORT_MEMORY`). Pod-local for the same reason
    /// `relay_pair_churn` is.
    pub derp_unservable: Arc<DashMap<ObjectId, std::time::Instant>>,
    /// FR-19 — the org-relay mint's pod-local state: minted sessions (keyed
    /// by pair), per-relay VNI cursors, the server-wide generation clock,
    /// join extras (primary-org flag, relay port) and reachability reports.
    /// Pod-local is correct here for the same reason `relay_pair_churn` is:
    /// tenant affinity puts a tenant's nodes on ONE pod, and the relay's own
    /// table is the truth a restart falls back on (sessions then run out
    /// their `max_lifetime`).
    pub org_relay: Arc<org_relay::OrgRelayState>,
    /// #1186 — the sender the host's Redis ctrl subscriber feeds cross-pod
    /// `overlay_removes` envelopes into; the applier draining it is spawned
    /// by [`Module::init`]. Bounded + `try_send` on the feeding side: losing
    /// one under pressure costs a push the peer's rejoin heals.
    pub overlay_ctrl_tx: mpsc::Sender<serde_json::Value>,

    // Decision logs
    /// Roomler-SSH grant log — every session request, granted or refused.
    pub ssh_audit: Arc<SshAuditDao>,
    /// P8 — device-reported session activity. Separate from `ssh_audit`
    /// because one is the server's decision and the other is a claim by the
    /// device; see `SshActivityEvent`.
    pub ssh_activity: Arc<SshActivityDao>,
    /// FR-40 — overlay-key rotation orders, dispatched or refused.
    pub key_rotation_audit: Arc<KeyRotationAuditDao>,
    /// FR-19 peer-relay decisions: approvals (who made a device a relay) and
    /// mints (what the server routed through it), granted or refused.
    pub peer_relay_audit: Arc<PeerRelayAuditDao>,

    // Ceilings
    /// Per-(caller, device) ceiling for the SSH control plane. Shared by the
    /// HTTP route and the device-originated WS leg — both funnel through the
    /// same `dispatch`, so neither transport is unlimited.
    pub ssh_rate_limiter: Arc<RateLimiter>,
    /// FR-83 — grants whose caller is held until the target acknowledges
    /// them. Pod-local like the Hub's exec waiters: the push only succeeds
    /// when the target's socket is here, and its ack arrives on that socket.
    pub ssh_grant_acks: Arc<ssh_grant_acks::SshGrantAcks>,
    /// FR-105 — grants routed to a Windows device's SYSTEM service, waiting
    /// for its claim. Shared (Mongo), unlike the acks: the claim can land on
    /// any pod, and the caller waiting on another one reads it here.
    pub ssh_pending: Arc<SshPendingDao>,
    /// FR-163 P2 — the SSH access ends on this pod: the passes a change
    /// queues, and the grants this pod wrote its line for ([`access`]).
    pub ssh_access: Arc<access::SshAccess>,
    /// FR-163 P2 — the tunnel flows this pod's forward gate admitted, so an
    /// access pass can end the ones the gate would refuse ([`flows`]).
    pub tunnel_flows: Arc<flows::Flows>,
    /// FR-19 — per-(requesting node, relay node) mint ceiling
    /// (`peer_relay_limits::MINT_RATE_LIMIT_PER_MINUTE`), checked by the mint
    /// in [`overlay`] AFTER the identity gates so a refusal is attributable.
    pub relay_rate_limiter: Arc<RateLimiter>,
    /// FR-40 — one rotation order per device per minute. Keyed on the DEVICE
    /// (the limiter's `caller` slot carries the device id too): a second
    /// admin clicking inside the window is the same storm, not a new budget.
    pub key_rotation_rate_limiter: Arc<RateLimiter>,

    // The sockets' live state (P7b, from the host)
    /// Multi-region DERP ticket signer (`relay.derp_ticket_private_key`).
    /// `None` = no key configured — ticket requests go unanswered and agents
    /// keep using the central `/derp`.
    pub derp_ticket: Option<Arc<roomler_ai_remote_control::derp_ticket::DerpTicketSigner>>,
    /// C-3 — directory owner-tokens for LOCAL tunnel sessions
    /// (`roomler:own:tunnel:<session>`). Written on open; refreshed by the
    /// directory heartbeat while the session map still holds the session;
    /// never explicitly released — the 90 s TTL reaps ≤90 s after any of
    /// the four teardown paths drops the map entry.
    pub tunnel_presence_tokens: Arc<DashMap<ObjectId, String>>,
    /// Per-tunnel-session WS outbound channels, keyed by the
    /// `tunnel_session_id` issued on `rc:tunnel.open`. The tunnel WS handler
    /// registers its queue on TunnelOpen success and unregisters on
    /// disconnect / TunnelTerminate; the agent socket's tunnel relay reads
    /// this map to relay `TcpForwardAccept` / `TcpForwardReject` /
    /// `TcpHalfClose` / `TcpClosed` / `TunnelTerminate` from agent → client.
    pub tunnel_clients_by_session: TunnelClientOutbound,
    /// P7 flap resilience: which tunnel sessions TARGET a given agent —
    /// `agent_id → {tunnel_session_id}`. Maintained by `tunnel`'s open +
    /// teardown paths and drained by
    /// [`tunnel::terminate_sessions_targeting_agent`] when the agent's WS
    /// drops: the agent's per-connection tunnel peers died with its socket,
    /// so every session targeting it is unrecoverable and its client must
    /// re-open rather than forward into a corpse forever.
    pub tunnel_sessions_by_target_agent: Arc<DashMap<ObjectId, HashSet<ObjectId>>>,
    /// PR-1 rehome — which tunnel sessions a given agent ORIGINATED
    /// (P3b-2 agent-as-tunnel-client, i.e. declared routes) —
    /// `origin_agent_id → {tunnel_session_id}`. Twin of the by-target index
    /// above, consulted by fleet's `rc.agent_nudge` busy check through
    /// [`roomler_core::hooks::FleetLifecycle::agent_busy`]: the
    /// per-connection session map is invisible there, so without this a
    /// routes-only agent read as IDLE and got its WS cycled (tearing every
    /// declared route plus its overlay carriers).
    pub tunnel_sessions_by_origin_agent: Arc<DashMap<ObjectId, HashSet<ObjectId>>>,
    /// FR-158 P2 — the kept tunnel sessions this pod holds a half of, each
    /// half named by the connection that holds it ([`tunnel_resume::Kept`]).
    /// A guard here may be held while touching `tunnel_clients_by_session`
    /// and the two indexes above, never the reverse, and never
    /// `tunnel_presence_tokens`.
    pub tunnel_kept: Arc<DashMap<ObjectId, tunnel_resume::Kept>>,
    /// C-5 — directory owner-tokens for LOCAL derp registrations
    /// (`roomler:own:derp:<net>:<pubkey>`); refreshed by the directory
    /// heartbeat while the registry holds the key.
    pub derp_presence_tokens: Arc<DashMap<derp_types::DerpKey, String>>,
    /// C-5 — per-(network, pubkey) rehome pacing (60 s cooldown, 3
    /// attempts / 10 min, then the split-evidence counter).
    pub derp_rehome_cooldowns: Arc<derp_cluster::RehomeCooldowns>,
}

impl std::ops::Deref for NetworkState {
    type Target = Core;

    fn deref(&self) -> &Core {
        &self.core
    }
}

/// `State<Core>` in this module's handlers, and the core extractors.
impl FromRef<NetworkState> for Core {
    fn from_ref(state: &NetworkState) -> Self {
        state.core.clone()
    }
}

impl Module for NetworkState {
    const ID: &'static str = "network";

    type Deps = FleetState;

    async fn init(core: Core, settings: &Settings, fleet: FleetState) -> anyhow::Result<Self> {
        let db = &core.db;
        // #1186 — see `overlay_ctrl_tx`.
        let (overlay_ctrl_tx, overlay_ctrl_rx) = mpsc::channel::<serde_json::Value>(256);
        // Multi-region DERP tickets: load the signer when a key is configured;
        // log the derived public key so the operator can copy it to PoPs.
        // Regions carrying derp_urls without a key = loud warn, never fatal.
        let derp_ticket = match settings.relay.derp_ticket_private_key.as_deref() {
            Some(key) => {
                match roomler_ai_remote_control::derp_ticket::DerpTicketSigner::from_pkcs8_b64(key)
                {
                    Ok(s) => {
                        tracing::info!(
                            public_key = %s.public_key_b64(),
                            "derp ticket signer loaded — set DERP_TICKET_PUBLIC_KEY to this on every PoP relay"
                        );
                        Some(Arc::new(s))
                    }
                    Err(e) => {
                        tracing::error!(%e, "ROOMLER__RELAY__DERP_TICKET_PRIVATE_KEY is unusable; regional DERP disabled");
                        None
                    }
                }
            }
            None => {
                if core.turn_map.enabled && core.turn_map.specs.iter().any(|s| s.derp_url.is_some())
                {
                    tracing::warn!(
                        "relay regions carry derp_urls but no ROOMLER__RELAY__DERP_TICKET_PRIVATE_KEY is set — regional DERP disabled"
                    );
                }
                None
            }
        };
        let state = Self {
            derp_ticket,
            tunnel_presence_tokens: Arc::new(DashMap::new()),
            tunnel_clients_by_session: Arc::new(DashMap::new()),
            tunnel_sessions_by_target_agent: Arc::new(DashMap::new()),
            tunnel_sessions_by_origin_agent: Arc::new(DashMap::new()),
            tunnel_kept: Arc::new(DashMap::new()),
            derp_presence_tokens: Arc::new(DashMap::new()),
            derp_rehome_cooldowns: Arc::new(DashMap::new()),
            tunnel_clients: Arc::new(TunnelClientDao::new(db)),
            tunnel_policies: Arc::new(TunnelPolicyDao::new(db)),
            tunnel_audit: Arc::new(TunnelAuditDao::new(db)),
            tunnel_sessions: Arc::new(TunnelSessionDao::new(db)),
            // P2b — carving is opt-in per deployment. With the flag off the
            // DAO behaves exactly as it did pre-P2b (no registry reads at all).
            overlay_networks: Arc::new(
                OverlayNetworkDao::new(db).with_block_prefix(
                    settings
                        .overlay
                        .blocks_enabled
                        .then_some(settings.overlay.block_prefix),
                ),
            ),
            overlay_nodes: Arc::new(OverlayNodeDao::new(db)),
            overlay_policies: Arc::new(OverlayPolicyDao::new(db)),
            overlay_nodes_by_id: Arc::new(DashMap::new()),
            derp_registry: Arc::new(DashMap::new()),
            derp_acl: Arc::new(DashMap::new()),
            derp_cancels: Arc::new(DashMap::new()),
            derp_generations: Arc::new(derp_rotation::DerpGenerations::new()),
            relay_pair_churn: Arc::new(DashMap::new()),
            derp_unservable: Arc::new(DashMap::new()),
            org_relay: Arc::new(org_relay::OrgRelayState::new()),
            overlay_ctrl_tx,
            ssh_audit: Arc::new(SshAuditDao::new(db)),
            ssh_activity: Arc::new(SshActivityDao::new(db)),
            key_rotation_audit: Arc::new(KeyRotationAuditDao::new(db)),
            peer_relay_audit: Arc::new(PeerRelayAuditDao::new(db)),
            ssh_rate_limiter: Arc::new(RateLimiter::new()),
            ssh_grant_acks: Arc::new(ssh_grant_acks::SshGrantAcks::new()),
            ssh_pending: Arc::new(SshPendingDao::new(db)),
            ssh_access: Arc::new(access::SshAccess::default()),
            tunnel_flows: Arc::new(flows::Flows::default()),
            relay_rate_limiter: Arc::new(RateLimiter::new()),
            key_rotation_rate_limiter: Arc::new(RateLimiter::new()),
            fleet,
            core,
        };
        // #1186 — apply cross-pod `overlay_removes` envelopes (the channel is
        // fed by the host's redis ctrl subscriber; with no Redis the sender
        // side never fires and this task just parks).
        overlay::spawn_removes_applier(state.clone(), overlay_ctrl_rx);

        // P7b — the sockets' machinery, from the host's `AppState::new`.
        // The agent socket is fleet's; this module's half (the tunnel and
        // overlay relays with their per-connection state, SSH, key rotation,
        // DERP tickets, probe reports) is dispatched to it by
        // `ClientMsg::namespace()` (P5c).
        let arms = Arc::new(agent_socket::NetworkAgentSocket::new(state.clone()));
        state.core.agent_socket.register(
            Self::ID,
            roomler_core::AgentSocketHooks {
                handler: Some(arms.clone()),
                lifecycle: Some(arms),
            },
        );
        // C-5 — derp rehome: the owner-side close handler.
        derp_cluster::wire_derp_cluster(&state);
        // Split-brain observability: the per-pod DERP registry census.
        derp::spawn_registry_census(&state);
        // FR-155 P1d — while the token rotation is on, every pod ends a DERP
        // registration below its row's generation on the cadence of fleet's
        // check, also a pod that the rotation's control event does not
        // reach. Not spawned while the rotation is off.
        derp_rotation::spawn_check(state.clone());
        // FR-51 — the ephemeral-node reaper (cluster-singleton per cycle via
        // the DB-name-scoped claim pattern). Spawns NOTHING unless
        // `rc.ephemeral_reaper_enabled` — the P1 kill switch, default off.
        ephemeral::spawn_reaper(state.clone());
        // FR-20 P1 — drain the per-network DERP byte counters into the
        // `stats_usage` cost ledger every 60 s. Runs on BOTH pods on purpose:
        // each writes only the bytes it relayed, into the same deterministic
        // `_id`, and `$inc` sums them.
        derp::spawn_derp_usage_flush(state.clone());
        // FR-115 P4a — the relay allowance: the over-allowance job (one pod
        // per tick) and every pod's refresh. Throttles nothing unless
        // `relay_allowance.enabled`, and never on a server that sells no plans.
        relay_allowance::spawn(state.clone());
        // FR-115 P4b — coturn's statistics DB into `turn_bytes` per org.
        // Subscribes to nothing unless `relay_allowance.turn_attribution`.
        turn_usage::spawn(state.clone());
        // FR-158 P2 — the sweep of kept tunnel sessions nobody ended at their
        // `resume_by`. Spawned only while the tunnel window is on.
        tunnel_resume::spawn(state.clone());
        // FR-163 P2 — the SSH access ends: this pod's answer to another's
        // request, and its own re-check (not spawned while the switch is off).
        access::wire_recheck(&state);
        access::spawn_recheck(&state);
        // C-3/C-5 — the directory heartbeat for this module's classes
        // (tunnel sessions, derp registrations). The agent-presence half is
        // fleet's, spawned by its init.
        if let Some(dir) = &state.cluster_directory {
            let dir = dir.clone();
            let tunnel_tokens = state.tunnel_presence_tokens.clone();
            let tunnel_sessions = state.tunnel_clients_by_session.clone();
            let tunnel_kept = state.tunnel_kept.clone();
            let derp_tokens = state.derp_presence_tokens.clone();
            let derp_reg = state.derp_registry.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    // C-3 — tunnel session records: refresh while the session
                    // map holds the session (every path that ends one drops
                    // the map entry, which stops the refresh here; the 90 s
                    // TTL then reaps the record — no explicit release).
                    // FR-158 P2: a kept session whose client is away is
                    // refreshed while this pod keeps it.
                    let dead: Vec<ObjectId> = tunnel_tokens
                        .iter()
                        .filter(|e| {
                            !tunnel_sessions.contains_key(e.key())
                                && !tunnel_kept.contains_key(e.key())
                        })
                        .map(|e| *e.key())
                        .collect();
                    for sid in dead {
                        tunnel_tokens.remove(&sid);
                    }
                    // The KEYS, snapshotted; never the live iterator: it holds
                    // its shard's guard across the Redis await below, and a
                    // session opening or closing meanwhile (a write to that
                    // shard) would park a tokio worker THREAD for the round
                    // trip. Two of them on a 2-CPU pod and the runtime stops
                    // (FR-127 P1.1; `clippy.toml` at the root holds the rule).
                    let sessions: Vec<ObjectId> =
                        tunnel_tokens.iter().map(|entry| *entry.key()).collect();
                    for sid in sessions {
                        // Read live, right before its refresh, as the iterator
                        // read it: `refresh_if_mine` re-sets a missing key, so
                        // a token released since the snapshot would resurrect
                        // its record.
                        let Some(token) = tunnel_tokens.get(&sid).map(|t| t.value().clone()) else {
                            continue;
                        };
                        let key = roomler_core::cluster::directory::tunnel_key(&sid.to_hex());
                        if let Err(e) = dir.refresh_if_mine(&key, &token, 90).await {
                            tracing::debug!(session = %sid, %e, "tunnel directory refresh failed");
                        }
                    }
                    // C-5 — derp registration records: prune tokens whose
                    // registry entry is gone (socket closed / displaced),
                    // refresh the rest. A CONFLICT here just means the
                    // node re-registered on another pod (LWW) while our
                    // stale socket lingers — nothing to fold.
                    let dead: Vec<derp_types::DerpKey> = derp_tokens
                        .iter()
                        .filter(|e| !derp_reg.contains_key(e.key()))
                        .map(|e| *e.key())
                        .collect();
                    for k in dead {
                        derp_tokens.remove(&k);
                    }
                    // The keys, snapshotted, and each token read live, for the
                    // reasons the tunnel loop above gives.
                    let registrations: Vec<derp_types::DerpKey> =
                        derp_tokens.iter().map(|entry| *entry.key()).collect();
                    for (net, pk) in registrations {
                        let Some(token) = derp_tokens.get(&(net, pk)).map(|t| t.value().clone())
                        else {
                            continue;
                        };
                        let key = roomler_core::cluster::directory::derp_key(
                            &net.to_hex(),
                            &derp_cluster::pk_hex(&pk),
                        );
                        if let Err(e) = dir.refresh_if_mine(&key, &token, 90).await {
                            tracing::debug!(network = %net, %e, "derp directory refresh failed");
                        }
                    }
                }
            });
        }
        Ok(state)
    }

    fn enabled(settings: &Settings) -> bool {
        settings.modules.network
    }

    fn capabilities(&self, _tenant: &TenantCtx) -> Capabilities {
        Capabilities::enabled(Self::ID)
    }

    /// Exactly the paths the host mounted before P7a.
    fn routes(&self) -> Router {
        // The per-device sub-routes under the fleet module's `/agent` prefix
        // (the rest of `/tenant/{tenant_id}/agent` is fleet's).
        let agent = Router::new()
            // FR-40 — order the device to retire its overlay key
            // (MANAGE_AGENTS; cap-gated, audited, queued for an offline device).
            .route(
                "/{agent_id}/overlay-key/rotate",
                post(routes::overlay_key::rotate_overlay_key),
            )
            // Roomler SSH — ask for a session on one device. Answers 200 with
            // either where to dial or which gate refused; a denial is a policy
            // outcome the caller must read, not a transport failure.
            .route("/{agent_id}/ssh", post(routes::agent_ssh::request_session))
            // Gate 3's twin, and the same MANAGE_AGENTS-not-SSH_DEVICE split.
            .route("/{agent_id}/ssh-policy", put(routes::agent_ssh::set_policy))
            // FR-19 gate 3 — approve a device as an org relay. MANAGE_AGENTS +
            // EXEC_DEVICE (there is no free permission bit; routes/peer_relay.rs
            // says why), audited on both arms.
            .route(
                "/{agent_id}/peer-relay-policy",
                put(routes::peer_relay::set_policy),
            );

        // roomler-cli routes — same enrollment two-step shape as the agent,
        // but a distinct audience (`TunnelClient` JWT) so a leaked agent token
        // can't impersonate a client and vice-versa.
        let tunnel_client = Router::new()
            .route("/", get(routes::tunnel::list_tunnel_clients))
            .route(
                "/enroll-token",
                post(routes::tunnel::issue_tunnel_enrollment_token),
            )
            // matchit gives the static `/enroll-token` above precedence over
            // this parameterised segment, so there is no shadowing.
            .route(
                "/{client_id}",
                put(routes::tunnel::update_tunnel_client)
                    .delete(routes::tunnel::delete_tunnel_client),
            );
        let tunnel_policy = Router::new()
            .route(
                "/",
                get(routes::tunnel::list_tunnel_policies)
                    .post(routes::tunnel::create_tunnel_policy),
            )
            .route(
                "/{policy_id}",
                get(routes::tunnel::get_tunnel_policy)
                    .put(routes::tunnel::update_tunnel_policy)
                    .delete(routes::tunnel::delete_tunnel_policy),
            );
        // Phase 1 subnet router — admin approves which advertised routes a
        // node may actually route for peers.
        let overlay_node = Router::new()
            .route("/", get(routes::overlay_route::list_overlay_nodes))
            .route(
                "/{node_id}/approved-routes",
                put(routes::overlay_route::set_approved_routes),
            )
            .route(
                "/{node_id}/exit-node",
                put(routes::overlay_route::set_exit_node),
            )
            // Evict a node from the mesh + release its address back to the pool.
            .route(
                "/{node_id}",
                delete(routes::overlay_route::evict_overlay_node),
            );
        // Overlay L3 ACL — shapes the netmap each node receives. `/mode`
        // carries the tenant-wide posture (off | warn | enforce); it is `off`
        // by default so deploying the feature can never black-hole a live mesh.
        let overlay_policy = Router::new()
            .route(
                "/",
                get(routes::overlay_policy::list).post(routes::overlay_policy::create),
            )
            .route(
                "/mode",
                get(routes::overlay_policy::get_mode).put(routes::overlay_policy::set_mode),
            )
            .route(
                "/{policy_id}",
                get(routes::overlay_policy::get)
                    .put(routes::overlay_policy::update)
                    .delete(routes::overlay_policy::delete),
            );
        // FR-19 — peer relays: the org switch + approved-relay listing, and
        // the decision log. Approval itself is on the agent router (gate 3 is
        // per device).
        let peer_relay = Router::new().route(
            "/",
            get(routes::peer_relay::get_settings).put(routes::peer_relay::set_mode),
        );
        let peer_relay_audit = Router::new().route("/", get(routes::peer_relay::audit));
        let ssh_audit = Router::new().route("/", get(routes::agent_ssh::audit));
        let ssh_activity = Router::new().route("/", get(routes::agent_ssh::activity));
        // Roomler SSH — its own org kill-switch (gate 1). A separate switch
        // from the exec one on purpose: allowing bounded diagnostic commands
        // is not the same decision as allowing interactive sessions.
        let ssh_settings = Router::new().route(
            "/",
            get(routes::agent_ssh::get_org_settings).put(routes::agent_ssh::set_org_settings),
        );
        // FR-40 P2 — the org's retired-key switch (off | warn | enforce). Off by
        // default, which is the pre-P2 join and DERP path byte for byte.
        let retired_keys = Router::new().route(
            "/",
            get(routes::overlay_key::get_retired_key_mode)
                .put(routes::overlay_key::set_retired_key_mode),
        );
        // Phase 2 MagicDNS — the tenant's overlay DNS domain + upstreams.
        let magic_dns = Router::new().route(
            "/",
            get(routes::overlay_route::get_magic_dns).put(routes::overlay_route::set_magic_dns),
        );
        // Multi-org P2b — the tenant's overlay address block + the renumber
        // migration onto it. `renumber` defaults to a DRY RUN.
        let overlay_block = Router::new()
            .route("/", get(routes::overlay_block::get_block))
            .route("/renumber", post(routes::overlay_block::renumber))
            // FR-47 P3 — return leaked host ordinals to the recycle pool.
            // Platform-operator only (checked in-handler, like the block
            // reclaim route) and dry-run by default.
            .route(
                "/reconcile-hosts",
                post(routes::overlay_block::reconcile_hosts),
            );
        // Public: enrollment (no user JWT; auth is in-handler — the
        // TunnelClient bearer token — so it rides the no-middleware router).
        // FR-105 — a Windows device's SYSTEM service, with its OWN credential
        // (auth in-handler, the service token): it publishes its SSH endpoint
        // and claims the grants routed to it. Beside fleet's
        // `/agent/service/rpc/*`, which it mirrors.
        let agent_service_ssh = Router::new()
            .route(
                "/service/ssh-host-key",
                put(routes::agent_ssh::publish_service_endpoint),
            )
            .route(
                "/service/ssh/{grant_id}/claim",
                post(routes::agent_ssh::claim_service_grant),
            );
        let public_tunnel = Router::new()
            .route("/enroll", post(routes::tunnel::enroll_tunnel_client))
            .route("/agents", get(routes::tunnel::list_tenant_agents))
            // FR-103 — a client renews its own token (a bounded grace past
            // `exp`, the row checked).
            .route("/renew", post(routes::tunnel::renew_tunnel_client));

        // The unified device listing is NOT here. It joins fleet's agents
        // with this module's tunnel clients and overlay nodes, and P7b put
        // it in this crate on the strength of the graph edge — which left a
        // `remote` profile (fleet + remote, no network) with a devices page
        // whose listing 404s. It is the HOST's composition view
        // (`crates/api/src/routes/device.rs`): fleet rows always, this
        // module's rows only when it is mounted.

        Router::new()
            .nest("/tenant/{tenant_id}/agent", agent)
            .nest("/tenant/{tenant_id}/tunnel-client", tunnel_client)
            .nest("/tenant/{tenant_id}/tunnel-policy", tunnel_policy)
            .nest("/tenant/{tenant_id}/overlay-node", overlay_node)
            .nest("/tenant/{tenant_id}/overlay-acl", overlay_policy)
            .nest("/tenant/{tenant_id}/overlay-retired-keys", retired_keys)
            .nest("/tenant/{tenant_id}/magic-dns", magic_dns)
            .nest("/tenant/{tenant_id}/overlay-block", overlay_block)
            .nest("/tenant/{tenant_id}/peer-relay", peer_relay)
            .nest("/tenant/{tenant_id}/peer-relay-audit", peer_relay_audit)
            .nest("/tenant/{tenant_id}/ssh-audit", ssh_audit)
            .nest("/tenant/{tenant_id}/ssh-activity", ssh_activity)
            .nest("/tenant/{tenant_id}/ssh-settings", ssh_settings)
            .nest("/tunnel-client", public_tunnel)
            .nest("/agent", agent_service_ssh)
            // The block registry is GLOBAL, so reclaiming from it is a
            // platform operation, not a tenant one. Dry-run by default.
            .route(
                "/admin/overlay-block/reclaim",
                post(routes::overlay_block::reclaim),
            )
            // FR-54 — overlay networks whose organization no longer exists.
            // Platform-operator only (checked in-handler), dry-run by default.
            .route(
                "/admin/overlay-network/orphans",
                post(routes::overlay_block::orphans),
            )
            // Platform operators: end the tunnel clients that outlived their
            // owner's org membership (a dry run unless asked).
            .route("/admin/tunnel-clients/prune", post(membership::prune))
            .with_state(self.clone())
    }

    /// The sets for the running deployment's schema switch.
    fn indexes(&self) -> Vec<IndexSet> {
        self.indexes_for(self.settings.overlay.multi_block_enabled)
    }

    /// The twelve collections this module owns, for an explicit `multi_block`
    /// schema. The specs are the ones the db crate's plan held before P7a, in
    /// the plan's order, plus the two FR-40 P2 added to `overlay_nodes` and
    /// FR-158 P2's `tunnel_sessions`.
    fn indexes_for(&self, multi_block: bool) -> Vec<IndexSet> {
        // Multi-org P2b — the GLOBAL overlay block registry. Deliberately NOT
        // tenant-scoped: its entire job is guaranteeing that two tenants can
        // never hold overlapping slices of 100.64.0.0/10.
        //
        // `slot` unique is the structural half of that guarantee — the
        // allocator computes aligned, monotonic starts, so two racers either
        // collide on the same slot (this index arbitrates) or claim disjoint
        // ranges. Without it the allocator would need a lock.
        //
        // `network_id` unique is scoped to ASSIGNED rows: a renumbered tenant
        // keeps its quarantined predecessors forever (they hold their slots
        // out of circulation), and only one of its blocks may be live at a
        // time. FR-47 P5c — `slot` unique is what makes overlap
        // unrepresentable and is ALWAYS present. The `network_id`
        // partial-unique is the separate "one assigned block per network"
        // rule, which multi-block removes.
        let mut overlay_block_indexes = vec![
            index_unique(bson::doc! { "slot": 1 }),
            // The allocator's "highest end" probe — one indexed sort+limit.
            index(bson::doc! { "end_slot": -1 }),
            index(bson::doc! { "tenant_id": 1 }),
        ];
        let mut overlay_block_ops = Vec::new();
        if multi_block {
            // Drop the guard rather than merely stop creating it: a
            // deployment that ran single-block already HAS the index, and an
            // existing index would refuse the second block with a duplicate
            // key — which the allocator's retry loop would then misreport as
            // "lost too many races" rather than as the schema problem it is.
            // The drop runs in `apply_op`, which tolerates both "nothing to
            // drop" outcomes (27 and 26) — see the comment there for why both
            // are normal.
            overlay_block_ops.push(IndexOp::DropIndexIfPresent {
                index: "network_id_1",
                why: "multi-block schema — one-block-per-network guard removed",
            });
            // FR-68 AC4 — what replaces that guard. A network's address
            // space is its assigned blocks concatenated in `seq` order, so
            // two ASSIGNED blocks at one position would silently re-point
            // every ordinal above them. Single-block never needed this (one
            // assigned block per network, so one position); multi-block
            // makes it the structural half of the guarantee: a concurrent
            // carve or grow of the same network collides on this index, and
            // the allocator's re-read of the position returns the winner's
            // row instead of inserting a twin. The plain read index it
            // replaces has the same key pattern, so it is dropped first —
            // under a DISTINCT name below, or the drop would find the
            // replacement on every later boot.
            overlay_block_ops.push(IndexOp::DropIndexIfPresent {
                index: "network_id_1_seq_1",
                why: "multi-block schema — the plain (network_id, seq) read index is \
                      replaced by the assigned-unique position guard",
            });
            overlay_block_indexes.push(index_unique_partial_named(
                bson::doc! { "network_id": 1, "seq": 1 },
                bson::doc! { "state": "assigned" },
                "network_id_1_seq_1_assigned",
            ));
        } else {
            // Multi-block reads a network's blocks in allocation order; under
            // single-block there is one, so this is a plain read index.
            overlay_block_indexes.push(index(bson::doc! { "network_id": 1, "seq": 1 }));
            overlay_block_indexes.push(index_unique_partial(
                bson::doc! { "network_id": 1 },
                bson::doc! { "state": "assigned" },
            ));
        }

        vec![
            // tunnel clients — same uniqueness contract as agents
            // (re-enroll-on-same-machine rehydrates the soft-deleted row in
            // place). `owner_user_id` index speeds the "my tunnel clients"
            // view on the user-facing dashboard.
            IndexSet {
                collection: "tunnel_clients",
                pre_ops: Vec::new(),
                indexes: vec![
                    index_unique(bson::doc! { "tenant_id": 1, "machine_id": 1 }),
                    // FR-159 — the id an install keeps on its machine: one row
                    // per install. Partial on a STRING value, because a row
                    // no FR-159 client has claimed holds none, and many such
                    // rows coexist. Like the `machine_id` index it covers
                    // removed rows: a removed client is revived in place, so
                    // the `deleted_at` partial of the overlay indexes does not
                    // apply. `$type`, never `{instance_id: null}`.
                    index_unique_partial(
                        bson::doc! { "tenant_id": 1, "instance_id": 1 },
                        bson::doc! { "instance_id": { "$type": "string" } },
                    ),
                    index(bson::doc! { "tenant_id": 1, "status": 1 }),
                    index(bson::doc! { "owner_user_id": 1 }),
                ],
            },
            // Overlay networks — one IPAM row per tenant. Unique on tenant_id
            // so `get_or_create` races collapse to one network.
            IndexSet {
                collection: "overlay_networks",
                pre_ops: Vec::new(),
                indexes: vec![index_unique(bson::doc! { "tenant_id": 1 })],
            },
            IndexSet {
                collection: "overlay_blocks",
                pre_ops: overlay_block_ops,
                indexes: overlay_block_indexes,
            },
            // Overlay nodes — virtual-LAN membership above agents/tunnel_clients.
            //
            // All three unique indexes are scoped to LIVE rows, because
            // removing a device from the fleet TOMBSTONES its node in place
            // (keeping the address and name as the forensic record of who
            // held them) and returns the host number to
            // `overlay_networks.free_hosts` for reuse. A non-scoped unique
            // index would let a tombstone go on holding its IP and its name
            // forever, which is exactly the leak the release feature exists
            // to close.
            //
            // The filter is `$type: "null"`, NOT `{deleted_at: null}`:
            // equality-to-null in Mongo also matches ABSENT, whereas `$type`
            // matches only an explicit BSON null. `OverlayNode.deleted_at` is
            // declared without `skip_serializing_if`/`serde(default)`, so it
            // is written on every insert and required on every read —
            // "absent" is unreachable and `$type` is exact. Tradeoff: a
            // `$type`-filtered partial index is NOT usable by the planner for
            // a `{deleted_at: null}` query predicate. That is fine — these
            // three enforce uniqueness; the plain (tenant_id, network_id,
            // deleted_at) index below is what serves the netmap build query.
            IndexSet {
                collection: "overlay_nodes",
                pre_ops: Vec::new(),
                indexes: vec![
                    // Rehydrate key. Many tombstones per machine (a machine
                    // can be removed and re-enrolled repeatedly, taking a
                    // fresh lease each time) must coexist with AT MOST ONE
                    // live row.
                    index_unique_partial(
                        bson::doc! { "tenant_id": 1, "machine_id": 1 },
                        bson::doc! { "deleted_at": { "$type": "null" } },
                    ),
                    // No two LIVE nodes share an overlay address.
                    index_unique_partial(
                        bson::doc! { "tenant_id": 1, "network_id": 1, "overlay_ip": 1 },
                        bson::doc! { "deleted_at": { "$type": "null" } },
                    ),
                    index(bson::doc! { "tenant_id": 1, "network_id": 1, "deleted_at": 1 }),
                    // Phase 0 — per-network-unique node name (MagicDNS). The
                    // `name > ""` half keeps the empty names on pre-Phase-0
                    // rows (backfilled on next rejoin) from colliding; the
                    // `deleted_at` half releases the name on removal so the
                    // next device can take it.
                    index_unique_partial(
                        bson::doc! { "tenant_id": 1, "network_id": 1, "name": 1 },
                        bson::doc! { "$and": [
                            { "name": { "$gt": "" } },
                            { "deleted_at": { "$type": "null" } },
                        ] },
                    ),
                    // Backs the by-node_ref lookups on the removal paths.
                    index(bson::doc! { "tenant_id": 1, "node_ref.id": 1 }),
                    // FR-40 P2 — `wg_key_taken_by_other`, run on every join,
                    // was an unindexed `find_one`. Plain, not partial: its
                    // `deleted_at: null` predicate cannot use a `$type`
                    // partial index (see above).
                    index(bson::doc! { "network_id": 1, "wg_public_key": 1 }),
                    // FR-40 P2 — the retired-key ledger, read network-wide
                    // (live rows and tombstones) at a join and at a DERP
                    // registration. Multikey over the array.
                    index(bson::doc! { "network_id": 1, "retired_keys.public_key": 1 }),
                ],
            },
            // Tunnel policies — tenant-scoped allowlists. The server-side ACL
            // gate fetches `list_active_for_tenant(tenant_id)` on every
            // TcpForwardRequest; the (tenant_id, deleted_at) compound index
            // covers that query precisely.
            IndexSet {
                collection: "tunnel_policies",
                pre_ops: Vec::new(),
                indexes: vec![
                    index(bson::doc! { "tenant_id": 1, "deleted_at": 1 }),
                    index(bson::doc! { "tenant_id": 1, "name": 1 }),
                ],
            },
            // Tunnel audit log — 90-day retention mirroring remote_audit.
            // Compound index on (tenant_id, dst_host, at) backs the admin
            // "who connected to X in the last 7 days?" query in T4. The
            // standalone (session_id, at) entry mirrors the remote_audit
            // pattern for per-session reconstruction.
            IndexSet {
                collection: "tunnel_audit",
                pre_ops: Vec::new(),
                indexes: vec![
                    index(bson::doc! { "tunnel_session_id": 1, "at": 1 }),
                    index(bson::doc! { "tenant_id": 1, "dst_host": 1, "at": -1 }),
                    index(bson::doc! { "tenant_id": 1, "at": -1 }),
                    index_ttl(bson::doc! { "at": 1 }, 90 * 24 * 60 * 60),
                ],
            },
            // FR-158 P2: a tunnel session kept across its sockets' drops. The
            // two half indexes serve a device's open records as either half (a
            // removal), `{ended_at, resume_by}` the sweep, and `expires_at`
            // retention, always set (O7 b): 30 days past the last attach while
            // whole, a day past `resume_by` while a half is away, a week past
            // the end.
            IndexSet {
                collection: "tunnel_sessions",
                pre_ops: Vec::new(),
                indexes: vec![
                    index(bson::doc! { "client.id": 1, "ended_at": 1, "created_at": 1 }),
                    index(bson::doc! { "exit.agent_id": 1, "ended_at": 1, "created_at": 1 }),
                    index(bson::doc! { "ended_at": 1, "resume_by": 1 }),
                    index_ttl(bson::doc! { "expires_at": 1 }, 0),
                ],
            },
            // FR-40 overlay-key rotation orders — who ordered which device to
            // retire its key, dispatched or refused. Same 90-day TTL as the
            // other audit logs.
            IndexSet {
                collection: "key_rotation_audit",
                pre_ops: Vec::new(),
                indexes: vec![
                    index(bson::doc! { "tenant_id": 1, "at": -1 }),
                    index(bson::doc! { "agent_id": 1, "at": -1 }),
                    index_ttl(bson::doc! { "at": 1 }, 90 * 24 * 60 * 60),
                ],
            },
            // FR-19 peer-relay decisions — approvals (who made a device a
            // relay) and mints (what was routed through it), granted or
            // refused. `agent_id` answers both halves of the incident-review
            // question in one query, `requester_node_id` is what a rate-limit
            // forensics pass walks, and the TTL is the same 90 days as the
            // other decision logs: making a device a chokepoint for the
            // tenant's traffic is the same class of event as opening exec on
            // it.
            IndexSet {
                collection: "peer_relay_audit",
                pre_ops: Vec::new(),
                indexes: vec![
                    index(bson::doc! { "tenant_id": 1, "at": -1 }),
                    index(bson::doc! { "tenant_id": 1, "agent_id": 1, "at": -1 }),
                    index(bson::doc! { "tenant_id": 1, "requester_node_id": 1, "at": -1 }),
                    index_ttl(bson::doc! { "at": 1 }, 90 * 24 * 60 * 60),
                ],
            },
            // Roomler-SSH grant decisions. Same three questions as
            // `exec_audit`, same 90-day TTL — an SSH session is the bigger
            // power of the two, so its log must not be the shorter-lived one.
            IndexSet {
                collection: "ssh_audit",
                pre_ops: Vec::new(),
                indexes: vec![
                    index(bson::doc! { "tenant_id": 1, "at": -1 }),
                    index(bson::doc! { "agent_id": 1, "at": -1 }),
                    index(bson::doc! { "tenant_id": 1, "user_id": 1, "at": -1 }),
                    index_ttl(bson::doc! { "at": 1 }, 90 * 24 * 60 * 60),
                ],
            },
            // Roomler-SSH session activity (P8) — what devices REPORT doing
            // inside a session, as opposed to `ssh_audit`'s record of what the
            // server DECIDED. Separate collection on purpose (see
            // `SshActivityEvent`): one is authoritative, the other is a claim
            // by the host. Same 90-day TTL, and `grant_id` is indexed because
            // correlating a reported action back to the authoritative
            // decision row is the main thing a reader does here.
            IndexSet {
                collection: "ssh_activity",
                pre_ops: Vec::new(),
                indexes: vec![
                    index(bson::doc! { "tenant_id": 1, "at": -1 }),
                    index(bson::doc! { "agent_id": 1, "at": -1 }),
                    index(bson::doc! { "tenant_id": 1, "grant_id": 1, "at": -1 }),
                    index_ttl(bson::doc! { "at": 1 }, 90 * 24 * 60 * 60),
                ],
            },
            // Wave 3 — per-user usage reads scan the tunnel audit by (user,
            // time); its tenant-leading indexes could not serve a cross-org
            // "what did this user do" query.
            IndexSet {
                collection: "tunnel_audit",
                pre_ops: Vec::new(),
                indexes: vec![index(bson::doc! { "user_id": 1, "at": -1 })],
            },
            // FR-105 — SSH grants waiting for a Windows device's SYSTEM
            // service, as `exec_pending` holds its commands. `grant_id` is
            // unique: the claim, the cancel and the waiter's poll each address
            // ONE row by it. The TTL only keeps the collection small; a stale
            // claim is refused by the claim's own `claim_by` filter.
            IndexSet {
                collection: "ssh_pending",
                pre_ops: Vec::new(),
                indexes: vec![
                    index_unique(bson::doc! { "grant_id": 1 }),
                    index_ttl(bson::doc! { "expires_at": 1 }, 0),
                ],
            },
        ]
    }

    /// The inverse edges: the agent cascade (the overlay lease release BEFORE the row delete
    /// and once more after it, before the kick, #4674; the MagicDNS rename propagation; the
    /// tunnel-busy answer to fleet's nudge), the tenant cascade (release
    /// every mesh node, quarantine the block) and the membership cascade (a
    /// person's tunnel clients end with their org membership) — registered
    /// under this module's id, run in `HOOK_ORDER`.
    fn hooks(&self) -> Hooks {
        Hooks {
            fleet: Some(Arc::new(hooks::NetworkHooks {
                state: self.clone(),
            })),
            tenant: Some(Arc::new(hooks::NetworkTenantHooks {
                state: self.clone(),
            })),
            membership: Some(Arc::new(membership::MembershipHooks::new(self.clone()))),
        }
    }

    /// `/derp` — the pubkey-addressed relay for the both-UDP-blocked carrier
    /// tier — is this module's upgrade endpoint (P7b). The host mounts it at
    /// the root next to `/ws`; the path never moves (agents dial it across
    /// every release).
    fn ws(&self) -> WsRegistration {
        WsRegistration {
            handlers: Vec::new(),
            upgrades: vec![UpgradeSpec {
                path: "/derp",
                router: Router::new()
                    .route("/derp", get(derp::derp_upgrade))
                    .with_state(self.clone()),
            }],
        }
    }

    /// C-6 — release the directory records for the tunnel sessions and derp
    /// registrations this pod owns (and, #4553, its tunnel clients' presence
    /// records), so a graceful deploy hands each entity off with a
    /// ZERO-length ownerless window instead of waiting out the TTLs. Runs
    /// before fleet's agent sweep (reverse composition order),
    /// exactly where the host's `shutdown_cleanup` ran it.
    fn shutdown(&self) -> impl std::future::Future<Output = ()> + Send {
        let state = self.clone();
        async move {
            let Some(dir) = &state.cluster_directory else {
                return;
            };
            // #4553 — tunnel-client presence records: the client reads
            // offline on the survivor until it reconnects there, never online
            // for a TTL after its socket died with this pod. Compare-and-
            // delete, so a reconnect that already claimed the record on the
            // survivor keeps it.
            for (client, token) in state.fleet.tunnel_client_sockets.take_tokens() {
                let _ = dir
                    .release(
                        &roomler_core::cluster::directory::tunnel_client_key(&client.to_hex()),
                        &token,
                    )
                    .await;
            }
            // Tunnel session records (their sessions die with this pod; the
            // CLI redials and re-opens on the survivor). A kept session's
            // record in `tunnel_sessions` stays: the survivor's sweep ends it
            // at its `resume_by`, or a claim does.
            let held: Vec<(ObjectId, String)> = state
                .tunnel_presence_tokens
                .iter()
                .map(|e| (*e.key(), e.value().clone()))
                .collect();
            for (sid, token) in held {
                state.tunnel_presence_tokens.remove(&sid);
                let _ = dir
                    .release(
                        &roomler_core::cluster::directory::tunnel_key(&sid.to_hex()),
                        &token,
                    )
                    .await;
            }
            // Derp registrations (+ the per-network member index, so the
            // survivor's convergence sweep sees a clean roster).
            let held: Vec<(derp_types::DerpKey, String)> = state
                .derp_presence_tokens
                .iter()
                .map(|e| (*e.key(), e.value().clone()))
                .collect();
            for ((net, pk), token) in held {
                state.derp_presence_tokens.remove(&(net, pk));
                let net_hex = net.to_hex();
                let member = derp_cluster::pk_hex(&pk);
                if let Ok(true) = dir
                    .release(
                        &roomler_core::cluster::directory::derp_key(&net_hex, &member),
                        &token,
                    )
                    .await
                {
                    let _ = dir
                        .set_remove(
                            &roomler_core::cluster::directory::derpnet_key(&net_hex),
                            &member,
                        )
                        .await;
                }
            }
        }
    }
}
