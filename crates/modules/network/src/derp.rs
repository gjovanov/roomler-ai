// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! `/derp` — a pubkey-addressed WebSocket relay for the both-UDP-blocked
//! overlay carrier tier (NAT-traversal Phase D, DERP).
//!
//! # Why this exists
//!
//! The overlay carrier cascade (LAN-direct → public-direct → srflx-punch →
//! single-relay) covers every peer pair EXCEPT one: two nodes that are BOTH on
//! all-UDP-blocked networks (a strict corp firewall that permits only
//! TCP/TLS-443). Single-relay provably can't serve them — exactly one side must
//! be the raw-UDP dialer, and neither has UDP. DERP breaks the deadlock because
//! **both peers dial OUT** over TCP/TLS-443 to this rendezvous relay: no UDP, no
//! inbound-reachable allocation, no TURN permission model. It's Tailscale's
//! DERP, scoped to a single overlay network.
//!
//! # What the relay does
//!
//! It is a dumb, opaque, pubkey-keyed forwarder. A node opens ONE `/derp` WSS,
//! sends its 32-byte WireGuard public key as the first (registration) frame,
//! then exchanges binary data frames of the form `[dst_pubkey(32) || payload]`.
//! The relay rewrites the prefix to the SENDER's pubkey and delivers
//! `[src_pubkey(32) || payload]` to the destination — but ONLY to a peer
//! registered in the **same overlay network** (hard tenant/network isolation,
//! the same scope the netmap fan-out enforces). The payload is opaque WG
//! ciphertext; the relay never inspects or decrypts it — WireGuard is
//! end-to-end between the two nodes.
//!
//! The server pings each socket every 30 s from its write task, and ends one
//! that has delivered no frame for 90 s as a lost link, its registration with
//! it; the registration frame is awaited under the same deadline (#4600).
//!
//! # Security
//!
//! - **Auth**: the agent JWT, same audience as `/ws?role=agent`
//!   (`verify_agent_token`). The DB is authoritative for the agent's tenant, so
//!   a forged tenant claim can't widen scope.
//! - **Registration authz**: a node may only register a pubkey that matches its
//!   OWN `overlay_nodes.wg_public_key` — it can't claim a peer's key to
//!   intercept that peer's frames.
//! - **Network scoping**: a frame is delivered only to a pubkey registered in
//!   the sender's own network. The `(network_id, pubkey)` registry key makes a
//!   cross-network delivery structurally impossible.
//! - **Token generation (FR-155 P1d)**: while the token rotation is on, a
//!   registration admits only the device's current token generation, and a
//!   rotation ends the device's registrations below its new generation on
//!   every pod ([`crate::derp_rotation`]).
//!
//! Placement (v1): on the `roomler2` API pods (hostNetwork, :443), behind the
//! dedicated `/derp` nginx `location`. The registry is in-memory on a
//! single-replica Recreate deployment, so a web deploy severs all DERP links
//! (they rebuild via the carrier `dead` latch) and it can't scale past one
//! replica — fine for the handful of corp pairs this tier serves.
use crate::NetworkState;
use crate::derp_acl::DerpAclCache;
use crate::overlay::{NodeIdentity, current_node};
use axum::{
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bson::oid::ObjectId;
use dashmap::DashMap;
use futures::{SinkExt, Stream, StreamExt};
use roomler_ai_remote_control::models::{OverlayNode, RetiredKey, RetiredKeyMode};
use roomler_core::ws::upgrade::{WsParams, native_credential, with_challenge};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::time::Sleep;
use tracing::{info, warn};

// FR-69 P7a — the registry's key and map types moved to the network module
// with the overlay engine that addresses them; re-exported under their old
// names so every path in this crate reads as before.
pub use crate::derp_types::{DerpCancelRegistry, DerpKey, DerpPubKey, DerpRegistry};
mod drop_lines;
use drop_lines::{DropLines, drop_log_due};
/// Per-connection outbound queue depth. Bounded so a slow or hostile consumer
/// can't grow the relay's memory without bound; on overflow we DROP the frame
/// (WG/QUIC are loss-tolerant — a dropped carrier datagram just retransmits).
const DERP_SEND_QUEUE: usize = 256;
/// Max DERP frame = `[pubkey(32) || WG-carrier datagram]`. The carrier datagram
/// stays ≤ the overlay MTU (~1280–1420) + WG overhead; 2 KiB matches the relay
/// carrier's `MAX_DATAGRAM` with headroom for the 32-byte pubkey prefix and is
/// comfortably ≥ `mtu + WG_OVERHEAD + 32`.
const DERP_MAX_FRAME: usize = 2048;
/// Server→client keepalive Ping cadence on every `/derp` connection. Must sit
/// WELL inside the shortest idle timeout on the path — HAProxy fronts the
/// pods with `timeout client/server 300s` and NO `timeout tunnel`, so an
/// idle standby link dies at 300 s without this (field 2026-08-16: the
/// synchronized 21:55:37Z disconnect wave one idle window after post-roll
/// traffic settled). 30 s matches the control-WS keepalive convention and
/// gives 10× headroom.
const DERP_KEEPALIVE: Duration = Duration::from_secs(30);
/// #4600 — how many keepalive periods with no frame from the node end its
/// socket, as a lost link: 90 s. Every daemon that dials `/derp` reads its
/// socket for the socket's whole life and answers each Ping (since
/// agent-v0.3.0-rc.203, `agents/roomlerd/src/derp.rs`), so a healthy idle
/// node delivers a frame every period, and since agent-v0.3.0-rc.293 it pings
/// every 25 s on its own too. A late or lost frame never ends it, and a node
/// that went without closing (a laptop that slept, a NAT that dropped its
/// mapping) is ended 90 s after its last frame, its registration with it.
const DERP_SILENT_PERIODS: u32 = 3;
/// The keepalive period and the receive deadline a `/derp` socket runs:
/// [`DERP_KEEPALIVE`] and [`DERP_SILENT_PERIODS`] of it, or a test's period
/// (`rc.derp_ping_every`, which no deployment can set).
fn keepalive(rc: &roomler_ai_config::RcSettings) -> (Duration, Duration) {
    let every = rc.derp_ping_every.unwrap_or(DERP_KEEPALIVE);
    (every, every * DERP_SILENT_PERIODS)
}
/// Lifetime counters for the two forward-path drop classes. A missing dst is
/// byte-identical to peer-offline from the sender's side, so the count is the
/// ONLY server-side evidence of a one-way DERP pair (the split-brain class).
static DERP_MISS_TOTAL: AtomicU64 = AtomicU64::new(0);
static DERP_FULL_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Per-(network, dst) pacing for the drop evidence lines — WG retries at
/// handshake rate (~every 5 s per pair), so an unpaced log would emit
/// hundreds of identical lines per dead pair per minute.
static MISS_LOG_AT: LazyLock<DropLines> = LazyLock::new(DropLines::default);
static FULL_LOG_AT: LazyLock<DropLines> = LazyLock::new(DropLines::default);
/// R4 — tunnel-leg shaping. The `quic-derp-v1` tunnel flavor multiplexes
/// QUIC over this relay, and unlike the WG floor traffic the plane was
/// sized for, a tunnel can be an elephant flow (a git clone). Per
/// (network, src) token bucket, applied ONLY to tunnel-class payloads
/// (neither a whole WG header nor a disco frame — the same classifier both mux ends use);
/// WG + disco frames are never shaped. ~3 Mbit/s sustained with a 1 MiB
/// burst: the leg is a last resort whose job is "usable", not "fast", and
/// a modest cap keeps the floor honest for every other tenant on the pod.
static DERP_TUNNEL_SHAPED_TOTAL: AtomicU64 = AtomicU64::new(0);
static TUNNEL_SHAPE_LOG_AT: LazyLock<DropLines> = LazyLock::new(DropLines::default);
static TUNNEL_BUCKETS: LazyLock<DashMap<DerpKey, std::sync::Mutex<(f64, Instant)>>> =
    LazyLock::new(DashMap::new);
const TUNNEL_RATE_BYTES_PER_SEC: f64 = 375_000.0; // ~3 Mbit/s sustained
const TUNNEL_BURST_BYTES: f64 = 1_048_576.0; // 1 MiB burst
/// FR-115 P4a — bulk frames dropped by the relay allowance (an org past its
/// plan's monthly relay, `crate::relay_allowance`), and their paced log.
static DERP_ALLOWANCE_SHAPED_TOTAL: AtomicU64 = AtomicU64::new(0);
static ALLOWANCE_LOG_AT: LazyLock<DropLines> = LazyLock::new(DropLines::default);
/// #4805 — frames the overlay ACL denies, counted for the life of the
/// process, and when each network and sending node last had a line
/// ([`acl_denied`]).
static DERP_ACL_DENIED_TOTAL: AtomicU64 = AtomicU64::new(0);
static ACL_LOG_AT: LazyLock<DropLines> = LazyLock::new(DropLines::default);
/// Debit `len` bytes from the (network, src) tunnel bucket; `false` = over
/// budget, drop the frame (QUIC retransmits under its congestion control,
/// which converges onto the sustained rate).
fn tunnel_budget_permits(network_id: ObjectId, src: &DerpPubKey, len: usize) -> bool {
    let entry = TUNNEL_BUCKETS
        .entry((network_id, *src))
        .or_insert_with(|| std::sync::Mutex::new((TUNNEL_BURST_BYTES, Instant::now())));
    let mut bucket = entry.lock().unwrap();
    let now = Instant::now();
    let refill = now.duration_since(bucket.1).as_secs_f64() * TUNNEL_RATE_BYTES_PER_SEC;
    bucket.0 = (bucket.0 + refill).min(TUNNEL_BURST_BYTES);
    bucket.1 = now;
    if bucket.0 >= len as f64 {
        bucket.0 -= len as f64;
        true
    } else {
        false
    }
}
// ── FR-20 collection point A — per-network relayed bytes ─────────────
//
// Accumulated lock-free on the forward path and drained by
// `spawn_derp_usage_flush` every `USAGE_FLUSH`. Keyed by NETWORK because that
// is what `forward_frame` holds; the flusher resolves network → tenant, which
// is a query it can afford and the hot path cannot.
static DERP_NETWORK_BYTES: LazyLock<DashMap<ObjectId, AtomicU64>> = LazyLock::new(DashMap::new);
const USAGE_FLUSH: Duration = Duration::from_secs(60);
/// Add `n` relayed bytes for `network_id`.
///
/// Steady state is a DashMap `get` (hash + shard read-lock) followed by one
/// relaxed atomic add — the lookup dominates, not the atomic. Measured by
/// `bench_add_network_bytes_cost` below; see FR-20 for the numbers and what
/// they mean against the fleet's real frame rate.
fn add_network_bytes(network_id: ObjectId, n: u64) {
    if let Some(c) = DERP_NETWORK_BYTES.get(&network_id) {
        c.fetch_add(n, Ordering::Relaxed);
        return;
    }
    // First frame for this network on this pod. `or_insert` races benignly —
    // whichever writer lands second adds onto the winner's counter.
    DERP_NETWORK_BYTES
        .entry(network_id)
        .or_insert_with(|| AtomicU64::new(0))
        .fetch_add(n, Ordering::Relaxed);
}
/// Take and zero every network's accumulated bytes.
///
/// `swap(0)` rather than remove-and-reinsert: a frame arriving mid-drain lands
/// on the live counter and is carried into the NEXT bucket instead of being
/// lost to a removed entry.
fn drain_network_bytes() -> Vec<(ObjectId, u64)> {
    DERP_NETWORK_BYTES
        .iter()
        .filter_map(|e| {
            let n = e.value().swap(0, Ordering::Relaxed);
            (n > 0).then(|| (*e.key(), n))
        })
        .collect()
}
/// FR-20 P1 — drain the per-network byte counters into `stats_usage` every
/// [`USAGE_FLUSH`].
///
/// Runs on both pods. Each writes only the bytes IT relayed, into the same
/// deterministic `_id`, and Mongo's `$inc` sums them — so no lease and no
/// leader election is needed for the ledger to be correct on a 2-pod
/// deployment.
pub fn spawn_derp_usage_flush(state: NetworkState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(USAGE_FLUSH);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if !state.settings.stats.enabled {
                continue;
            }
            let drained = drain_network_bytes();
            if drained.is_empty() {
                continue;
            }
            // ONE query for every network in this batch, not one per network:
            // the flusher runs while frames keep arriving, so its cost has to
            // stay flat in the number of active tenants.
            let ids: Vec<ObjectId> = drained.iter().map(|(id, _)| *id).collect();
            let mut tenant_of: std::collections::HashMap<ObjectId, ObjectId> =
                std::collections::HashMap::new();
            match state
                .overlay_networks
                .base
                .find_many(bson::doc! { "_id": { "$in": &ids } }, None)
                .await
            {
                Ok(rows) => {
                    for n in rows {
                        if let Some(nid) = n.id {
                            tenant_of.insert(nid, n.tenant_id);
                        }
                    }
                }
                Err(e) => {
                    // Drop this batch rather than retry: `$inc` is additive, so
                    // a retry that partially succeeded would double-bill. An
                    // under-reported minute is the cheaper error.
                    warn!(%e, batches = drained.len(), "fr-20: usage flush skipped (network lookup failed)");
                    continue;
                }
            }
            let now = bson::DateTime::now().timestamp_millis() / 1000;
            let (mut written, mut unattributed) = (0u64, 0u64);
            for (network_id, bytes) in drained {
                let Some(tenant_id) = tenant_of.get(&network_id).copied() else {
                    // The network row is gone (tenant deleted mid-bucket).
                    // Counted and logged, never guessed at — an unattributed
                    // byte must not become a wrongly-attributed one.
                    unattributed += bytes;
                    continue;
                };
                if let Err(e) = state
                    .stats
                    .add_usage(
                        tenant_id,
                        roomler_ai_services::dao::stats::Meter::DerpBytes,
                        now,
                        bytes as i64,
                    )
                    .await
                {
                    warn!(%tenant_id, %e, "fr-20: usage bucket write failed (bucket under-reports)");
                    continue;
                }
                written += bytes;
            }
            if unattributed > 0 {
                warn!(
                    unattributed_bytes = unattributed,
                    "fr-20: relayed bytes could not be attributed to a tenant"
                );
            }
            if written > 0 {
                tracing::debug!(derp_bytes = written, "fr-20: usage flushed");
            }
        }
    });
}
/// First 8 hex chars of a pubkey — enough to correlate registration,
/// forward-drop, and client-side lines without dumping whole keys.
pub fn pk8(pk: &DerpPubKey) -> String {
    pk.iter().take(4).map(|b| format!("{b:02x}")).collect()
}
/// #4805 — count a frame the overlay ACL denies in `count`, and log it when
/// its key in `lines`, the network and the node that sent it, is due at
/// `now`; `true` when this one was logged.
fn acl_denied(
    count: &AtomicU64,
    lines: &DropLines,
    network_id: ObjectId,
    src: &DerpPubKey,
    dst: &DerpPubKey,
    now: Instant,
) -> bool {
    let total = count.fetch_add(1, Ordering::Relaxed) + 1;
    let due = drop_log_due(lines, &(network_id, *src), now);
    if due {
        info!(
            %network_id,
            src = %pk8(src),
            dst = %pk8(dst),
            derp_acl_denied_total = total,
            "derp: dropped a frame the overlay ACL denies"
        );
    }
    due
}
/// Minute-cadence census of this pod's DERP registry: per-network entry
/// counts, plus the two lifetime drop counters. One greppable line per pod
/// per minute while anything is registered (and one final line on the
/// transition to empty) — the ground truth the split-brain diagnosis
/// compares against clients' "connected + registered" claims.
pub fn spawn_registry_census(state: &NetworkState) {
    let reg = state.derp_registry.clone();
    let pod = state.pod.pod_id.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_summary = String::new();
        loop {
            tick.tick().await;
            let mut per_net: std::collections::BTreeMap<String, usize> = Default::default();
            for e in reg.iter() {
                *per_net.entry(e.key().0.to_hex()).or_default() += 1;
            }
            let summary = per_net
                .iter()
                .map(|(n, c)| format!("{n}={c}"))
                .collect::<Vec<_>>()
                .join(" ");
            // Quiet only while empty AND already reported empty.
            if summary.is_empty() && last_summary.is_empty() {
                continue;
            }
            info!(
                %pod,
                entries = reg.len(),
                networks = per_net.len(),
                %summary,
                derp_miss_total = DERP_MISS_TOTAL.load(Ordering::Relaxed),
                derp_full_total = DERP_FULL_TOTAL.load(Ordering::Relaxed),
                "derp registry census"
            );
            last_summary = summary;
        }
    });
}
/// The `/derp` upgrade, judged on the credential [`derp_upgrade`] found: every
/// check is the same whichever carrier brought it (#3656).
async fn admit(
    state: NetworkState,
    token: Option<String>,
    tid: Option<String>,
    ws: WebSocketUpgrade,
) -> Response {
    // DERP is agent-only: no cookie jar on this side, and a browser must never
    // be able to register as a relay node, so a credential (header or query)
    // stays REQUIRED here, though `WsParams::token` is optional for `/ws`.
    let Some(token) = token.as_deref() else {
        return Response::builder()
            .status(401)
            .body("Unauthorized (derp)".into())
            .unwrap();
    };
    let claims = match state.auth.verify_agent_token(token) {
        Ok(c) => c,
        Err(_) => {
            return Response::builder()
                .status(401)
                .body("Unauthorized (derp)".into())
                .unwrap();
        }
    };
    // S6 — DERP relays are pod-local: two mesh peers only meet if their
    // /derp sockets land on the SAME pod, so the LB hashes on `tid` and
    // the server rejects a present-but-wrong claim.
    if let Some(t) = &tid
        && t != &claims.tenant_id
    {
        return Response::builder()
            .status(403)
            .body("tid does not match token tenant".into())
            .unwrap();
    }
    let agent_id = match ObjectId::parse_str(&claims.sub) {
        Ok(id) => id,
        Err(_) => {
            return Response::builder()
                .status(400)
                .body("Invalid device ID".into())
                .unwrap();
        }
    };
    let tenant_id = match ObjectId::parse_str(&claims.tenant_id) {
        Ok(id) => id,
        Err(_) => {
            return Response::builder()
                .status(400)
                .body("Invalid tenant ID".into())
                .unwrap();
        }
    };
    // The agent's row is the revocation list — an agent token is valid for a
    // year, so its signature says nothing about whether we still accept the
    // device. DELETION was already covered here by accident: the cascade
    // tombstones the overlay node, and `current_node` below is live-scoped, so
    // a deleted agent found no node. QUARANTINE was not — it leaves the node
    // row alone, so a quarantined device kept relaying through DERP.
    //
    // Checked BEFORE the upgrade: refusing the handshake is a clean signal,
    // whereas accepting and then dropping looks like a network fault to a
    // client that marks its mux "up" on send.
    //
    // ANY, not live (#1821): the tombstone is what this read is for — a
    // removed device is refused with its REASON in the log, and the `Err` arm
    // keeps meaning "the row could not be read", which is a different fault.
    match state
        .fleet
        .agents
        .find_any_in_tenant(tenant_id, agent_id)
        .await
    {
        Ok(agent) => {
            if let Some(reason) = roomler_ai_mod_fleet::auth_agent::refusal_reason(&agent) {
                info!(%agent_id, %tenant_id, reason, "derp: REFUSED before upgrade");
                return Response::builder()
                    .status(401)
                    .body("Unauthorized (derp)".into())
                    .unwrap();
            }
            // FR-103 — a token minted before the device was removed, or
            // before its token rotation (FR-155).
            if let Some(reason) = roomler_ai_mod_fleet::auth_agent::generation_refusal(
                claims.generation,
                agent.token_gen,
                roomler_ai_mod_fleet::auth_agent::generation_from_rotation(&agent),
                state.fleet.settings.rc.token_generation_check,
            ) {
                info!(%agent_id, %tenant_id, reason, row_gen = agent.token_gen, "derp: REFUSED before upgrade");
                return Response::builder()
                    .status(401)
                    .body("Unauthorized (derp)".into())
                    .unwrap();
            }
        }
        Err(e) => {
            // Fail closed. This does NOT make DERP newly dependent on Mongo:
            // `handle_derp_socket` already resolves the overlay node through
            // `current_node`, which is `.ok().flatten()` — so a DB error was
            // already a refusal, just a later and quieter one. Moving it here
            // only changes WHERE the same refusal happens, and gives it a
            // reason in the log.
            info!(%agent_id, %tenant_id, %e, "derp: REFUSED — agent row unavailable");
            return Response::builder()
                .status(401)
                .body("Unauthorized (derp)".into())
                .unwrap();
        }
    }
    // FR-155 P1d — the registration is judged again under what the upgrade
    // admitted.
    let generation = claims.generation;
    // FR-162 — counted from here to the end of the socket's task, under the
    // device's id as its own role: a device's relay socket is not one of its
    // control sockets. P3: it waits until its registration frame is read and
    // admitted (`crate::derp_budget`). Its number and its wait are the role's
    // settings. An upgrade that never completes drops the permit with the
    // closure below.
    let policy = state.settings.ws.relay_waiting_at_most().map_or(
        roomler_core::ws::budget::Policy::COUNTED,
        roomler_core::ws::budget::Policy::waiting_at_most,
    );
    let permit =
        state
            .core
            .socket_budget
            .admit(roomler_core::ws::budget::Role::Relay, agent_id, policy);
    let (wait, ends) = crate::derp_budget::wait_of(&state.settings.ws);
    let waits = crate::socket_wait::SocketWait::new(permit, wait, ends);
    ws.max_message_size(roomler_core::ws::upgrade::MAX_WS_MESSAGE_BYTES)
        .max_frame_size(roomler_core::ws::upgrade::MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            handle_derp_socket(state, socket, agent_id, tenant_id, generation, waits).await
        })
}
/// FR-40 P2 — the org's retired-key mode and, unless it is `off`, the ledger
/// entry for the key a registration presents. Fails OPEN to the pre-P2 path:
/// an unreadable network row reads as `off`, an unreadable ledger as "not
/// retired". The join already enforced the check on the key the row holds,
/// and DERP is the floor that connects a node when nothing else does.
async fn retired_key_at_derp(
    state: &NetworkState,
    node: &OverlayNode,
    presented: &str,
) -> (RetiredKeyMode, Option<RetiredKey>) {
    let mode = match state
        .overlay_networks
        .base
        .find_by_id(node.network_id)
        .await
    {
        Ok(network) => network.retired_key_mode,
        Err(e) => {
            info!(network = %node.network_id, %e, "derp: network row unreadable — retired-key check skipped");
            return (RetiredKeyMode::Off, None);
        }
    };
    if mode == RetiredKeyMode::Off {
        return (mode, None);
    }
    match state
        .overlay_nodes
        .retired_key_in_network(node.network_id, presented)
        .await
    {
        Ok(retired) => (mode, retired),
        Err(e) => {
            warn!(network = %node.network_id, %e, "derp: retired-key ledger unreadable — check skipped");
            (mode, None)
        }
    }
}

/// FR-155 P1d — how long a registration's read of the row may take before it
/// refuses, as a read that fails does. Far below the floor's
/// `ROTATION_FLOOR_SECS`: the argument in [`crate::derp_rotation`] needs the
/// time from the read to the admit to stay inside the floor.
const REGISTRATION_READ_SECS: u64 = 10;

/// FR-155 P1d — what the registration's read of the row found. P1e: the DERP
/// ticket arm reads it too (`crate::agent_arms::handle_derp_ticket_request`).
pub(crate) enum RegistrationGeneration {
    /// The upgrade's checks pass on the row as the primary holds it.
    Admit,
    /// Removed, quarantined, or of another generation: refused, with the
    /// upgrade's reason.
    Refused { reason: &'static str, row_gen: u32 },
    /// The row could not be read within [`REGISTRATION_READ_SECS`].
    Unavailable(String),
}

/// FR-155 P1d — the upgrade's checks, run again at the registration on the
/// row as the primary holds it, in the upgrade's order: `refusal_reason`,
/// then `generation_refusal`. Fails closed, as the upgrade does: a row that
/// cannot be read within [`REGISTRATION_READ_SECS`] refuses.
pub(crate) async fn registration_generation(
    state: &NetworkState,
    tenant_id: ObjectId,
    agent_id: ObjectId,
    generation: u32,
) -> RegistrationGeneration {
    let read = tokio::time::timeout(
        Duration::from_secs(REGISTRATION_READ_SECS),
        state
            .fleet
            .agents
            .find_any_in_tenant_on_the_primary(tenant_id, agent_id),
    )
    .await;
    let agent = match read {
        Ok(Ok(agent)) => agent,
        Ok(Err(e)) => return RegistrationGeneration::Unavailable(e.to_string()),
        Err(_) => {
            return RegistrationGeneration::Unavailable(format!(
                "no answer within {REGISTRATION_READ_SECS} s"
            ));
        }
    };
    let refusal = roomler_ai_mod_fleet::auth_agent::refusal_reason(&agent).or_else(|| {
        roomler_ai_mod_fleet::auth_agent::generation_refusal(
            generation,
            agent.token_gen,
            roomler_ai_mod_fleet::auth_agent::generation_from_rotation(&agent),
            state.fleet.settings.rc.token_generation_check,
        )
    });
    match refusal {
        Some(reason) => RegistrationGeneration::Refused {
            reason,
            row_gen: agent.token_gen,
        },
        None => RegistrationGeneration::Admit,
    }
}

/// Drive one DERP connection: resolve the agent's node, validate its
/// registration pubkey, add it to the registry, then pump frames until the
/// socket closes. `tenant_id` and `generation` are what its upgrade admitted
/// it under (FR-155 P1d). `waits` holds the socket's place in the socket
/// budget until its registration (FR-162 P3, `crate::derp_budget`).
async fn handle_derp_socket(
    state: NetworkState,
    socket: WebSocket,
    agent_id: ObjectId,
    tenant_id: ObjectId,
    generation: u32,
    mut waits: crate::socket_wait::SocketWait,
) {
    // #4600 — the socket's receive deadline, armed at its upgrade. The
    // registration frame is awaited under it, and the read loop ends a node
    // that has delivered no frame for `rx_deadline`.
    let (ping_every, rx_deadline) = keepalive(&state.settings.rc);
    let silence = tokio::time::sleep(rx_deadline);
    tokio::pin!(silence);
    // FR-162 P3 — a socket the budget ended does none of the reads below.
    // Ahead of each its task asks, and stops there with nothing written,
    // giving back what it took by then: here its permit. The ask ahead of
    // the retired-key read is the one at its first frame (`ended_at_frame`),
    // and the one ahead of the generation's read is below. A read already
    // begun runs to its end.
    if waits.is_ended() {
        crate::derp_budget::say_ended(agent_id, "node");
        return;
    }
    // Resolve this agent's overlay node → its network + its stored pubkey.
    // Refusals log at INFO: the client marks its mux "up" after merely
    // SENDING the registration frame, so a silent server-side refusal is a
    // both-ends-look-healthy dark window (the split-brain class).
    let node = match current_node(&state, NodeIdentity::Agent(agent_id)).await {
        Some(n) => n,
        None => {
            info!(%agent_id, "derp: registration REFUSED — no overlay node for agent; closing");
            return;
        }
    };
    let network_id = node.network_id;
    let node_hex = node
        .id
        .map(|i| i.to_hex())
        .unwrap_or_else(|| "-".to_string());
    let (mut ws_tx, mut ws_rx) = socket.split();
    // First frame MUST be the 32-byte registration pubkey, and it MUST equal
    // this node's own `wg_public_key` — a node can only register ITS OWN key,
    // never a peer's (which would let it intercept that peer's frames).
    //
    // FR-162 P3 — the wait for that frame hears the budget's end and the end
    // of the socket's wait. A socket ended by then is dropped with nothing
    // written, ahead of the registration's reads. #4600 — and the receive
    // deadline: a socket with no frame by then is a lost link, dropped too.
    let first = match registration_frame(&mut ws_rx, &mut waits, silence.as_mut()).await {
        FirstFrame::Read(first) => first,
        FirstFrame::BudgetEnded => {
            crate::derp_budget::say_ended(agent_id, "waiting");
            return;
        }
        FirstFrame::Silent => {
            info!(
                %agent_id, node = %node_hex, silent_s = rx_deadline.as_secs(),
                "derp: no registration frame within the receive deadline; ending the socket as a lost link"
            );
            return;
        }
    };
    let registration = matches!(&first, Some(Ok(Message::Binary(b))) if b.len() == 32);
    if crate::derp_budget::ended_at_frame(&mut waits, registration) {
        crate::derp_budget::say_ended(agent_id, "frame");
        return;
    }
    let self_pubkey: DerpPubKey = match first {
        Some(Ok(Message::Binary(b))) if b.len() == 32 => {
            let mut k = [0u8; 32];
            k.copy_from_slice(&b[..]);
            k
        }
        _ => {
            info!(%agent_id, node = %node_hex, "derp: registration REFUSED — bad or absent registration frame; closing");
            return;
        }
    };
    // FR-40 P2 — whether the presented key is a RETIRED one, read only when
    // the org switched the check on (`off` reads nothing: the pre-P2 path).
    let presented = BASE64.encode(self_pubkey);
    let (retired_mode, retired) = retired_key_at_derp(&state, &node, &presented).await;
    if presented != node.wg_public_key {
        if retired.is_some() {
            // The same refusal as below, under its real name: a device whose
            // join was refused `key_retired` dials DERP with the same key, and
            // "stale row or rotation race" would send its operator after the
            // wrong thing.
            warn!(
                %agent_id, %network_id, node = %node_hex, got = %pk8(&self_pubkey),
                "derp: registration REFUSED — pubkey != node's wg_public_key, and it is a \
                 key retired on this network (key_retired)"
            );
            return;
        }
        warn!(
            %agent_id, %network_id, node = %node_hex,
            got = %pk8(&self_pubkey),
            stored = %node.wg_public_key.chars().take(8).collect::<String>(),
            "derp: registration REFUSED — pubkey != node's wg_public_key (stale node row or key rotation race)"
        );
        return;
    }
    // The row's OWN key is retired: it was admitted while the switch was off
    // or `warn`, and the node has not re-joined since. Under `enforce` its
    // next join is refused and healed; refuse its relay now too.
    if retired.is_some() {
        if retired_mode == RetiredKeyMode::Enforce {
            warn!(
                %agent_id, %network_id, node = %node_hex, pk = %pk8(&self_pubkey),
                "derp: registration REFUSED — key_retired (the node's own key was retired on this network)"
            );
            return;
        }
        warn!(
            %agent_id, %network_id, node = %node_hex, pk = %pk8(&self_pubkey),
            "derp: would refuse registration — key_retired (retired_key_mode=warn; admitted)"
        );
    }
    // FR-155 P1d — while the token rotation is on, a DERP registration admits
    // only the device's current generation. The row is read on the primary
    // here, after the registration frame and before anything is written, and
    // judged by the upgrade's checks in the upgrade's order. A refusal writes
    // nothing. Nothing is awaited from this read to the admit below, where
    // the pod's floor refuses a registration below a rotation the pod has
    // applied (`crate::derp_rotation`).
    let rotation = state.fleet.rc_hub.token_rotation();
    if rotation {
        // FR-162 P3 — ended since its first frame: dropped ahead of this read,
        // its registration counted as work that reached an ended socket, as
        // at the deciding step below.
        if crate::derp_budget::ended_at_frame(&mut waits, true) {
            crate::derp_budget::say_ended(agent_id, "generation");
            return;
        }
        match registration_generation(&state, tenant_id, agent_id, generation).await {
            RegistrationGeneration::Admit => {}
            RegistrationGeneration::Refused { reason, row_gen } => {
                info!(
                    %agent_id, %tenant_id, generation, row_gen, reason, at = "registration",
                    "derp: REFUSED at registration"
                );
                return;
            }
            RegistrationGeneration::Unavailable(e) => {
                info!(
                    %agent_id, %tenant_id, %e, at = "registration",
                    "derp: REFUSED — agent row unavailable"
                );
                return;
            }
        }
    }
    let key: DerpKey = (network_id, self_pubkey);
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(DERP_SEND_QUEUE);
    // C-5 — the cancel handle: the rehome close fires it, and (FR-155 P1d) a
    // token rotation's end.
    let cancel = Arc::new(tokio::sync::Notify::new());
    // Last-writer-wins on re-registration: a reconnect for the same pubkey
    // replaces the stale sender (corp middleboxes leave half-open TCP, so the
    // old entry would otherwise black-hole inbound frames). The old socket's
    // read loop keeps working as a SENDER until it notices its own close; only
    // inbound routing moves to the new connection.
    //
    // FR-155 P1d — the registration goes into the registry and the cancels
    // through this pod's record of its DERP connections, which refuses it,
    // writing nothing, below the floor of a rotation the pod has applied and,
    // while the rotation is on, below the generation of the registration in
    // place for the key. An equal or a higher generation replaces it, as
    // above.
    // FR-162 P3 — the step that turns this socket to carrying work: one step
    // under the socket table's lock, with nothing awaited between it and the
    // admit below. A socket the budget ended first writes no registration,
    // replaces none, and is dropped with nothing written.
    if !crate::derp_budget::registers(&mut waits) {
        crate::derp_budget::say_ended(agent_id, "registration");
        return;
    }
    let admitted = match state.derp_generations.admit(
        &state.derp_registry,
        &state.derp_cancels,
        crate::derp_rotation::Registration {
            tenant_id,
            agent_id,
            generation,
            key,
            tx: out_tx.clone(),
            cancel: cancel.clone(),
        },
        rotation,
    ) {
        Ok(admitted) => admitted,
        Err(below) => {
            info!(
                %agent_id, %network_id, node = %node_hex, pk = %pk8(&self_pubkey),
                generation, floor = below.floor, at = "registration",
                "derp: registration REFUSED — below the generation this pod admits for the device; closing"
            );
            return;
        }
    };
    if admitted.replaced {
        info!(
            %agent_id, %network_id, node = %node_hex, pk = %pk8(&self_pubkey),
            "derp: re-registration displaced a live socket (reconnect churn — old flow was still parked)"
        );
    }
    // C-5 — directory record + one convergence sweep over this network's
    // registrations.
    super::derp_cluster::on_derp_register(&state, network_id, &self_pubkey, agent_id).await;
    info!(%agent_id, %network_id, node = %node_hex, pk = %pk8(&self_pubkey), "derp: node registered");
    // Write task: drain outbound frames → WS binary, interleaved with a
    // server-side keepalive Ping. A DERP link whose pairs are all parked on
    // better carriers goes COMPLETELY quiet (it exists as standby), and
    // neither side pinged — so the HAProxy hop in front of the pods
    // (timeout client/server 300 s, no `timeout tunnel`) reaped every idle
    // link 5 minutes after its last frame. Field 2026-08-16 21:55:37Z: a
    // synchronized disconnect wave across BOTH pods + networks exactly one
    // idle window after the post-roll rebuild traffic settled, then 1-4 min
    // re-register gaps during which every frame toward the absent peer hit
    // `derp_miss_total` — the rolling one-way-DERP windows task #15 chased
    // as a split-brain. Pinging from the SERVER fixes every fleet version
    // at once (tungstenite clients auto-pong, which also refreshes the
    // client→server direction through the proxy). The first Ping goes at
    // once, then one every `ping_every` (#4600: `keepalive`).
    let mut write = tokio::spawn(async move {
        let mut ping = tokio::time::interval(ping_every);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                frame = out_rx.recv() => match frame {
                    Some(frame) => {
                        if ws_tx.send(Message::Binary(frame.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                _ = ping.tick() => {
                    if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = ws_tx.close().await;
    });
    // Read loop: forward each data frame to its dst within THIS network.
    // #4600 — its receive deadline runs from here. What the task awaited
    // since the registration frame was the server's own reads, never the
    // node's silence, and a node older than agent-v0.3.0-rc.293 sends nothing
    // on an idle link until it is pinged, which the write task does at once.
    silence
        .as_mut()
        .reset(tokio::time::Instant::now() + rx_deadline);
    let end = read_frames(
        &mut ws_rx,
        &mut write,
        &cancel,
        silence.as_mut(),
        rx_deadline,
        |frame| {
            forward_frame(
                &state.derp_registry,
                &state.derp_acl,
                network_id,
                &self_pubkey,
                frame,
            )
        },
    )
    .await;
    match end {
        // C-5 — cluster rehome: this socket is parked on the wrong pod; close
        // it so the reconnect re-lands converged. FR-155 P1d: or a token
        // rotation ended this connection.
        ReadEnd::Cancelled => {
            if state
                .derp_generations
                .ended(agent_id, tenant_id, admitted.id)
            {
                info!(
                    %agent_id, %network_id, pk = %pk8(&self_pubkey), generation,
                    "derp: closing: a token rotation ended this connection (by=rotated)"
                );
            } else {
                info!(%agent_id, %network_id, "derp: closing for cluster rehome");
            }
        }
        // #4600 — a lost link: the teardown below lets its registration go,
        // as after a read that failed.
        ReadEnd::Silent => info!(
            %agent_id, %network_id, node = %node_hex, pk = %pk8(&self_pubkey),
            silent_s = rx_deadline.as_secs(),
            "derp: the node delivered no frame within its receive deadline; ending its socket as a lost link"
        ),
        // The node closed the socket, a read failed, or (the write task's
        // end) a write did: nothing to say beyond the line below.
        ReadEnd::Closed | ReadEnd::WriteEnded => {}
    }
    // Deregister — but ONLY if we're still the registered sender. A newer
    // reconnect (last-writer-wins) may have replaced us; we must not evict it.
    let removal_was_ours = state
        .derp_registry
        .remove_if(&key, |_, tx| tx.same_channel(&out_tx))
        .is_some();
    super::derp_cluster::remove_cancel_if_ours(&state, &key, &cancel);
    // FR-155 P1d — the record forgets the connection only after its
    // registration left the registry (`crate::derp_rotation`).
    state
        .derp_generations
        .release(agent_id, tenant_id, admitted.id);
    if removal_was_ours {
        // C-5 — release the directory record (a displaced older socket
        // skips this: the record belongs to its replacement).
        super::derp_cluster::on_derp_teardown(&state, network_id, &self_pubkey).await;
    }
    write.abort();
    info!(%agent_id, %network_id, node = %node_hex, pk = %pk8(&self_pubkey), "derp: node disconnected");
}

/// #4600 — what the wait for a socket's registration frame came to.
#[derive(Debug)]
enum FirstFrame<T> {
    /// The socket's first frame, or `None` at the end of its stream.
    Read(Option<T>),
    /// The socket budget ended the socket while it waited (FR-162 P3).
    BudgetEnded,
    /// No frame within the receive deadline: a lost link.
    Silent,
}

/// #4600 — the wait for a socket's registration frame, under the receive
/// deadline `silence` that its upgrade armed. A frame that has arrived comes
/// first, however late the wait reads it, then the budget's end
/// ([`crate::derp_budget::first_frame`]), and the deadline last.
async fn registration_frame<S: Stream + Unpin>(
    rx: &mut S,
    waits: &mut crate::socket_wait::SocketWait,
    silence: Pin<&mut Sleep>,
) -> FirstFrame<S::Item> {
    tokio::select! {
        biased;
        first = crate::derp_budget::first_frame(rx, waits) => match first {
            Some(first) => FirstFrame::Read(first),
            None => FirstFrame::BudgetEnded,
        },
        () = silence => FirstFrame::Silent,
    }
}

/// #4600 — why a registered socket's read loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadEnd {
    /// The node closed the socket, its stream ended, or a read failed.
    Closed,
    /// The write task ended: a write failed.
    WriteEnded,
    /// The socket's cancel fired: a cluster rehome, or a token rotation
    /// (FR-155 P1d).
    Cancelled,
    /// The node delivered no frame within the receive deadline: a lost link.
    Silent,
}

/// #4600 — a registered socket's read loop. It hands each data frame (a
/// binary message) to `forward`, and ends at the node's Close, the stream's
/// end or a failed read, at the write task's end, at the socket's cancel, or
/// once `silence` passes: `rx_deadline` with no frame from the node. Every
/// frame resets it before it is matched: data, the node's own Ping, its Pong
/// to the server's, a text frame, a Close.
///
/// The deadline never waits on a write. The write task owns the socket's
/// sink, so a write stuck on a node that stopped reading holds that task
/// alone, and this loop takes no lock; a write that fails ends the task, and
/// with it the loop.
async fn read_frames<S>(
    rx: &mut S,
    write: &mut tokio::task::JoinHandle<()>,
    cancel: &tokio::sync::Notify,
    mut silence: Pin<&mut Sleep>,
    rx_deadline: Duration,
    mut forward: impl FnMut(&[u8]),
) -> ReadEnd
where
    S: Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    loop {
        let msg = tokio::select! {
            // The ends first, each heard at once: the write task's, then the
            // cancel. Then the frames; the receive deadline last, as a frame
            // that has arrived proves the node however late the loop reads it.
            biased;
            _ = &mut *write => return ReadEnd::WriteEnded,
            () = cancel.notified() => return ReadEnd::Cancelled,
            msg = rx.next() => {
                silence
                    .as_mut()
                    .reset(tokio::time::Instant::now() + rx_deadline);
                msg
            }
            () = silence.as_mut() => return ReadEnd::Silent,
        };
        match msg {
            Some(Ok(Message::Binary(frame))) => forward(&frame[..]),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return ReadEnd::Closed,
            // Ignore text / ping / pong (axum auto-pongs).
            Some(Ok(_)) => {}
        }
    }
}

/// Parse `[dst_pubkey(32) || payload]` sent by `src_pubkey`, and forward
/// `[src_pubkey(32) || payload]` to the destination — but ONLY to a peer
/// registered in the SAME `network_id` (hard scope). Silently drops on: a short
/// or oversized frame, an unknown dst (peer offline / not in this network), or a
/// full destination queue (the carrier is loss-tolerant).
///
/// **Overlay-ACL gated.** Beyond the `network_id` scope, a frame is dropped when
/// the tenant is ENFORCING and the ACL would not let `src_pubkey` see the
/// destination — otherwise a stale or modified client holding a denied peer's
/// key could relay straight around the netmap (an honest client never learns a
/// withheld key). The decision is a precomputed [`crate::derp_acl`] table read,
/// not a policy query: this is a synchronous per-datagram path. A missing table
/// permits the frame — see that module for the fail-open rationale.
fn forward_frame(
    registry: &DerpRegistry,
    acl: &DerpAclCache,
    network_id: ObjectId,
    src_pubkey: &DerpPubKey,
    frame: &[u8],
) {
    if frame.len() < 32 || frame.len() > DERP_MAX_FRAME {
        return;
    }
    let mut dst = [0u8; 32];
    dst.copy_from_slice(&frame[..32]);
    let payload = &frame[32..];
    // One lock-free lookup. Absent ⇒ fail open (no table built for this
    // network: ACL off, or not yet rebuilt after a restart).
    if let Some(table) = acl.get(&network_id)
        && !table.permits(src_pubkey, &dst)
    {
        // #4805 — counted, and its line booked per network and sending node.
        acl_denied(
            &DERP_ACL_DENIED_TOTAL,
            &ACL_LOG_AT,
            network_id,
            src_pubkey,
            &dst,
            Instant::now(),
        );
        return;
    }
    // FR-115 P4a — the relay allowance. A network whose org is past its
    // plan's monthly relay has its BULK frames held to its rate; a WireGuard
    // handshake and disco always pass, so the floor still connects. While no
    // network is over, this is one relaxed atomic load.
    if let Some(rate) = crate::relay_allowance::rate_of(&network_id)
        && crate::relay_allowance::frame_is_bulk(payload)
        && !crate::relay_allowance::permits(network_id, frame.len(), rate)
    {
        let total = DERP_ALLOWANCE_SHAPED_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
        if drop_log_due(
            &ALLOWANCE_LOG_AT,
            &(network_id, *src_pubkey),
            Instant::now(),
        ) {
            info!(
                %network_id,
                src = %pk8(src_pubkey),
                rate_bytes_per_sec = rate,
                derp_allowance_shaped_total = total,
                "derp: bulk frame dropped by the relay allowance (the org is past its plan's monthly relay)"
            );
        }
        return;
    }
    // R4 — shape tunnel-class payloads (see the bucket's doc); WG + disco
    // frames pass untouched.
    if !tunnel_core::transport::derp::payload_is_wg_or_disco(payload)
        && !tunnel_budget_permits(network_id, src_pubkey, frame.len())
    {
        let total = DERP_TUNNEL_SHAPED_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
        if drop_log_due(
            &TUNNEL_SHAPE_LOG_AT,
            &(network_id, *src_pubkey),
            Instant::now(),
        ) {
            info!(
                %network_id,
                src = %pk8(src_pubkey),
                derp_tunnel_shaped_total = total,
                "derp: tunnel-leg frame dropped by the rate shaper (over ~3 Mbit/s sustained)"
            );
        }
        return;
    }
    // Clone the sender out of the shard guard so we don't hold the DashMap lock
    // across the (non-blocking) try_send.
    let sender = match registry.get(&(network_id, dst)) {
        Some(r) => r.clone(),
        None => {
            // dst offline or not registered on THIS pod. Indistinguishable
            // from peer-offline at the sender, so this paced line + counter
            // is the only server-side evidence of a one-way DERP pair.
            let total = DERP_MISS_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
            if drop_log_due(&MISS_LOG_AT, &(network_id, dst), Instant::now()) {
                info!(
                    %network_id,
                    src = %pk8(src_pubkey),
                    dst = %pk8(&dst),
                    derp_miss_total = total,
                    "derp: dropped a frame for an unregistered dst (peer offline, or registered on another pod/relay)"
                );
            }
            return;
        }
    };
    let mut out = Vec::with_capacity(32 + payload.len());
    out.extend_from_slice(src_pubkey);
    out.extend_from_slice(payload);
    let out_len = out.len() as u64;
    // Bounded, non-blocking: drop on overflow (loss-tolerant carrier).
    if sender.try_send(out).is_err() {
        let total = DERP_FULL_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
        if drop_log_due(&FULL_LOG_AT, &(network_id, dst), Instant::now()) {
            warn!(
                %network_id,
                src = %pk8(src_pubkey),
                dst = %pk8(&dst),
                derp_full_total = total,
                "derp: dropped a frame on a full destination queue (slow or half-open consumer)"
            );
        }
    } else {
        // FR-19 — the pod actually relayed `out_len` bytes for this pair over
        // the control plane. Counted only on a SUCCESSFUL enqueue: a dropped
        // frame is not carried, so it must not inflate the offload baseline.
        roomler_core::cluster::metrics::DERP_BYTES_RELAYED_TOTAL
            .fetch_add(out_len, Ordering::Relaxed);
        // FR-20 collection point A — the same bytes, attributed per network so
        // they can become a per-tenant cost bucket.
        //
        // ⚠ Counted at the SAME point and on the same condition as the line
        // above, deliberately: we bill only for what we actually carried. A
        // frame dropped by the shaper, the ACL, or a full queue costs us
        // nothing and must not appear on anyone's ledger.
        //
        // ⚠ One `fetch_add` and nothing else. This is the relay latency path —
        // FR-18 exists because of queueing here — so there is no Mongo write,
        // no allocation and no lock held across an await. The flusher
        // (`spawn_derp_usage_flush`) does the I/O on its own timer.
        add_network_bytes(network_id, out_len);
    }
}

/// `GET /derp` — upgrade to the DERP relay WS. Agent-only, same audience as
/// `/ws?role=agent`. The agent JWT arrives as `Authorization: Bearer`, or as
/// `?token=` from a daemon older than 0.4.210; a Bearer header decides when
/// both come, and a refusal carries the Bearer challenge a newer daemon reads
/// (#3656, `native_credential`, `with_challenge`). `?tid=` stays in the query,
/// because the LB hashes on it. Every check is [`admit`]'s.
pub async fn derp_upgrade(
    State(state): State<NetworkState>,
    Query(params): Query<WsParams>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let token = native_credential(&headers, params.token);
    let presented = token.is_some();
    with_challenge(admit(state, token, params.tid, ws).await, presented)
}
#[cfg(test)]
mod tests {
    use super::*;

    /// FR-115 P4a (AC7): over the relay allowance, a BULK frame past the
    /// bucket is dropped and billed nothing, while a WireGuard handshake on
    /// the same network still passes and is billed as carried. This is
    /// FR-20's rule, that only carried bytes are billed, applied to the new
    /// drop.
    #[test]
    fn the_allowance_holds_bulk_and_passes_the_handshake() {
        let _map = crate::relay_allowance::TEST_MAP_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let network = ObjectId::new();
        let (src, dst) = ([1u8; 32], [2u8; 32]);
        let registry: crate::derp_types::DerpRegistry = Arc::new(DashMap::new());
        let (tx, mut rx) = mpsc::channel(1024);
        registry.insert((network, dst), tx);
        let acl: DerpAclCache = Arc::new(DashMap::new());
        let frame = |head: [u8; 4], body: usize| {
            let mut f = dst.to_vec();
            f.extend_from_slice(&head);
            f.extend(std::iter::repeat_n(0u8, body));
            f
        };
        let bulk = frame([4, 0, 0, 0], 1200);
        let hello = frame([1, 0, 0, 0], 144);
        let billed = || {
            DERP_NETWORK_BYTES
                .get(&network)
                .map(|c| c.load(Ordering::Relaxed))
                .unwrap_or(0)
        };

        forward_frame(&registry, &acl, network, &src, &bulk);
        assert!(rx.try_recv().is_ok(), "inside the allowance, bulk passes");

        // Over, at 1 B/s: the bucket's 64 KiB minimum burst lets ~53 of
        // these through, and then holds.
        crate::relay_allowance::apply("derp-test", std::collections::HashMap::from([(network, 1)]));
        let mut passed = 0;
        for _ in 0..200 {
            forward_frame(&registry, &acl, network, &src, &bulk);
            if rx.try_recv().is_ok() {
                passed += 1;
            }
        }
        assert!(
            (40..=60).contains(&passed),
            "the burst passes, then the bucket holds: {passed}"
        );
        let before = billed();
        forward_frame(&registry, &acl, network, &src, &bulk);
        assert!(rx.try_recv().is_err(), "past the bucket, bulk is dropped");
        assert_eq!(billed(), before, "a dropped frame is billed nothing");

        forward_frame(&registry, &acl, network, &src, &hello);
        assert!(rx.try_recv().is_ok(), "the handshake is never held back");
        assert_eq!(billed(), before + 32 + 148, "and it is billed as carried");
        crate::relay_allowance::apply("derp-test", std::collections::HashMap::new());
    }
    /// FR-20 acceptance: *"measured DERP forward-path overhead is within noise
    /// of the pre-change baseline"*. `#[ignore]`d — it is a measurement, not a
    /// pass/fail assertion, and its numbers are machine-specific.
    ///
    /// ```text
    /// cargo test -p roomler-ai-api --lib bench_add_network_bytes_cost \
    ///     -- --ignored --nocapture
    /// ```
    ///
    /// Shape chosen deliberately: every thread hammers the SAME network id.
    /// That is both the realistic case (one busy tenant is one network) and the
    /// worst one — a single DashMap shard and a single cache line contended by
    /// every forwarding task. Spreading across ids would flatter the result.
    #[test]
    #[ignore]
    fn bench_add_network_bytes_cost() {
        use std::time::Instant;
        const ITERS: u64 = 2_000_000;
        let threads: usize = std::thread::available_parallelism()
            .map(|n| n.get().min(8))
            .unwrap_or(4);
        let net = ObjectId::new();
        // Warm the entry so we measure the steady-state `get` path rather than
        // the once-per-network `entry().or_insert_with()` branch.
        add_network_bytes(net, 0);
        let run = |label: &str, f: &(dyn Fn() + Sync)| {
            let t0 = Instant::now();
            std::thread::scope(|sc| {
                for _ in 0..threads {
                    sc.spawn(|| {
                        for _ in 0..ITERS {
                            f();
                        }
                    });
                }
            });
            let el = t0.elapsed();
            let ops = ITERS * threads as u64;
            let per = el.as_nanos() as f64 / ops as f64;
            println!("  {label:<26} {per:>7.2} ns/op   ({ops} ops on {threads} threads)");
            per
        };
        println!("add_network_bytes cost, {threads} threads on ONE network id:");
        // Floor: the atomic alone, with the lookup already done.
        let counter = AtomicU64::new(0);
        let floor = run("atomic add only", &|| {
            counter.fetch_add(1400, Ordering::Relaxed);
        });
        // The real hot path.
        let real = run("add_network_bytes", &|| add_network_bytes(net, 1400));
        println!(
            "  lookup overhead over the atomic: {:.2} ns/op",
            real - floor
        );
        // Grounding: the busiest minute this deployment has ever recorded was
        // 16.87 MB of DERP at ~1.4 KB/frame, i.e. ~200 frames/s fleet-wide.
        let frames_per_sec = 200.0;
        let core_pct = real * frames_per_sec / 1e9 * 100.0;
        println!("  at 200 frames/s (the busiest minute on record): {core_pct:.6}% of one core");
    }
    fn pk(byte: u8) -> DerpPubKey {
        [byte; 32]
    }
    fn frame(dst: &DerpPubKey, payload: &[u8]) -> Vec<u8> {
        let mut f = Vec::with_capacity(32 + payload.len());
        f.extend_from_slice(dst);
        f.extend_from_slice(payload);
        f
    }
    /// No table for any network — the fail-open posture, and the pre-ACL
    /// behaviour every test above asserts.
    fn no_acl() -> DerpAclCache {
        Arc::new(DashMap::new())
    }
    /// A cache holding one network's table.
    fn acl_with(net: ObjectId, table: crate::derp_acl::DerpAllowTable) -> DerpAclCache {
        let c: DerpAclCache = Arc::new(DashMap::new());
        c.insert(net, Arc::new(table));
        c
    }
    #[test]
    fn forwards_within_network_and_rewrites_src() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        let (a, b) = (pk(0xAA), pk(0xBB));
        let (b_tx, mut b_rx) = mpsc::channel::<Vec<u8>>(8);
        reg.insert((net, b), b_tx);
        // A → B with payload [1,2,3]; B should receive [A-pubkey || 1,2,3].
        forward_frame(&reg, &no_acl(), net, &a, &frame(&b, &[1, 2, 3]));
        let got = b_rx.try_recv().expect("B should receive the frame");
        assert_eq!(&got[..32], &a, "src prefix must be rewritten to the sender");
        assert_eq!(&got[32..], &[1, 2, 3]);
    }
    #[test]
    fn never_crosses_a_network_boundary() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let (net_a, net_b) = (ObjectId::new(), ObjectId::new());
        let (a, b) = (pk(0xAA), pk(0xBB));
        // Same pubkey B registered in BOTH networks with distinct channels.
        let (b_in_a_tx, mut b_in_a_rx) = mpsc::channel::<Vec<u8>>(8);
        let (b_in_b_tx, mut b_in_b_rx) = mpsc::channel::<Vec<u8>>(8);
        reg.insert((net_a, b), b_in_a_tx);
        reg.insert((net_b, b), b_in_b_tx);
        // A sends from net_a → only net_a's B receives; net_b's B never does.
        forward_frame(&reg, &no_acl(), net_a, &a, &frame(&b, &[9]));
        assert!(b_in_a_rx.try_recv().is_ok(), "same-network dst delivered");
        assert!(
            b_in_b_rx.try_recv().is_err(),
            "cross-network dst must NOT be delivered"
        );
    }
    #[test]
    fn unknown_dst_is_dropped_silently() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        // No registrations at all — forwarding must not panic.
        forward_frame(&reg, &no_acl(), net, &pk(0xAA), &frame(&pk(0xCC), &[1]));
    }
    /// The bypass this gate closes: both ends are registered in the same
    /// network and hold each other's pubkeys, but the ACL denies the pair.
    #[test]
    fn enforcing_acl_drops_a_denied_pair_even_though_both_are_registered() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        let (a, b) = (pk(0xAA), pk(0xBB));
        let (b_tx, mut b_rx) = mpsc::channel::<Vec<u8>>(8);
        reg.insert((net, b), b_tx);
        // Table enforces and lists no A→B pair.
        let acl = acl_with(net, crate::derp_acl::DerpAllowTable::for_test(true, &[]));
        forward_frame(&reg, &acl, net, &a, &frame(&b, &[1, 2, 3]));
        assert!(
            b_rx.try_recv().is_err(),
            "a pair the overlay ACL denies must not relay through DERP"
        );
        // Same registry, same frame — permitted once the pair is allowed.
        let acl = acl_with(
            net,
            crate::derp_acl::DerpAllowTable::for_test(true, &[(a, b)]),
        );
        forward_frame(&reg, &acl, net, &a, &frame(&b, &[1, 2, 3]));
        assert!(b_rx.try_recv().is_ok(), "an allowed pair must still relay");
    }
    /// `warn` must never drop — the evidence-first cutover, mirroring the
    /// netmap shaping and the node-side reverse-path filter.
    #[test]
    fn warn_mode_acl_delivers_even_an_unlisted_pair() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        let (a, b) = (pk(0xAA), pk(0xBB));
        let (b_tx, mut b_rx) = mpsc::channel::<Vec<u8>>(8);
        reg.insert((net, b), b_tx);
        let acl = acl_with(net, crate::derp_acl::DerpAllowTable::for_test(false, &[]));
        forward_frame(&reg, &acl, net, &a, &frame(&b, &[7]));
        assert!(b_rx.try_recv().is_ok(), "warn mode must not drop");
    }
    #[test]
    fn short_frame_without_full_pubkey_is_dropped() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        let (dst_tx, mut dst_rx) = mpsc::channel::<Vec<u8>>(8);
        reg.insert((net, pk(0xBB)), dst_tx);
        // 10 bytes < 32 → no dst pubkey → dropped, nothing delivered.
        forward_frame(&reg, &no_acl(), net, &pk(0xAA), &[0u8; 10]);
        assert!(dst_rx.try_recv().is_err());
    }
    // ── FR-20: the billing invariant ────────────────────────────────────
    //
    // The ledger must count EXACTLY the bytes this pod carried — no more, and
    // nothing at all for a frame it dropped. That is pinned per DROP PATH
    // rather than once on the happy path, because every `return` in
    // `forward_frame` is a branch where the bytes cost us nothing: an edit
    // that hoisted `add_network_bytes` above one of them would bill a tenant
    // for traffic that never left the pod, and no existing test would notice.
    //
    // ⚠️ Reads the one network's counter directly instead of calling
    // `drain_network_bytes()`: the drain takes EVERY network and zeroes it, so
    // using it here would steal the counters of tests running in parallel in
    // this same binary. A fresh `ObjectId` per test keeps each case isolated.
    fn billed(net: ObjectId) -> u64 {
        DERP_NETWORK_BYTES
            .get(&net)
            .map(|c| c.load(Ordering::Relaxed))
            .unwrap_or(0)
    }
    #[test]
    fn a_relayed_frame_bills_exactly_the_bytes_it_carried() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        let (a, b) = (pk(0xAA), pk(0xBB));
        let (b_tx, mut b_rx) = mpsc::channel::<Vec<u8>>(8);
        reg.insert((net, b), b_tx);
        forward_frame(&reg, &no_acl(), net, &a, &frame(&b, &[1, 2, 3]));
        assert!(b_rx.try_recv().is_ok(), "precondition: the frame relayed");
        // What goes on the wire is `src_pubkey || payload` — 32 + 3 — not the
        // inbound frame length. Billing the inbound length would double-count
        // the dst pubkey the pod strips off.
        assert_eq!(
            billed(net),
            35,
            "the ledger must bill the bytes actually sent (32 src + 3 payload)"
        );
    }
    #[test]
    fn two_relayed_frames_accumulate() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        let (a, b) = (pk(0xAA), pk(0xBB));
        let (b_tx, _b_rx) = mpsc::channel::<Vec<u8>>(8);
        reg.insert((net, b), b_tx);
        forward_frame(&reg, &no_acl(), net, &a, &frame(&b, &[1, 2, 3]));
        forward_frame(&reg, &no_acl(), net, &a, &frame(&b, &[4, 5]));
        assert_eq!(billed(net), 35 + 34, "the bucket is additive across frames");
    }
    #[test]
    fn an_unregistered_dst_bills_nothing() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        // Nobody registered: the frame is dropped before it is ever built.
        forward_frame(
            &reg,
            &no_acl(),
            net,
            &pk(0xAA),
            &frame(&pk(0xBB), &[1, 2, 3]),
        );
        assert_eq!(
            billed(net),
            0,
            "a dropped frame costs nothing and bills nothing"
        );
    }
    #[test]
    fn a_cross_network_frame_bills_neither_network() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let (net_a, net_b) = (ObjectId::new(), ObjectId::new());
        let b = pk(0xBB);
        let (b_tx, _rx) = mpsc::channel::<Vec<u8>>(8);
        // B exists, but only in net_b. A sends from net_a.
        reg.insert((net_b, b), b_tx);
        forward_frame(&reg, &no_acl(), net_a, &pk(0xAA), &frame(&b, &[1, 2, 3]));
        assert_eq!(billed(net_a), 0, "the sender's network carried nothing");
        assert_eq!(
            billed(net_b),
            0,
            "and the bystander network must not be billed"
        );
    }
    #[test]
    fn an_acl_denied_frame_bills_nothing() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        let (a, b) = (pk(0xAA), pk(0xBB));
        let (b_tx, mut b_rx) = mpsc::channel::<Vec<u8>>(8);
        reg.insert((net, b), b_tx);
        // Enforcing table that lists neither pair ⇒ the frame is refused.
        // ⚠️ `for_test(true, …)`, not `default()`: a default table is WARN mode,
        // which permits — so the precondition below would pass while billing
        // zero for the wrong reason. It caught exactly that when first written.
        let acl = acl_with(net, crate::derp_acl::DerpAllowTable::for_test(true, &[]));
        forward_frame(&reg, &acl, net, &a, &frame(&b, &[1, 2, 3]));
        assert!(b_rx.try_recv().is_err(), "precondition: the ACL dropped it");
        assert_eq!(
            billed(net),
            0,
            "policy-refused traffic never left the pod, so it must not be billed"
        );
    }
    #[test]
    fn a_frame_dropped_on_a_full_queue_bills_nothing() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        let (a, b) = (pk(0xAA), pk(0xBB));
        // Capacity 1, pre-filled ⇒ the next try_send fails.
        let (b_tx, _b_rx) = mpsc::channel::<Vec<u8>>(1);
        b_tx.try_send(vec![0u8; 4]).expect("prime the queue");
        reg.insert((net, b), b_tx);
        forward_frame(&reg, &no_acl(), net, &a, &frame(&b, &[1, 2, 3]));
        assert_eq!(
            billed(net),
            0,
            "a frame the pod could not enqueue was never carried — the slow-consumer \
             path must not become a bill"
        );
    }
    #[test]
    fn warn_mode_acl_delivers_and_therefore_bills() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        let (a, b) = (pk(0xAA), pk(0xBB));
        let (b_tx, mut b_rx) = mpsc::channel::<Vec<u8>>(8);
        reg.insert((net, b), b_tx);
        // Warn mode lists no pair but permits anyway — the point of warn is to
        // gather evidence WITHOUT dropping. The bytes really do leave the pod,
        // so the mirror of the test above holds: they must be billed.
        let acl = acl_with(net, crate::derp_acl::DerpAllowTable::for_test(false, &[]));
        forward_frame(&reg, &acl, net, &a, &frame(&b, &[1, 2, 3]));
        assert!(b_rx.try_recv().is_ok(), "precondition: warn mode delivers");
        assert_eq!(
            billed(net),
            35,
            "traffic warn mode carried is traffic we paid for"
        );
    }
    #[test]
    fn a_malformed_frame_bills_nothing() {
        let reg: DerpRegistry = Arc::new(DashMap::new());
        let net = ObjectId::new();
        let (b_tx, _rx) = mpsc::channel::<Vec<u8>>(8);
        reg.insert((net, pk(0xBB)), b_tx);
        // Under 32 bytes: no dst pubkey to parse.
        forward_frame(&reg, &no_acl(), net, &pk(0xAA), &[0u8; 10]);
        assert_eq!(billed(net), 0);
    }

    // ─── #4805: the overlay-ACL drop's count and line ──

    /// #4805 — a frame the overlay ACL denies is counted, and its line is due
    /// once per window per network and sending node: the same node's next
    /// frame inside the window, to another destination too, is counted only,
    /// while another node, or the same node in another network, has its own
    /// line. The cell keeps its own count and book, which no other cell moves.
    #[test]
    fn an_acl_denied_frame_is_counted_and_its_line_is_due_once_per_window_per_source() {
        let (count, lines) = (AtomicU64::new(0), DropLines::default());
        let (net, other_net) = (ObjectId::new(), ObjectId::new());
        let (a, b, c, d) = (pk(0xAA), pk(0xBB), pk(0xCC), pk(0xDD));
        let t0 = Instant::now();
        let soon = t0 + Duration::from_secs(1);
        assert!(
            acl_denied(&count, &lines, net, &a, &b, t0),
            "a node's first denied frame is logged"
        );
        assert!(
            !acl_denied(&count, &lines, net, &a, &c, soon),
            "its next, inside the window and to another destination, is not"
        );
        assert_eq!(count.load(Ordering::Relaxed), 2, "and both are counted");
        assert!(
            acl_denied(&count, &lines, net, &d, &b, soon),
            "another node has its own line"
        );
        assert!(
            acl_denied(&count, &lines, other_net, &a, &b, soon),
            "and so does the same node in another network"
        );
        assert!(
            acl_denied(&count, &lines, net, &a, &c, t0 + drop_lines::DROP_LOG_EVERY),
            "a node's line is due again once its window has passed"
        );
        assert_eq!(count.load(Ordering::Relaxed), 5);
    }

    // ─── #4600: the receive deadline ──

    /// The node's side of a socket's frames.
    type Node = futures::channel::mpsc::UnboundedSender<Result<Message, axum::Error>>;
    /// The server's side.
    type Frames = futures::channel::mpsc::UnboundedReceiver<Result<Message, axum::Error>>;

    /// The receive deadline the cells below run.
    const DEADLINE: Duration = Duration::from_secs(2);
    /// What a cell allows the runtime on top of a deadline. No cell's verdict
    /// rests on two timers closer than this.
    const SLACK: Duration = Duration::from_secs(1);

    /// A write task that never ends.
    fn writing() -> tokio::task::JoinHandle<()> {
        tokio::spawn(std::future::pending())
    }

    /// A write task whose write does not complete, as one to a node that
    /// stopped reading: its sink's one slot is taken, and nothing reads it
    /// while the returned receiver lives. Dropping the receiver fails the
    /// write, and the task ends.
    fn stuck_write() -> (
        tokio::task::JoinHandle<()>,
        futures::channel::mpsc::Receiver<Message>,
    ) {
        let (mut sink, unread) = futures::channel::mpsc::channel::<Message>(0);
        let task = tokio::spawn(async move {
            while sink.send(Message::Ping(Vec::new().into())).await.is_ok() {}
        });
        (task, unread)
    }

    /// One socket's read loop, spawned, with its deadline armed now: it
    /// returns how it ended and the data frames it forwarded.
    struct Loop {
        node: Node,
        task: tokio::task::JoinHandle<(ReadEnd, Vec<Vec<u8>>)>,
    }

    fn spawn_loop(mut write: tokio::task::JoinHandle<()>) -> Loop {
        let (node, mut frames): (Node, Frames) = futures::channel::mpsc::unbounded();
        let task = tokio::spawn(async move {
            let cancel = tokio::sync::Notify::new();
            let silence = tokio::time::sleep(DEADLINE);
            tokio::pin!(silence);
            let mut forwarded = Vec::new();
            let end = read_frames(
                &mut frames,
                &mut write,
                &cancel,
                silence.as_mut(),
                DEADLINE,
                |frame| forwarded.push(frame.to_vec()),
            )
            .await;
            write.abort();
            (end, forwarded)
        });
        Loop { node, task }
    }

    /// A deployment pings every 30 s and ends a socket silent for 90 s: three
    /// periods, within which every daemon since agent-v0.3.0-rc.203 answers a
    /// Ping. Only a test's period replaces them, and the deadline stays three
    /// of its periods.
    #[test]
    fn a_deployment_pings_every_30_s_and_ends_a_socket_silent_for_90_s() {
        let mut rc = roomler_ai_config::RcSettings::default();
        assert_eq!(
            keepalive(&rc),
            (Duration::from_secs(30), Duration::from_secs(90))
        );
        rc.derp_ping_every = Some(Duration::from_millis(400));
        assert_eq!(
            keepalive(&rc),
            (Duration::from_millis(400), Duration::from_millis(1200))
        );
    }

    /// A node that sends nothing is ended at the deadline, though the write to
    /// it does not complete: the deadline never waits on a write.
    #[tokio::test]
    async fn a_silent_node_is_ended_at_the_deadline_though_its_write_is_stuck() {
        let (write, _unread) = stuck_write();
        let started = Instant::now();
        let read = spawn_loop(write);

        let (end, forwarded) = tokio::time::timeout(DEADLINE + SLACK, read.task)
            .await
            .expect("the loop ends within the deadline")
            .unwrap();
        assert_eq!(end, ReadEnd::Silent);
        assert!(
            started.elapsed() >= DEADLINE,
            "it ended {:?} in",
            started.elapsed()
        );
        assert!(forwarded.is_empty());
        drop(read.node);
    }

    /// Each kind of frame resets the deadline on its own: four loops, each
    /// sent one kind every half deadline for three deadlines, all stay, and
    /// the data frames are forwarded. Once the frames stop, each loop ends a
    /// deadline after its last.
    #[tokio::test]
    async fn each_kind_of_frame_resets_the_deadline() {
        let kinds = [
            ("data", Message::Binary(vec![7; 40].into())),
            ("the node's Ping", Message::Ping(Vec::new().into())),
            ("its Pong", Message::Pong(Vec::new().into())),
            ("text", Message::Text("{}".into())),
        ];
        let loops: Vec<Loop> = kinds.iter().map(|_| spawn_loop(writing())).collect();
        let started = Instant::now();
        let mut last = started;
        let mut sent = 0;
        while started.elapsed() < 3 * DEADLINE {
            // Read before the frames go: each loop reads them later still.
            last = Instant::now();
            for ((_, frame), read) in kinds.iter().zip(&loops) {
                read.node.unbounded_send(Ok(frame.clone())).unwrap();
            }
            sent += 1;
            tokio::time::sleep(DEADLINE / 2).await;
        }
        for ((what, _), read) in kinds.iter().zip(&loops) {
            assert!(
                !read.task.is_finished(),
                "a node that sends {what} every half deadline is ended"
            );
        }

        for ((what, _), read) in kinds.iter().zip(loops) {
            let (end, forwarded) = tokio::time::timeout(DEADLINE + SLACK, read.task)
                .await
                .unwrap_or_else(|_| panic!("{what}: once the frames stop, the loop ends"))
                .unwrap();
            assert_eq!(end, ReadEnd::Silent, "{what}");
            assert!(
                last.elapsed() >= DEADLINE,
                "{what}: it ended {:?} after the last frame",
                last.elapsed()
            );
            let data = if *what == "data" { sent } else { 0 };
            assert_eq!(forwarded.len(), data, "{what}: the data frames forwarded");
            drop(read.node);
        }
    }

    /// A frame that has arrived proves the node however late the loop reads
    /// it: past the deadline, a data frame waiting is forwarded, and a Close
    /// after it is read as the node's close, never as its silence.
    #[tokio::test]
    async fn a_frame_that_arrived_is_read_though_the_deadline_has_passed() {
        let (node, mut frames): (Node, Frames) = futures::channel::mpsc::unbounded();
        node.unbounded_send(Ok(Message::Binary(vec![9; 40].into())))
            .unwrap();
        node.unbounded_send(Ok(Message::Close(None))).unwrap();
        let silence = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(silence);
        let mut write = writing();
        let cancel = tokio::sync::Notify::new();
        let mut forwarded = Vec::new();

        let end = read_frames(
            &mut frames,
            &mut write,
            &cancel,
            silence.as_mut(),
            DEADLINE,
            |frame| forwarded.push(frame.to_vec()),
        )
        .await;
        assert_eq!(end, ReadEnd::Closed);
        assert_eq!(forwarded, vec![vec![9u8; 40]]);
        write.abort();
    }

    /// The loop's other ends. The node's Close, a read that failed and the
    /// stream's end are the node's close. A write that failed ends the write
    /// task, and the loop with it. The socket's cancel (a rehome, a rotation)
    /// is heard though it fired before the loop began, and ahead of a frame
    /// waiting.
    #[tokio::test]
    async fn a_close_a_failed_read_a_failed_write_and_the_cancel_end_the_loop() {
        let closes: [(&str, Option<Result<Message, axum::Error>>); 3] = [
            ("a Close", Some(Ok(Message::Close(None)))),
            (
                "a failed read",
                Some(Err(axum::Error::new(std::io::Error::other("reset")))),
            ),
            ("the stream's end", None),
        ];
        for (what, frame) in closes {
            let read = spawn_loop(writing());
            match frame {
                Some(frame) => read.node.unbounded_send(frame).unwrap(),
                None => read.node.close_channel(),
            }
            let (end, _) = tokio::time::timeout(SLACK, read.task)
                .await
                .unwrap_or_else(|_| panic!("{what} did not end the loop"))
                .unwrap();
            assert_eq!(end, ReadEnd::Closed, "{what}");
        }

        let (write, unread) = stuck_write();
        drop(unread);
        let read = spawn_loop(write);
        read.node
            .unbounded_send(Ok(Message::Binary(vec![1; 40].into())))
            .unwrap();
        let (end, _) = tokio::time::timeout(SLACK, read.task)
            .await
            .expect("a failed write did not end the loop")
            .unwrap();
        assert_eq!(end, ReadEnd::WriteEnded);
        drop(read.node);

        let (node, mut frames): (Node, Frames) = futures::channel::mpsc::unbounded();
        node.unbounded_send(Ok(Message::Binary(vec![1; 40].into())))
            .unwrap();
        let cancel = tokio::sync::Notify::new();
        cancel.notify_one();
        let silence = tokio::time::sleep(DEADLINE);
        tokio::pin!(silence);
        let mut write = writing();
        let mut forwarded = Vec::new();
        let end = read_frames(
            &mut frames,
            &mut write,
            &cancel,
            silence.as_mut(),
            DEADLINE,
            |frame| forwarded.push(frame.to_vec()),
        )
        .await;
        assert_eq!(end, ReadEnd::Cancelled);
        assert!(forwarded.is_empty(), "the cancel is heard ahead of a frame");
        write.abort();
    }

    /// A socket that sends no registration frame is a lost link at the
    /// deadline, armed at its upgrade.
    #[tokio::test]
    async fn no_registration_frame_by_the_deadline_is_a_lost_link() {
        let (_node, mut frames): (Node, Frames) = futures::channel::mpsc::unbounded();
        // No permit: the budget never ends it.
        let mut waits = crate::socket_wait::SocketWait::new(None, Duration::ZERO, false);
        let started = Instant::now();
        let silence = tokio::time::sleep(DEADLINE);
        tokio::pin!(silence);

        let first = tokio::time::timeout(
            DEADLINE + SLACK,
            registration_frame(&mut frames, &mut waits, silence.as_mut()),
        )
        .await
        .expect("the wait ends within the deadline");
        assert!(matches!(first, FirstFrame::Silent), "{first:?}");
        assert!(
            started.elapsed() >= DEADLINE,
            "it ended {:?} in",
            started.elapsed()
        );
    }

    /// The registration frame is read when it comes inside the deadline, and
    /// when it has arrived by the time the deadline has passed; a socket
    /// closed before it is read as one with no frame.
    #[tokio::test]
    async fn a_registration_frame_inside_the_deadline_or_waiting_past_it_is_read() {
        let key = Message::Binary(vec![5; 32].into());

        let (node, mut frames): (Node, Frames) = futures::channel::mpsc::unbounded();
        let mut waits = crate::socket_wait::SocketWait::new(None, Duration::ZERO, false);
        let silence = tokio::time::sleep(DEADLINE);
        tokio::pin!(silence);
        let sent = key.clone();
        let sender = tokio::spawn(async move {
            tokio::time::sleep(DEADLINE - SLACK).await;
            node.unbounded_send(Ok(sent)).unwrap();
            node
        });
        let first = registration_frame(&mut frames, &mut waits, silence.as_mut()).await;
        assert!(
            matches!(&first, FirstFrame::Read(Some(Ok(frame))) if *frame == key),
            "a frame a second before the deadline: {first:?}"
        );
        drop(sender.await.unwrap());

        let (node, mut frames): (Node, Frames) = futures::channel::mpsc::unbounded();
        node.unbounded_send(Ok(key.clone())).unwrap();
        let silence = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(silence);
        let first = registration_frame(&mut frames, &mut waits, silence.as_mut()).await;
        assert!(
            matches!(&first, FirstFrame::Read(Some(Ok(frame))) if *frame == key),
            "a frame waiting past the deadline: {first:?}"
        );

        node.close_channel();
        let silence = tokio::time::sleep(DEADLINE);
        tokio::pin!(silence);
        let first = registration_frame(&mut frames, &mut waits, silence.as_mut()).await;
        assert!(
            matches!(first, FirstFrame::Read(None)),
            "a socket closed first: {first:?}"
        );
    }

    /// The socket budget's end that comes before the deadline ends the wait as
    /// the budget's (FR-162 P3): here a relay wait at `act` that runs out a
    /// second before the deadline.
    #[tokio::test]
    async fn the_budgets_end_before_the_deadline_ends_the_registration_wait() {
        use roomler_core::ws::budget::{Level, Policy, Role, SocketBudget};
        let budget = SocketBudget::new(Level::Act);
        let permit = budget.admit(Role::Relay, ObjectId::new(), Policy::COUNTED);
        let mut waits = crate::socket_wait::SocketWait::new(permit, DEADLINE - SLACK, true);
        let (_node, mut frames): (Node, Frames) = futures::channel::mpsc::unbounded();
        let silence = tokio::time::sleep(DEADLINE);
        tokio::pin!(silence);

        let first = tokio::time::timeout(
            DEADLINE + SLACK,
            registration_frame(&mut frames, &mut waits, silence.as_mut()),
        )
        .await
        .expect("the wait ends");
        assert!(matches!(first, FirstFrame::BudgetEnded), "{first:?}");
    }
}
