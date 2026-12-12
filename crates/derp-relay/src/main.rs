// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! `derp-relay` — the standalone regional DERP relay (one per relay PoP).
//!
//! A pubkey-addressed WebSocket forwarder for the overlay's both-UDP-blocked
//! carrier tier, functionally the API pods' `/derp` (see
//! `crates/api/src/ws/derp.rs`) minus everything a $5 PoP must not hold:
//!
//! - **No JWT secret.** Admission is an Ed25519 TICKET minted by the API
//!   (`remote_control::derp_ticket`); this binary holds only the PUBLIC key
//!   (`DERP_TICKET_PUBLIC_KEY`). A compromised PoP can forge nothing.
//! - **No Mongo.** The ticket carries the two facts the central relay reads
//!   from the DB: the node's overlay `network` (forwarding scope) and its
//!   `wg pubkey` (the only key it may register — checked against the first
//!   frame, so a stolen ticket can't intercept another node's traffic).
//! - **No cluster machinery.** One process per PoP; both ends of a pair are
//!   pushed the same regional URL by the API, so rendezvous is structural.
//!
//! The wire protocol is IDENTICAL to the central `/derp` (registration frame,
//! `[dst_pk(32)‖payload]` ≤ 2048 B, src-rewrite on delivery, drop-on-overflow)
//! — `DerpConn`/`DerpMux` on the agent work unchanged.
//!
//! Deployment: plain HTTP/WS on `DERP_BIND` (default `127.0.0.1:8443`); the
//! PoP's nginx terminates TLS for `derp-{region}.roomler.ai:443` and proxies
//! here (`scripts/relay-pop/`). `/healthz` serves the health cron.
//!
//! Network scope (FR-76 P3): with `DERP_NETWORKS` unset the relay serves every
//! overlay network, as the shared regional PoPs do. Set to a comma-separated
//! list of network ids, it serves only those, and answers a valid ticket for
//! any other network 403 at the upgrade, before anything is registered. Set
//! but empty or malformed, it refuses to start.
//!
//! Generation floors (FR-155 P1e): a ticket carries the token generation of
//! the control socket it was minted to. While the token rotation is on, the
//! API pushes the live floors on its poll (`POST /stats/floors`, signed with
//! the ticket key) and at each rotation's commit: per registry key, the
//! lowest generation admitted, kept at least as long as a ticket lives.
//! A ticket below its key's floor is refused, a floor that arrives ends each
//! connection below it, and while a set is held the registration of the
//! higher generation stays. The floors are kept in `DERP_FLOORS_FILE`, so a
//! restart holds them before any push. See [`Floors`].
//!
//! v1 scope note: the central relay additionally consults the overlay-ACL
//! DERP table (`ws/derp_acl.rs`) for ENFORCING tenants. Tickets don't carry
//! per-peer allow-lists yet, so a PoP enforces network scoping only; ACL
//! claims are the designed extension (the netmap already withholds denied
//! peers' keys from honest clients).

use axum::{
    Router,
    body::Bytes,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use dashmap::DashMap;
use futures::{SinkExt, StreamExt};
use roomler_ai_remote_control::derp_frame::frame_is_bulk;
use roomler_ai_remote_control::derp_ticket::{self, AllowanceSetClaims};
// Shared through remote_control so mint and verify can never version-drift.
use roomler_ai_remote_control::derp_ticket::jsonwebtoken::DecodingKey;
use roomler_ai_remote_control::{turn_stats, upgrade_auth};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// 32-byte WireGuard public key — the addressing unit.
type DerpPubKey = [u8; 32];
/// Registry key: a pubkey is reachable only WITHIN its overlay network.
type DerpKey = (String, DerpPubKey);
type Registry = Arc<DashMap<DerpKey, Registered>>;

/// The registration in place for a key: its sender, and the generation its
/// ticket carries (FR-155 P1e; `None` on a ticket without it).
struct Registered {
    tx: mpsc::Sender<Vec<u8>>,
    generation: Option<u32>,
}

/// FR-155 P1e — one live connection, as a floor's arrival reads it: every
/// connection admitted is here until it closes, whether its registration is
/// in place or a newer one replaced it.
struct Conn {
    key: DerpKey,
    generation: Option<u32>,
    end: Arc<tokio::sync::Notify>,
}
type Conns = Arc<DashMap<u64, Conn>>;

/// How a generation ranks: a ticket without one below every generation.
fn rank(generation: Option<u32>) -> i64 {
    generation.map_or(-1, i64::from)
}

/// Same limits as the central relay (`api/src/ws/derp.rs`).
const DERP_SEND_QUEUE: usize = 256;
const DERP_MAX_FRAME: usize = 2048;

/// FR-20 B — bytes this PoP has relayed, per overlay network, since process
/// start. **Cumulative and never reset**: the API's poller diffs successive
/// `/stats` samples, exactly as it already does for the host `net_*_bytes`
/// counters.
///
/// ⚠ This binary stays **DB-free** — that is a design invariant, not an
/// oversight. It holds the ticket's public key and nothing else, so a PoP
/// cannot attribute a network to a tenant and must not try. It counts; the API
/// resolves and bills.
type NetworkBytes = Arc<DashMap<String, AtomicU64>>;

/// FR-115 P4a-2 — the smallest bucket: one second at the rate, but never
/// under this, so a burst of full-size frames can always start (as on the
/// API pods).
const MIN_BURST_BYTES: f64 = 64.0 * 1024.0;
/// The longest a pushed set is kept, whatever its `ttl` says.
const MAX_SET_TTL: Duration = Duration::from_secs(3600);
/// One drop line per network per this long.
const SHAPED_LOG_EVERY: Duration = Duration::from_secs(10);

/// FR-115 P4a-2 — the relay allowance on this PoP: the over-allowance set
/// the API pushes on its `/stats` poll (`POST`, signed with the ticket key,
/// `remote_control::derp_ticket::AllowanceSetClaims`), and the per-network
/// token buckets it drives. It mirrors the API pods' throttle
/// (`modules/network/src/relay_allowance.rs`): BULK frames only, by the same
/// classifier (`remote_control::derp_frame`), so a WireGuard handshake and
/// disco always pass and the floor still connects.
///
/// ⚠ Fail open, always. A set lapses `ttl` after it ARRIVED unless a newer
/// one replaces it, so a PoP the API stops reaching throttles nothing; and
/// the PoP holds no secret and no database — it is told which networks to
/// hold back, and verifies only that the API said so.
#[derive(Default)]
struct Allowance {
    set: RwLock<Option<PushedSet>>,
    /// The held set's size: while it is 0, the hot path is one relaxed load.
    len: AtomicUsize,
    buckets: DashMap<String, Mutex<(f64, Instant)>>,
    shaped_total: AtomicU64,
    /// network → when its last drop was logged.
    logged_at: DashMap<String, Instant>,
}

struct PushedSet {
    /// network hex → throttled rate (bytes/s).
    rates: HashMap<String, u64>,
    iat: u64,
    arrived: Instant,
    ttl: Duration,
}

impl PushedSet {
    fn live(&self) -> bool {
        self.arrived.elapsed() <= self.ttl
    }
}

impl Allowance {
    /// The throttled rate for `network`, while a live set names it.
    fn rate_of(&self, network: &str) -> Option<u64> {
        if self.len.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let held = self.set.read().unwrap_or_else(|p| p.into_inner());
        match held.as_ref() {
            Some(set) if set.live() => set.rates.get(network).copied(),
            _ => {
                // Lapsed: back to the one-load fast path. Safe under the read
                // lock, since `apply` stores a new size under the write lock.
                self.len.store(0, Ordering::Relaxed);
                None
            }
        }
    }

    /// Debit `len` bytes from the network's bucket at `rate` bytes/s; `false`
    /// means over the rate, and the frame is dropped, as the API pods drop
    /// it (WireGuard rides UDP semantics; TCP inside it backs off).
    fn permits(&self, network: &str, len: usize, rate: u64) -> bool {
        let rate = rate as f64;
        let burst = rate.max(MIN_BURST_BYTES);
        let entry = self
            .buckets
            .entry(network.to_string())
            .or_insert_with(|| Mutex::new((burst, Instant::now())));
        let mut bucket = entry.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        bucket.0 = (bucket.0 + now.duration_since(bucket.1).as_secs_f64() * rate).min(burst);
        bucket.1 = now;
        if bucket.0 >= len as f64 {
            bucket.0 -= len as f64;
            true
        } else {
            false
        }
    }

    /// Count a dropped frame, and log it at most once per network per
    /// [`SHAPED_LOG_EVERY`].
    fn shaped(&self, network: &str, rate: u64) {
        let total = self.shaped_total.fetch_add(1, Ordering::Relaxed) + 1;
        let now = Instant::now();
        let due = match self.logged_at.get(network) {
            Some(at) => now.duration_since(*at) >= SHAPED_LOG_EVERY,
            None => true,
        };
        if due {
            self.logged_at.insert(network.to_string(), now);
            info!(
                %network,
                rate_bytes_per_sec = rate,
                derp_allowance_shaped_total = total,
                "derp-relay: bulk frame dropped by the relay allowance (the org is past its plan's monthly relay)"
            );
        }
    }

    /// Hold a verified set. `false` (refused) when it is older than a set
    /// still held, so a captured set cannot be replayed over a newer one.
    fn apply(&self, claims: AllowanceSetClaims) -> bool {
        let mut held = self.set.write().unwrap_or_else(|p| p.into_inner());
        if let Some(cur) = held.as_ref()
            && cur.live()
            && claims.iat < cur.iat
        {
            return false;
        }
        let rates: HashMap<String, u64> = claims.set.into_iter().collect();
        let (entered, left) = match held.as_ref().filter(|s| s.live()) {
            Some(cur) => (
                rates.keys().filter(|k| !cur.rates.contains_key(*k)).count(),
                cur.rates.keys().filter(|k| !rates.contains_key(*k)).count(),
            ),
            None => (rates.len(), 0),
        };
        // A network that left the set drops its bucket; one that re-enters
        // later starts with a full burst.
        self.buckets.retain(|k, _| rates.contains_key(k));
        self.len.store(rates.len(), Ordering::Relaxed);
        if entered > 0 || left > 0 {
            info!(
                over = rates.len(),
                entered, left, "derp-relay: the throttled networks changed"
            );
        }
        *held = Some(PushedSet {
            rates,
            iat: claims.iat,
            arrived: Instant::now(),
            ttl: Duration::from_secs(claims.ttl).min(MAX_SET_TTL),
        });
        true
    }

    /// What `/stats` reports: the live set's size, its age, the drops.
    fn snapshot(&self) -> serde_json::Value {
        let held = self.set.read().unwrap_or_else(|p| p.into_inner());
        let live = held.as_ref().filter(|s| s.live());
        serde_json::json!({
            "networks": live.map_or(0, |s| s.rates.len()),
            "age_s": live.map(|s| s.arrived.elapsed().as_secs()),
            "shaped_total": self.shaped_total.load(Ordering::Relaxed),
        })
    }
}

/// FR-155 P1e — the generation floors this PoP holds, keyed by the registry
/// key (network, WG public key), so a PoP learns no identifier it did not
/// already hold.
///
/// - **A floor refuses below it.** A ticket for its key below the floor, or
///   carrying no generation, is refused at the upgrade and again at the
///   registration ([`admit`]), until the floor's `until`, judged on this
///   relay's clock. The API sets `until` past every ticket minted below the
///   floor. Such a ticket verifies while `now <= exp + DERP_TICKET_LEEWAY_SECS`,
///   and its `exp` is at most the commit's time, plus the ticket arm's read of
///   the row (10 s at most), plus `DERP_TICKET_TTL`. `until` is the commit's
///   time plus the TTL, the leeway and an hour. Both are judged on this one
///   clock, so its own skew cancels, and at `now == until` the floor still
///   holds.
/// - **Floors only rise.** A pushed set is merged entry by entry, by the
///   higher generation and the later `until`, so an older, repeated or
///   partial set lowers no floor and ends none sooner.
/// - **A floor that arrives ends each connection below it,** through that
///   socket's own close, so the removal only the registered sender makes
///   still never removes a newer registration.
/// - **While a set is live, the registration of the higher generation
///   stays.** The API pushes a set every poll only while the token rotation
///   is on, so a set that arrived within its `ttl` says that it is on.
///   Without one, a re-registration is last-writer-wins, as before P1e.
/// - **Kept across a restart** in `DERP_FLOORS_FILE`, written on every change
///   and read at the start. With it unset they are kept in memory only, which
///   the start logs and `/stats` reports (`kept: "memory"`).
/// - **Open to everyone else.** A relay that hears no API admits every
///   ticket at or above its key's floor, and every ticket for a key with none.
struct Floors {
    held: RwLock<HashMap<DerpKey, Floor>>,
    /// When the newest set arrived, and how long it counts as live.
    set: Mutex<Option<(Instant, Duration)>>,
    newest_iat: AtomicU64,
    refused_total: AtomicU64,
    ended_total: AtomicU64,
    file: Option<std::path::PathBuf>,
    /// One merge and its write at a time, so the file follows the merges.
    write: Mutex<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Floor {
    generation: u32,
    until: u64,
}

/// `DERP_FLOORS_FILE`'s shape: the live floors, as the API pushes them.
#[derive(Serialize, Deserialize)]
struct FloorsFile {
    floors: Vec<derp_ticket::GenerationFloor>,
}

/// A base64 WG public key's 32 bytes.
fn pubkey_of(b64: &str) -> Option<DerpPubKey> {
    BASE64.decode(b64).ok()?.try_into().ok()
}

impl Floors {
    /// The floors `file` keeps that are still live. An absent file holds
    /// none; one that cannot be read or parsed is logged, and holds none.
    fn open(file: Option<std::path::PathBuf>) -> Self {
        let held = file.as_deref().map(load_floors).unwrap_or_default();
        Self {
            held: RwLock::new(held),
            set: Mutex::new(None),
            newest_iat: AtomicU64::new(0),
            refused_total: AtomicU64::new(0),
            ended_total: AtomicU64::new(0),
            file,
            write: Mutex::new(()),
        }
    }

    /// Whether a ticket for `key` at `generation` is at or above its floor.
    fn admits(&self, key: &DerpKey, generation: Option<u32>) -> bool {
        let held = self.held.read().unwrap_or_else(|p| p.into_inner());
        match held.get(key) {
            Some(floor) if unix_now() <= floor.until => {
                rank(generation) >= i64::from(floor.generation)
            }
            _ => true,
        }
    }

    /// Whether a set the API pushed arrived within its `ttl`.
    fn set_live(&self) -> bool {
        let set = self.set.lock().unwrap_or_else(|p| p.into_inner());
        matches!(*set, Some((at, ttl)) if Instant::now().duration_since(at) <= ttl)
    }

    /// Merge a verified set into the floors held: the keys whose floor it
    /// raised, with their new floor.
    fn merge(&self, claims: derp_ticket::FloorSetClaims) -> HashMap<DerpKey, u32> {
        let _write = self.write.lock().unwrap_or_else(|p| p.into_inner());
        let now = unix_now();
        let mut raised = HashMap::new();
        let to_keep = {
            let mut held = self.held.write().unwrap_or_else(|p| p.into_inner());
            let before = held.len();
            held.retain(|_, floor| floor.until >= now);
            let mut changed = held.len() != before;
            for entry in claims.floors {
                let Some(pk) = pubkey_of(&entry.pk).filter(|_| entry.until >= now) else {
                    continue;
                };
                let pushed = Floor {
                    generation: entry.generation,
                    until: entry.until,
                };
                match held.entry((entry.net, pk)) {
                    std::collections::hash_map::Entry::Vacant(v) => {
                        raised.insert(v.key().clone(), pushed.generation);
                        v.insert(pushed);
                        changed = true;
                    }
                    std::collections::hash_map::Entry::Occupied(mut o) => {
                        let was = *o.get();
                        let merged = Floor {
                            generation: was.generation.max(pushed.generation),
                            until: was.until.max(pushed.until),
                        };
                        if merged.generation > was.generation {
                            raised.insert(o.key().clone(), merged.generation);
                        }
                        if merged != was {
                            o.insert(merged);
                            changed = true;
                        }
                    }
                }
            }
            changed.then(|| {
                held.iter()
                    .map(|((net, pk), floor)| derp_ticket::GenerationFloor {
                        net: net.clone(),
                        pk: BASE64.encode(pk),
                        generation: floor.generation,
                        until: floor.until,
                    })
                    .collect::<Vec<_>>()
            })
        };
        self.newest_iat.fetch_max(claims.iat, Ordering::Relaxed);
        *self.set.lock().unwrap_or_else(|p| p.into_inner()) = Some((
            Instant::now(),
            Duration::from_secs(claims.ttl).min(MAX_SET_TTL),
        ));
        if let (Some(path), Some(floors)) = (&self.file, to_keep)
            && let Err(e) = store_floors(path, floors)
        {
            warn!(path = %path.display(), %e, "derp-relay: the floors file could not be written");
        }
        if !raised.is_empty() {
            info!(raised = raised.len(), "derp-relay: generation floors rose");
        }
        raised
    }

    /// What `/stats` reports: counts and the newest set's `iat`, never a key.
    fn snapshot(&self) -> serde_json::Value {
        let now = unix_now();
        let held = self.held.read().unwrap_or_else(|p| p.into_inner());
        let iat = self.newest_iat.load(Ordering::Relaxed);
        serde_json::json!({
            "held": held.values().filter(|floor| floor.until >= now).count(),
            "newest_iat": (iat > 0).then_some(iat),
            "set_live": self.set_live(),
            "kept": if self.file.is_some() { "file" } else { "memory" },
            "refused_total": self.refused_total.load(Ordering::Relaxed),
            "ended_total": self.ended_total.load(Ordering::Relaxed),
        })
    }
}

/// The live floors of `DERP_FLOORS_FILE`.
fn load_floors(path: &std::path::Path) -> HashMap<DerpKey, Floor> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(e) => {
            warn!(path = %path.display(), %e, "derp-relay: the floors file is unreadable; holding none until the API's next push");
            return HashMap::new();
        }
    };
    let kept: FloorsFile = match serde_json::from_slice(&raw) {
        Ok(kept) => kept,
        Err(e) => {
            warn!(path = %path.display(), %e, "derp-relay: the floors file does not parse; holding none until the API's next push");
            return HashMap::new();
        }
    };
    let now = unix_now();
    let held: HashMap<DerpKey, Floor> = kept
        .floors
        .into_iter()
        .filter(|entry| entry.until >= now)
        .filter_map(|entry| {
            let pk = pubkey_of(&entry.pk)?;
            Some((
                (entry.net, pk),
                Floor {
                    generation: entry.generation,
                    until: entry.until,
                },
            ))
        })
        .collect();
    info!(held = held.len(), path = %path.display(), "derp-relay: holding the generation floors its file keeps");
    held
}

/// Write every floor to a temporary file, renamed over the old one.
fn store_floors(
    path: &std::path::Path,
    floors: Vec<derp_ticket::GenerationFloor>,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(&FloorsFile { floors }).map_err(std::io::Error::other)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    {
        let mut file = std::fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut file, &body)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// FR-155 P1e — admit a registration for `key` at `generation`, under the
/// key's registry entry, so the check and the write are one step for that
/// key. Refused, it writes nothing, and the registration in place stays:
/// below the key's floor; or, while a set is live, below the generation of
/// the registration in place. An equal or a higher one replaces it, as a
/// reconnect always has.
fn admit(
    state: &RelayState,
    key: &DerpKey,
    tx: mpsc::Sender<Vec<u8>>,
    generation: Option<u32>,
) -> Result<(), &'static str> {
    match state.registry.entry(key.clone()) {
        dashmap::mapref::entry::Entry::Occupied(mut o) => {
            if !state.floors.admits(key, generation) {
                return Err("below its key's generation floor");
            }
            if state.floors.set_live() && rank(generation) < rank(o.get().generation) {
                return Err("below the generation of the registration in place");
            }
            o.insert(Registered { tx, generation });
        }
        dashmap::mapref::entry::Entry::Vacant(v) => {
            if !state.floors.admits(key, generation) {
                return Err("below its key's generation floor");
            }
            v.insert(Registered { tx, generation });
        }
    }
    Ok(())
}

/// FR-155 P1e — end each live connection below a floor that `raised` holds,
/// through the socket's own close.
fn end_below(state: &RelayState, raised: &HashMap<DerpKey, u32>) {
    if raised.is_empty() {
        return;
    }
    let mut ended = 0u64;
    for conn in state.conns.iter() {
        if let Some(floor) = raised.get(&conn.key)
            && rank(conn.generation) < i64::from(*floor)
        {
            conn.end.notify_one();
            ended += 1;
        }
    }
    if ended > 0 {
        state.floors.ended_total.fetch_add(ended, Ordering::Relaxed);
        info!(
            ended,
            "derp-relay: connections below a generation floor that arrived end"
        );
    }
}

/// FR-115 P4b-2 — how long this PoP keeps coturn's totals for the API to
/// pull. Every API pod pulls on every poll (30 s), so an hour outlasts a long
/// API outage; past it the bytes are lost (under-reported), never invented.
const TURN_USAGE_RETENTION_SECS: u64 = 3600;
/// The most totals kept, whatever their age: a bound on memory, not a working
/// limit (a PoP ends a handful of allocations a minute).
const TURN_USAGE_MAX_KEPT: usize = 50_000;
/// The most totals one pull returns; the rest come with `more: true`.
const TURN_USAGE_PAGE: usize = 2_000;

/// FR-115 P4b-2 — coturn's per-allocation totals on this PoP, as its
/// statistics DB published them to the PoP's own Redis
/// (`remote_control::turn_stats`), numbered and kept an hour for the API to
/// pull from `GET /stats/turn-usage`.
///
/// ⚠ Like [`NetworkBytes`], this attributes nothing. The usernames name the
/// paying org, and it is the API that books each leg, once across its pods
/// (`roomler_core::turn_bytes`): the PoP only keeps what coturn said. It does
/// not aggregate per org either, because every API pod pulls, and a
/// cumulative counter diffed by two pods is booked twice (#2763).
struct TurnUsage {
    /// Changes on every start, so a puller's cursor into an earlier process's
    /// numbering is never read against this one's.
    boot: String,
    inner: Mutex<TurnUsageInner>,
}

#[derive(Default)]
struct TurnUsageInner {
    last_seq: u64,
    kept: VecDeque<TurnTotal>,
}

/// One message as coturn published it, numbered in arrival order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct TurnTotal {
    seq: u64,
    /// When this PoP heard it (unix seconds).
    at: u64,
    /// coturn's channel and payload, verbatim.
    ch: String,
    p: String,
}

/// This process's id: when it started, and its pid. `per_network` and the
/// `turn_usage` totals start from zero with it: the API tells a restart from
/// a stale sample by it (#2763), and a `turn_usage` cursor names it.
fn boot() -> &'static str {
    static BOOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BOOT.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{nanos:x}-{:x}", std::process::id())
    })
}

impl TurnUsage {
    fn new() -> Self {
        Self {
            boot: boot().to_string(),
            inner: Mutex::default(),
        }
    }

    /// Keep one total, dropping whatever is past the retention or the cap.
    fn keep(&self, ch: String, p: String, now: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.last_seq += 1;
        let seq = g.last_seq;
        g.kept.push_back(TurnTotal {
            seq,
            at: now,
            ch,
            p,
        });
        Self::prune(&mut g, now);
    }

    fn prune(g: &mut TurnUsageInner, now: u64) {
        let oldest = now.saturating_sub(TURN_USAGE_RETENTION_SECS);
        while g.kept.len() > TURN_USAGE_MAX_KEPT || g.kept.front().is_some_and(|t| t.at < oldest) {
            g.kept.pop_front();
        }
    }

    /// The totals after `after` in this process's numbering, a page at a
    /// time. A cursor from another process (another `boot`, or none) starts
    /// from the oldest kept.
    fn after(&self, boot: Option<&str>, after: u64, now: u64) -> (Vec<TurnTotal>, bool) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::prune(&mut g, now);
        let from = if boot == Some(self.boot.as_str()) {
            after
        } else {
            0
        };
        let mut page: Vec<TurnTotal> = g
            .kept
            .iter()
            .filter(|t| t.seq > from)
            .take(TURN_USAGE_PAGE + 1)
            .cloned()
            .collect();
        let more = page.len() > TURN_USAGE_PAGE;
        page.truncate(TURN_USAGE_PAGE);
        (page, more)
    }

    /// What `/stats` reports. Its presence is how the API knows this endpoint
    /// keeps totals to pull, as `allowance`'s is for the push.
    fn snapshot(&self) -> serde_json::Value {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        serde_json::json!({
            "boot": self.boot,
            "kept": g.kept.len(),
            "last_seq": g.last_seq,
        })
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// FR-115 P4b-2 — subscribe to coturn's totals on this PoP's Redis and keep
/// them, reconnecting with a backoff. coturn and that Redis live on this
/// host; while Redis is down, only the totals published meanwhile are lost.
async fn collect_turn_usage(url: String, usage: Arc<TurnUsage>) {
    let mut backoff = 1u64;
    loop {
        match subscribe_turn_usage(&url, &usage).await {
            Ok(()) => {
                backoff = 1;
                warn!("derp-relay: coturn's statistics subscription ended; reconnecting");
            }
            Err(e) => warn!(
                %e,
                "derp-relay: subscribing to coturn's statistics failed; retrying in {backoff}s"
            ),
        }
        tokio::time::sleep(Duration::from_secs(backoff)).await;
        backoff = (backoff * 2).min(30);
    }
}

/// #3952 — the most the statistics subscription waits for this PoP's Redis
/// to answer its connect (TCP and the handshake) or one PSUBSCRIBE: the
/// server's own defaults for #3840's two bounds. The relay has no Redis
/// settings. A Redis that takes the connection and never answers then costs
/// this and a retry, never a subscriber parked for as long as the socket
/// lives. Unlike the server's subscribers, this one does not probe its own
/// connection: its Redis runs on the same host, so a connection gone deaf
/// there is a frozen Redis, which coturn cannot publish to either.
const STATS_REDIS_BOUND: Duration = Duration::from_secs(3);

/// `fut` within [`STATS_REDIS_BOUND`]; elapsed, an io `TimedOut` error that
/// names the step, so the failed line says what got no answer.
async fn within_stats_bound<T>(
    step: &str,
    fut: impl std::future::Future<Output = redis::RedisResult<T>>,
) -> redis::RedisResult<T> {
    match tokio::time::timeout(STATS_REDIS_BOUND, fut).await {
        Ok(result) => result,
        Err(_) => Err(redis::RedisError::from(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "no answer within {} ms ({step})",
                STATS_REDIS_BOUND.as_millis()
            ),
        ))),
    }
}

async fn subscribe_turn_usage(url: &str, usage: &TurnUsage) -> Result<(), redis::RedisError> {
    let client = redis::Client::open(url)?;
    let mut pubsub = within_stats_bound("connect", client.get_async_pubsub()).await?;
    for channel in turn_stats::CHANNELS {
        within_stats_bound(&format!("PSUBSCRIBE {channel}"), pubsub.psubscribe(channel)).await?;
    }
    info!("derp-relay: subscribed to coturn's statistics");
    let mut stream = pubsub.on_message();
    while let Some(msg) = stream.next().await {
        let channel = msg.get_channel_name().to_string();
        let Ok(payload) = msg.get_payload::<String>() else {
            continue;
        };
        // Keep only what the API can book. It parses again, with this code.
        if turn_stats::parse(&channel, &payload).is_some() {
            usage.keep(channel, payload, unix_now());
        }
    }
    Ok(())
}

/// FR-76 P3 — one refusal line per network per this long.
const SCOPE_LOG_EVERY: Duration = Duration::from_secs(10);

/// FR-76 P3 — the overlay networks this relay serves (`DERP_NETWORKS`).
///
/// Unset, it serves every network, exactly as before. That is a shared
/// regional PoP, which carries every tenant's network, and some of those
/// hosts have no carrier but DERP. Set, it is a node that serves only the
/// networks it names, such as a tenant's own relay, and it refuses a valid
/// ticket for any other network at the upgrade, before anything is registered.
///
/// ⚠ A value that is present never means "every network": empty or
/// malformed, the relay refuses to start ([`parse_networks`]). A node that
/// cannot read its scope serves nobody, and the operator learns of it at
/// deploy time rather than from a refused ticket later.
struct NetworkScope {
    /// `None`: every network. `Some`: exactly these ids, never empty.
    networks: Option<HashSet<String>>,
    /// The scope as the refusal line shows it: network hex only, sorted.
    shown: String,
    refused_total: AtomicU64,
    /// network → when its last refusal was logged. Keyed by verified tickets
    /// only, so by networks the API minted tickets for.
    logged_at: DashMap<String, Instant>,
}

impl NetworkScope {
    fn new(networks: Option<HashSet<String>>) -> Self {
        let shown = {
            let mut ids: Vec<&str> = networks.iter().flatten().map(String::as_str).collect();
            ids.sort_unstable();
            ids.join(",")
        };
        Self {
            networks,
            shown,
            refused_total: AtomicU64::new(0),
            logged_at: DashMap::new(),
        }
    }

    /// Whether this relay serves `network`: exact equality with an id it
    /// names. Never a prefix, never a case-folded match: the ticket's `net` is
    /// the API's own `ObjectId::to_hex`, compared as it arrives.
    fn serves(&self, network: &str) -> bool {
        match &self.networks {
            None => true,
            Some(ids) => ids.contains(network),
        }
    }

    /// Count a refused ticket, and log it at most once per network per
    /// [`SCOPE_LOG_EVERY`]; `true` when this one was logged.
    fn refused(&self, network: &str) -> bool {
        let total = self.refused_total.fetch_add(1, Ordering::Relaxed) + 1;
        let now = Instant::now();
        let due = match self.logged_at.get(network) {
            Some(at) => now.duration_since(*at) >= SCOPE_LOG_EVERY,
            None => true,
        };
        if due {
            self.logged_at.insert(network.to_string(), now);
            warn!(
                %network,
                serves = %self.shown,
                derp_scope_refused_total = total,
                "derp-relay: refused a valid ticket for a network this relay does not serve (DERP_NETWORKS)"
            );
        }
        due
    }
}

/// FR-76 P3 — `DERP_NETWORKS` as `main` reads it. Unset is every network
/// (`None`). Otherwise it is a comma-separated list of overlay network ids,
/// each 24 lowercase hex characters, as the API mints a ticket's `net`. A
/// value that is present but empty, or that holds anything else, is an error
/// naming the variable, so it can mean neither every network nor none.
fn parse_networks(
    var: Result<String, std::env::VarError>,
) -> Result<Option<HashSet<String>>, String> {
    let raw = match var {
        Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(
                "DERP_NETWORKS is set but is not valid UTF-8; unset it to serve every network"
                    .into(),
            );
        }
        Ok(raw) => raw,
    };
    if raw.trim().is_empty() {
        return Err("DERP_NETWORKS is set but empty: name the overlay networks this relay serves, or unset it to serve every network".into());
    }
    let mut ids = HashSet::new();
    for entry in raw.split(',') {
        let id = entry.trim();
        if id.len() != 24 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(format!(
                "DERP_NETWORKS: {id:?} is not an overlay network id (24 lowercase hex characters, comma-separated)"
            ));
        }
        ids.insert(id.to_string());
    }
    Ok(Some(ids))
}

#[derive(Clone)]
struct RelayState {
    registry: Registry,
    ticket_key: Arc<DecodingKey>,
    network_bytes: NetworkBytes,
    allowance: Arc<Allowance>,
    /// `REGION`: what `/stats` reports, and the region a TURN usage request
    /// must be signed for.
    region: Arc<str>,
    /// FR-115 P4b-2 — `Some` when `TURN_STATS_REDIS` names this PoP's Redis.
    turn_usage: Option<Arc<TurnUsage>>,
    /// FR-76 P3 — the networks `DERP_NETWORKS` names; unset, every network.
    scope: Arc<NetworkScope>,
    /// FR-148 D52 — what `forward_frame` drops for want of a destination.
    drops: Arc<ForwardDrops>,
    /// FR-155 P1e — the generation floors, and every live connection.
    floors: Arc<Floors>,
    conns: Conns,
    next_conn: Arc<AtomicU64>,
    /// #4600 — the period of the keepalive Ping on each `/derp` socket:
    /// `DERP_KEEPALIVE` from [`RelayState::new`], another only in a test.
    ping_every: Duration,
}

impl RelayState {
    /// The state of a relay that serves `scope`, holding the floors `floors_file` keeps.
    fn new(
        ticket_key: DecodingKey,
        region: Arc<str>,
        turn_usage: Option<Arc<TurnUsage>>,
        scope: NetworkScope,
        floors_file: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            registry: Arc::new(DashMap::new()),
            ticket_key: Arc::new(ticket_key),
            network_bytes: Arc::new(DashMap::new()),
            allowance: Arc::new(Allowance::default()),
            region,
            turn_usage,
            scope: Arc::new(scope),
            drops: Arc::new(ForwardDrops::default()),
            floors: Arc::new(Floors::open(floors_file)),
            conns: Arc::new(DashMap::new()),
            next_conn: Arc::new(AtomicU64::new(0)),
            ping_every: DERP_KEEPALIVE,
        }
    }
}

#[derive(Deserialize)]
struct DerpParams {
    ticket: Option<String>, // a daemon older than 0.4.210 sends it here: see `derp_upgrade`
}

#[tokio::main]
async fn main() {
    log_subscriber(
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        std::io::stdout,
        stdout_colour(), // #3938: a terminal, and NO_COLOR unset or empty
    )
    .init();

    let public_b64 = std::env::var("DERP_TICKET_PUBLIC_KEY")
        .expect("DERP_TICKET_PUBLIC_KEY (base64 raw 32-byte Ed25519 public key) is required");
    let ticket_key = derp_ticket::decoding_key_from_public_b64(&public_b64)
        .expect("DERP_TICKET_PUBLIC_KEY is not a valid Ed25519 public key");
    // FR-76 P3 — read before the bind, so a relay that cannot read its scope
    // never listens.
    let scope = NetworkScope::new(
        parse_networks(std::env::var("DERP_NETWORKS")).unwrap_or_else(|e| panic!("{e}")),
    );
    if scope.networks.is_some() {
        info!(serves = %scope.shown, "derp-relay: serving only the overlay networks DERP_NETWORKS names");
    }
    let bind = std::env::var("DERP_BIND").unwrap_or_else(|_| "127.0.0.1:8443".into());
    let region: Arc<str> = std::env::var("REGION").unwrap_or_default().into();

    // FR-115 P4b-2 — keep coturn's totals for the API when this PoP's coturn
    // publishes them to a local Redis (`redis-statsdb`).
    let turn_usage = match std::env::var("TURN_STATS_REDIS") {
        Ok(url) if !url.trim().is_empty() => {
            if region.is_empty() {
                warn!("TURN_STATS_REDIS is set but REGION is empty: every pull will be refused");
            }
            let usage = Arc::new(TurnUsage::new());
            tokio::spawn(collect_turn_usage(url, usage.clone()));
            info!(%region, "derp-relay: keeping coturn's totals for the API to pull");
            Some(usage)
        }
        _ => None,
    };

    // FR-155 P1e — where the generation floors are kept across a restart.
    let floors_file = std::env::var("DERP_FLOORS_FILE")
        .ok()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from);
    if floors_file.is_none() {
        warn!(
            "DERP_FLOORS_FILE is unset: the generation floors are kept in memory only, and a restart holds none until the API's next push"
        );
    }

    let state = RelayState::new(ticket_key, region, turn_usage, scope, floors_file);
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .unwrap_or_else(|e| panic!("bind {bind}: {e}"));
    info!(%bind, "derp-relay listening");
    axum::serve(listener, app).await.expect("serve");
}

fn router(state: RelayState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        // FR-115 P4a-2 — the API's poll GETs the snapshot and POSTs the
        // over-allowance set, on the one path nginx already proxies.
        .route("/stats", get(stats).post(allowance_push))
        // FR-115 P4b-2 — under `/stats`, because nginx proxies that prefix
        // already, so no PoP's nginx needs a change.
        .route("/stats/turn-usage", get(turn_usage_pull))
        // FR-155 P1e — under `/stats` too, for the same reason.
        .route("/stats/floors", axum::routing::post(floors_push))
        .route("/derp", get(derp_upgrade))
        .with_state(state)
}

/// `POST /stats/floors` — FR-155 P1e: the API's live generation floors, an
/// EdDSA JWT signed with the ticket key (`remote_control::derp_ticket::
/// verify_floor_set`). 204 when merged; 401 when it does not verify; 400 when
/// the body is not text. A refused set changes nothing. A merged one ends
/// each live connection below a floor it raised.
async fn floors_push(State(state): State<RelayState>, body: Bytes) -> StatusCode {
    let Ok(token) = std::str::from_utf8(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    let claims = match derp_ticket::verify_floor_set(token.trim(), &state.ticket_key) {
        Ok(c) => c,
        Err(e) => {
            debug!(%e, "derp-relay: refused a floor set");
            return StatusCode::UNAUTHORIZED;
        }
    };
    let raised = state.floors.merge(claims);
    end_below(&state, &raised);
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct TurnUsageParams {
    boot: Option<String>,
    after: Option<u64>,
}

/// `GET /stats/turn-usage?boot=…&after=…` — FR-115 P4b-2: the coturn totals
/// this PoP keeps, after the caller's cursor (`boot` + the last `seq` read).
/// Not public, unlike `/stats`, because the usernames name orgs and
/// principals: `Authorization: Bearer` must carry a request the API signed
/// with the ticket key for THIS region
/// (`remote_control::derp_ticket::verify_turn_usage_request`). 404 when this
/// PoP keeps no totals (`TURN_STATS_REDIS` unset), 401 when the request does
/// not verify.
async fn turn_usage_pull(
    State(state): State<RelayState>,
    Query(q): Query<TurnUsageParams>,
    headers: HeaderMap,
) -> Response {
    let Some(usage) = &state.turn_usage else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(token) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(e) =
        derp_ticket::verify_turn_usage_request(token.trim(), &state.ticket_key, &state.region)
    {
        debug!(%e, "derp-relay: refused a turn usage request");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let (totals, more) = usage.after(q.boot.as_deref(), q.after.unwrap_or(0), unix_now());
    axum::Json(serde_json::json!({
        "boot": usage.boot,
        "totals": totals,
        "more": more,
    }))
    .into_response()
}

/// `POST /stats` — FR-115 P4a-2: the API's over-allowance set, an EdDSA JWT
/// signed with the ticket key (`remote_control::derp_ticket::
/// verify_allowance_set`). 204 when held; 401 when it does not verify (a
/// foreign key, a ticket, expired); 409 when it is older than a set still
/// held. Whatever is refused changes nothing.
async fn allowance_push(State(state): State<RelayState>, body: Bytes) -> StatusCode {
    let Ok(token) = std::str::from_utf8(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    let claims = match derp_ticket::verify_allowance_set(token.trim(), &state.ticket_key) {
        Ok(c) => c,
        Err(e) => {
            debug!(%e, "derp-relay: refused an allowance set");
            return StatusCode::UNAUTHORIZED;
        }
    };
    if state.allowance.apply(claims) {
        StatusCode::NO_CONTENT
    } else {
        debug!("derp-relay: an allowance set older than the one held; ignored");
        StatusCode::CONFLICT
    }
}

/// `GET /stats` — the PoP's load snapshot for the API's load-aware region
/// routing: system load/memory/uptime + per-interface traffic counters from
/// `/proc` (host-visible: the container runs host-network and /proc's
/// loadavg/meminfo/net are not namespaced away), live DERP registrations from
/// the in-process registry, and coturn's allocation gauges scraped from its
/// localhost prometheus listener (absent → `null`, never an error — a PoP
/// without the coturn exporter still reports its system half).
async fn stats(State(state): State<RelayState>) -> axum::Json<serde_json::Value> {
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut load_it = load.split_whitespace();
    let load1: f64 = load_it.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let load5: f64 = load_it.next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mem_kb = |key: &str| -> u64 {
        meminfo
            .lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };

    // Aggregate rx/tx across physical interfaces (skip lo). Monotonic
    // counters — the poller derives rates from successive samples.
    let netdev = std::fs::read_to_string("/proc/net/dev").unwrap_or_default();
    let (mut rx, mut tx) = (0u64, 0u64);
    for line in netdev.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let f: Vec<u64> = rest
            .split_whitespace()
            .map(|v| v.parse().unwrap_or(0))
            .collect();
        if f.len() >= 9 {
            rx = rx.saturating_add(f[0]);
            tx = tx.saturating_add(f[8]);
        }
    }

    let uptime_s: f64 = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or(0.0);

    axum::Json(serde_json::json!({
        "region": &*state.region,
        // #2763 — which process `per_network` belongs to: it restarts from
        // zero with the process (the host's `net_*_bytes` do not).
        "boot": boot(),
        "cpus": cpus,
        "load1": load1,
        "load5": load5,
        "mem_total_kb": mem_kb("MemTotal:"),
        "mem_available_kb": mem_kb("MemAvailable:"),
        "net_rx_bytes": rx,
        "net_tx_bytes": tx,
        "uptime_s": uptime_s,
        "derp_registrations": state.registry.len(),
        // FR-20 B — cumulative relayed bytes per overlay network, since this
        // process started (entries are only ever added to). The API books the
        // growth against a baseline every pod shares, keyed by `boot` (#2763),
        // and resolves network → tenant; this binary never learns which tenant
        // is which.
        //
        // ⚠ A restart resets these to zero under a new `boot`, which the API
        // takes as a new baseline and books nothing for — the bucket
        // under-reports the interval rather than going wrong. Do not "fix" it
        // with a fabricated carry-over; an invented byte on a cost ledger is
        // worse than a missing one.
        "per_network": state
            .network_bytes
            .iter()
            .map(|e| (e.key().clone(), e.value().load(Ordering::Relaxed)))
            .collect::<std::collections::HashMap<String, u64>>(),
        "coturn": coturn_prometheus().await,
        // FR-115 P4a-2 — the relay allowance as this PoP holds it: how many
        // networks are throttled, how old the pushed set is, and the frames
        // dropped. `age_s` null = no live set (nothing is throttled).
        "allowance": state.allowance.snapshot(),
        // FR-155 P1e — the generation floors this PoP holds: counts and the
        // newest set's `iat`, never a key. Its presence (an object) is how the
        // API knows this PoP takes floors.
        "floors": state.floors.snapshot(),
        // FR-115 P4b-2 — present (an object) only when this PoP keeps coturn's
        // totals: the API pulls `/stats/turn-usage` from exactly those.
        "turn_usage": state.turn_usage.as_ref().map(|u| u.snapshot()),
    }))
}

/// Scrape coturn's localhost prometheus listener (`prometheus` directive,
/// :9641 — firewalled to loopback by provision.sh) for the gauges the router
/// cares about. Minimal HTTP/1.0 over a raw socket — not worth an HTTP-client
/// dependency for one localhost endpoint. `null` on any failure.
async fn coturn_prometheus() -> serde_json::Value {
    let fetch = async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", 9641))
            .await
            .ok()?;
        s.write_all(b"GET /metrics HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .ok()?;
        let mut body = String::new();
        s.read_to_string(&mut body).await.ok()?;
        let gauge = |name: &str| -> f64 {
            body.lines()
                .filter(|l| l.starts_with(name) && !l.starts_with('#'))
                .filter_map(|l| l.split_whitespace().last()?.parse::<f64>().ok())
                .sum()
        };
        Some(serde_json::json!({
            // Live allocations = the direct "how busy is this TURN" signal.
            "allocations": gauge("turn_total_allocations"),
            "sessions": gauge("turn_total_sessions"),
        }))
    };
    match tokio::time::timeout(std::time::Duration::from_secs(1), fetch).await {
        Ok(Some(v)) => v,
        _ => serde_json::Value::Null,
    }
}

/// `GET /derp` with `Authorization: Bearer <eddsa-jwt>`, or `?ticket=` from a
/// daemon older than 0.4.210 (#3656: the header decides when both come) —
/// verify the ticket, then upgrade. The query's ticket is optional, so a dial
/// with the header alone is not the `Query` extractor's 400; with neither, the
/// answer is a 401 whose challenge says no ticket arrived. FR-76 P3: a relay
/// that serves only some networks (`DERP_NETWORKS`) answers 403 to a valid
/// ticket for any other, here, before anything is registered.
async fn derp_upgrade(
    State(state): State<RelayState>,
    Query(params): Query<DerpParams>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let Some((ticket, _)) = upgrade_auth::presented(authorization, params.ticket.as_deref()) else {
        return refused_ticket(false);
    };
    let claims = match derp_ticket::verify(ticket, &state.ticket_key) {
        Ok(c) => c,
        Err(e) => {
            debug!(%e, "derp-relay: rejected ticket");
            return refused_ticket(true);
        }
    };
    if !state.scope.serves(&claims.net) {
        state.scope.refused(&claims.net);
        return Response::builder()
            .status(403)
            .body("Forbidden (this relay does not serve the ticket's network)".into())
            .unwrap();
    }
    // FR-155 P1e — a ticket below its key's floor is refused here, before
    // anything is registered, with the 401 of a ticket that does not verify.
    if let Some(pk) = pubkey_of(&claims.pk)
        && !state
            .floors
            .admits(&(claims.net.clone(), pk), claims.generation)
    {
        state.floors.refused_total.fetch_add(1, Ordering::Relaxed);
        debug!(network = %claims.net, "derp-relay: a ticket below its key's generation floor");
        return refused_ticket(true);
    }
    ws.on_upgrade(move |socket| {
        handle_socket(state, socket, claims.net, claims.pk, claims.generation)
    })
}

/// The relay's 401, with the Bearer challenge (#3656): `presented` says
/// whether a ticket arrived in either carrier. A newer daemon tries the query
/// form only when the challenge names no `error`.
fn refused_ticket(presented: bool) -> Response {
    let mut resp = Response::builder()
        .status(401)
        .body("Unauthorized (derp ticket)".into())
        .unwrap();
    if let Some(challenge) = upgrade_auth::challenge_for(401, presented) {
        resp.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static(challenge),
        );
    }
    resp
}

/// #4600 — the period of the relay's keepalive Ping on each `/derp` socket,
/// sent from the socket's write task, the first one period in: 30 s, as the
/// central relay's (`DERP_KEEPALIVE`, `crates/modules/network/src/derp.rs`).
const DERP_KEEPALIVE: Duration = Duration::from_secs(30);
/// #4600 — how many keepalive periods with no frame from the node end its
/// socket, as a lost link: 90 s, as on the central relay. Every daemon that
/// dials a regional relay (since agent-v0.3.0-rc.302) pings every 25 s on its
/// own and answers each Ping while it reads, so a healthy idle node delivers
/// a frame several times in each deadline, and a late or a lost one never
/// ends it.
const DERP_SILENT_PERIODS: u32 = 3;

impl RelayState {
    /// #4600 — the keepalive period and the receive deadline a `/derp`
    /// socket runs: [`DERP_KEEPALIVE`] and [`DERP_SILENT_PERIODS`] of it, or
    /// a test's period. The relay's configuration is its environment, and no
    /// variable sets this.
    fn keepalive(&self) -> (Duration, Duration) {
        (self.ping_every, self.ping_every * DERP_SILENT_PERIODS)
    }
}

/// Drive one connection: validate the registration frame against the ticket's
/// pubkey, register, pump frames until close. Mirrors the central relay's
/// loop (identity-gated deregistration; re-registration by [`admit`], which
/// is last-writer-wins unless a generation decides). FR-155 P1e:
/// `generation` is what the ticket carries.
async fn handle_socket(
    state: RelayState,
    socket: WebSocket,
    network: String,
    ticket_pk: String,
    generation: Option<u32>,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    // #4600 — the socket's receive deadline, armed at its upgrade. The
    // registration frame is awaited under it, and the read loop ends a node
    // that has delivered no frame for `rx_deadline`.
    let (ping_every, rx_deadline) = state.keepalive();
    let silence = tokio::time::sleep(rx_deadline);
    tokio::pin!(silence);

    // First frame MUST be the 32-byte registration pubkey and MUST equal the
    // ticket's `pk` — a node can only register the key its ticket names.
    // #4600 — a frame that has arrived comes first, however late the wait
    // reads it; the deadline last. A socket with no frame by then is a lost
    // link, dropped with nothing written to it.
    let first = tokio::select! {
        biased;
        first = ws_rx.next() => first,
        () = silence.as_mut() => {
            info!(
                %network, silent_s = rx_deadline.as_secs(),
                "derp-relay: no registration frame within the receive deadline; ending the socket as a lost link"
            );
            return;
        }
    };
    // The registration frame is a frame: the deadline runs from it.
    silence
        .as_mut()
        .reset(tokio::time::Instant::now() + rx_deadline);
    let self_pubkey: DerpPubKey = match first {
        Some(Ok(Message::Binary(b))) if b.len() == 32 => {
            let mut k = [0u8; 32];
            k.copy_from_slice(&b[..]);
            k
        }
        _ => {
            debug!("derp-relay: bad or absent registration frame; closing");
            return;
        }
    };
    if BASE64.encode(self_pubkey) != ticket_pk {
        warn!("derp-relay: registration pubkey != ticket pk; refusing");
        return;
    }

    let key: DerpKey = (network.clone(), self_pubkey);
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(DERP_SEND_QUEUE);
    // FR-155 P1e — the connection is listed BEFORE its admission reads the
    // floors. A floor that arrives after that read ends it from the list
    // (`end_below`); one that arrives before is read, and refuses it.
    let conn_id = state.next_conn.fetch_add(1, Ordering::Relaxed);
    let end = Arc::new(tokio::sync::Notify::new());
    state.conns.insert(
        conn_id,
        Conn {
            key: key.clone(),
            generation,
            end: end.clone(),
        },
    );
    // A reconnect replaces the registration in place; the socket it replaced
    // keeps working as a SENDER until it closes.
    if let Err(reason) = admit(&state, &key, out_tx.clone(), generation) {
        state.conns.remove(&conn_id);
        state.floors.refused_total.fetch_add(1, Ordering::Relaxed);
        info!(%network, reason, "derp-relay: registration refused");
        return;
    }
    info!(%network, "derp-relay: node registered");

    // #4600 — the write task also pings the node every `ping_every`, the first
    // one period in, so a node that reads answers with a Pong: a frame. A
    // write that fails ends the task, and with it the read loop. This task
    // owns the sink, so a write stuck on a node that stopped reading holds
    // it alone, and the read loop's deadline never waits on it.
    let mut write = tokio::spawn(async move {
        let mut ping =
            tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let message = tokio::select! {
                frame = out_rx.recv() => match frame {
                    Some(frame) => Message::Binary(frame.into()),
                    None => break,
                },
                _ = ping.tick() => Message::Ping(Vec::new().into()),
            };
            if ws_tx.send(message).await.is_err() {
                break;
            }
        }
        let _ = ws_tx.close().await;
    });

    loop {
        tokio::select! {
            // #4600 — the ends first, each heard at once: the write task's,
            // then a floor's. Then the frames; the receive deadline last, as
            // a frame that has arrived proves the node however late the loop
            // reads it.
            biased;
            _ = &mut write => break,
            // FR-155 P1e — a floor above this connection's generation arrived.
            _ = end.notified() => {
                info!(%network, "derp-relay: a registration below its key's generation floor ends");
                break;
            }
            msg = ws_rx.next() => {
                // #4600 — every frame resets the deadline before it is
                // matched: data, the node's own Ping, its Pong to the
                // relay's, text, a Close.
                silence
                    .as_mut()
                    .reset(tokio::time::Instant::now() + rx_deadline);
                match msg {
                    Some(Ok(Message::Binary(frame))) => {
                        forward_frame(
                            &state.registry,
                            &state.network_bytes,
                            &state.allowance,
                            &state.drops,
                            &network,
                            &self_pubkey,
                            &frame[..],
                        );
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {} // text/ping/pong — axum auto-pongs
                }
            }
            // #4600 — no frame within the deadline: a lost link. The teardown
            // below lets its registration go, as after a read that failed.
            () = silence.as_mut() => {
                info!(
                    %network, silent_s = rx_deadline.as_secs(),
                    "derp-relay: the node delivered no frame within its receive deadline; ending its socket as a lost link"
                );
                break;
            }
        }
    }

    // Deregister only if we're still the registered sender (a newer
    // reconnect may have replaced us; we must not evict it).
    state
        .registry
        .remove_if(&key, |_, r| r.tx.same_channel(&out_tx));
    state.conns.remove(&conn_id);
    write.abort();
    info!(%network, "derp-relay: node disconnected");
}

/// FR-148 D52 — one drop line per network and destination per this long. The
/// central relay keeps this rule and these constants in its own copy (#4805,
/// `crates/modules/network/src/derp/drop_lines.rs`).
const DROP_LOG_EVERY: Duration = Duration::from_secs(30);
/// FR-148 D52 — the most (network, destination) pairs one cause's line book
/// holds (a race can add one more per thread in flight). Past it the counts
/// still move, and a new pair's line waits for the next sweep, which runs at
/// most once per [`DROP_LOG_EVERY`] and removes the pairs whose last line is
/// older than that.
const DROP_LOG_KEYS: usize = 4096;

/// The first 8 hex characters of a pubkey: enough to match a drop line here
/// with the node's own lines and the central relay's, never a whole key.
fn pk8(pk: &DerpPubKey) -> String {
    pk.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

/// FR-148 D52 — when each (network, destination) last had a drop line, for
/// one cause.
#[derive(Default)]
struct DropLines {
    at: DashMap<DerpKey, Instant>,
    /// When a full book was last swept.
    swept: Mutex<Option<Instant>>,
}

/// FR-148 D52 — the frames [`forward_frame`] drops once the allowance has
/// passed them, which it dropped in silence before: one for a destination
/// with no registration on this relay (the peer is offline, or registered on
/// another relay), one for a destination whose send queue refused it (a slow
/// or half-open consumer). Each is counted for the life of the process and
/// logged at most once per network and destination per [`DROP_LOG_EVERY`],
/// with both keys as [`pk8`]: the central relay's two lines, under this
/// binary's prefix.
///
/// Held once per process in [`RelayState`], as [`Allowance`] and
/// [`NetworkScope`] are, rather than in statics, so a test reads its own
/// relay's counts.
#[derive(Default)]
struct ForwardDrops {
    miss_total: AtomicU64,
    full_total: AtomicU64,
    miss_lines: DropLines,
    full_lines: DropLines,
}

impl ForwardDrops {
    /// Count a frame for a destination this relay holds no registration for,
    /// and log it when due; `true` when this one was logged.
    fn missed(&self, key: &DerpKey, src: &DerpPubKey) -> bool {
        let total = self.miss_total.fetch_add(1, Ordering::Relaxed) + 1;
        let due = drop_log_due(&self.miss_lines, key, Instant::now());
        if due {
            info!(
                network = %key.0,
                src = %pk8(src),
                dst = %pk8(&key.1),
                derp_miss_total = total,
                "derp-relay: dropped a frame for an unregistered dst (peer offline, or registered on another relay)"
            );
        }
        due
    }

    /// Count a frame its destination's queue refused, and log it when due;
    /// `true` when this one was logged.
    fn full(&self, key: &DerpKey, src: &DerpPubKey) -> bool {
        let total = self.full_total.fetch_add(1, Ordering::Relaxed) + 1;
        let due = drop_log_due(&self.full_lines, key, Instant::now());
        if due {
            warn!(
                network = %key.0,
                src = %pk8(src),
                dst = %pk8(&key.1),
                derp_full_total = total,
                "derp-relay: dropped a frame on a full destination queue (slow or half-open consumer)"
            );
        }
        due
    }
}

/// FR-148 D52 — `true` at most once per [`DROP_LOG_EVERY`] per `key`, and
/// books the slot when it is. A pair not yet in a full book waits for a
/// sweep, which frees the pairs whose window has passed and runs at most
/// once per window.
fn drop_log_due(lines: &DropLines, key: &DerpKey, now: Instant) -> bool {
    // Copied out, so no shard guard is held across the calls below.
    let booked = lines.at.get(key).map(|at| *at);
    match booked {
        Some(at) if now.duration_since(at) < DROP_LOG_EVERY => return false,
        Some(_) => {}
        None if lines.at.len() >= DROP_LOG_KEYS => {
            let mut swept = lines.swept.lock().unwrap_or_else(|p| p.into_inner());
            if swept.is_some_and(|at| now.duration_since(at) < DROP_LOG_EVERY) {
                return false;
            }
            *swept = Some(now);
            lines
                .at
                .retain(|_, at| now.duration_since(*at) < DROP_LOG_EVERY);
            if lines.at.len() >= DROP_LOG_KEYS {
                return false;
            }
        }
        None => {}
    }
    lines.at.insert(key.clone(), now);
    true
}

/// `[dst_pk(32)‖payload]` from `src` → `[src_pk(32)‖payload]` to dst, only
/// within `network`. Drops silently on short/oversized frames (the carrier is
/// loss-tolerant). FR-148 D52 — a frame for an unknown dst, or one a full
/// destination queue refuses, is dropped too, but counted and paced into a
/// line ([`ForwardDrops`]).
fn forward_frame(
    registry: &Registry,
    network_bytes: &NetworkBytes,
    allowance: &Allowance,
    drops: &ForwardDrops,
    network: &str,
    src_pubkey: &DerpPubKey,
    frame: &[u8],
) {
    if frame.len() < 32 || frame.len() > DERP_MAX_FRAME {
        return;
    }
    let mut dst = [0u8; 32];
    dst.copy_from_slice(&frame[..32]);
    let payload = &frame[32..];
    // FR-115 P4a-2 — the relay allowance, exactly as on the API pods: a
    // network whose org is past its plan's monthly relay has its BULK frames
    // held to its rate, and a WireGuard handshake and disco always pass. While
    // no set is held, this is one relaxed atomic load.
    if let Some(rate) = allowance.rate_of(network)
        && frame_is_bulk(payload)
        && !allowance.permits(network, frame.len(), rate)
    {
        allowance.shaped(network, rate);
        return;
    }
    let key: DerpKey = (network.to_string(), dst);
    let sender = match registry.get(&key) {
        Some(r) => r.tx.clone(),
        None => {
            drops.missed(&key, src_pubkey);
            return;
        }
    };
    let mut out = Vec::with_capacity(32 + payload.len());
    out.extend_from_slice(src_pubkey);
    out.extend_from_slice(payload);
    let n = out.len() as u64;
    // FR-20 B — count only what we actually delivered. Same rule as the API
    // pod: a frame dropped on a full queue cost us nothing and must not appear
    // on any tenant's ledger. One atomic add; the PoP never touches a DB.
    if sender.try_send(out).is_ok() {
        if let Some(c) = network_bytes.get(network) {
            c.fetch_add(n, Ordering::Relaxed);
        } else {
            network_bytes
                .entry(network.to_string())
                .or_insert_with(|| AtomicU64::new(0))
                .fetch_add(n, Ordering::Relaxed);
        }
    } else {
        // Full, or closed by a consumer whose registration is not yet gone:
        // either way the frame is lost here, as on the central relay.
        drops.full(&key, src_pubkey);
    }
}

/// #3938 — whether the relay's log lines are coloured: only when stdout is a
/// terminal and `NO_COLOR` is unset or empty. Under a service manager or a
/// container runtime stdout is a pipe, so the host stores plain text, with the
/// same words, levels, targets and fields.
///
/// The same rule, word for word, lives in three other homes, each with this
/// table test: the server (`crates/api/src/logging.rs`), the daemon, companion
/// and Setup wizard (`roomler_node_core::logging::colour`,
/// `crates/agent-core/src/logging.rs`) and the CLI
/// (`agents/roomler-cli/src/cli.rs`). The relay's one Roomler dependency is the
/// wire crate (`roomler-ai-remote-control`), no home for a console rule, so it
/// keeps this copy.
fn colour(stdout_is_terminal: bool, no_color: Option<&std::ffi::OsStr>) -> bool {
    stdout_is_terminal && no_color.is_none_or(std::ffi::OsStr::is_empty)
}

/// #3938 — [`colour`] asked of this process's stdout, once, at start.
fn stdout_colour() -> bool {
    use std::io::IsTerminal;
    colour(
        std::io::stdout().is_terminal(),
        std::env::var_os("NO_COLOR").as_deref(),
    )
}

/// #3938 — the relay's log, as `main` installs it: `filter`, then every line
/// into `writer`, in the library's full format, coloured only when `colour`
/// says so ([`stdout_colour`]).
#[expect(
    clippy::disallowed_methods,
    reason = "the relay's console: its colour is the caller's, from stdout_colour (root clippy.toml, #3938)"
)]
fn log_subscriber<W>(
    filter: tracing_subscriber::EnvFilter,
    writer: W,
    colour: bool,
) -> tracing_subscriber::fmt::SubscriberBuilder<
    tracing_subscriber::fmt::format::DefaultFields,
    tracing_subscriber::fmt::format::Format,
    tracing_subscriber::EnvFilter,
    W,
>
where
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(colour)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use roomler_ai_remote_control::derp_ticket::DerpTicketSigner;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    fn pk(byte: u8) -> DerpPubKey {
        [byte; 32]
    }

    fn test_signer() -> (DerpTicketSigner, DecodingKey) {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let signer = DerpTicketSigner::from_pkcs8_b64(&BASE64.encode(pkcs8.as_ref())).unwrap();
        let key = derp_ticket::decoding_key_from_public_b64(signer.public_key_b64()).unwrap();
        (signer, key)
    }

    async fn serve(key: DecodingKey) -> (std::net::SocketAddr, Registry) {
        let (addr, registry, _) = serve_with(key, None).await;
        (addr, registry)
    }

    /// A relay for region `us-east`; `turn_usage` as `TURN_STATS_REDIS` would
    /// set it.
    async fn serve_with(
        key: DecodingKey,
        turn_usage: Option<Arc<TurnUsage>>,
    ) -> (std::net::SocketAddr, Registry, Option<Arc<TurnUsage>>) {
        let (addr, registry, _) = serve_state(key, turn_usage.clone(), None).await;
        (addr, registry, turn_usage)
    }

    /// FR-76 P3 — a relay serving only `networks`, as `DERP_NETWORKS` sets it.
    async fn serve_scoped(
        key: DecodingKey,
        networks: &[&str],
    ) -> (std::net::SocketAddr, Registry, Arc<NetworkScope>) {
        let ids = networks.iter().map(|n| n.to_string()).collect();
        serve_state(key, None, Some(ids)).await
    }

    /// A relay for region `us-east`, with its `TURN_STATS_REDIS` and its
    /// `DERP_NETWORKS` (`None`: unset).
    async fn serve_state(
        key: DecodingKey,
        turn_usage: Option<Arc<TurnUsage>>,
        networks: Option<HashSet<String>>,
    ) -> (std::net::SocketAddr, Registry, Arc<NetworkScope>) {
        let state = RelayState::new(
            key,
            "us-east".into(),
            turn_usage,
            NetworkScope::new(networks),
            None,
        );
        let (registry, scope) = (state.registry.clone(), state.scope.clone());
        let app = router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (addr, registry, scope)
    }

    async fn connect(
        addr: std::net::SocketAddr,
        ticket: &str,
        reg_pk: DerpPubKey,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        let url = format!("ws://{addr}/derp?ticket={ticket}");
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        ws.send(WsMsg::Binary(reg_pk.to_vec().into()))
            .await
            .unwrap();
        ws
    }

    #[tokio::test]
    async fn forwards_within_network_and_rewrites_src() {
        let (signer, key) = test_signer();
        let (addr, _) = serve(key).await;
        let (a, b) = (pk(0xAA), pk(0xBB));
        let (ta, _) = signer.mint("net1", &BASE64.encode(a)).unwrap();
        let (tb, _) = signer.mint("net1", &BASE64.encode(b)).unwrap();
        let mut ws_a = connect(addr, &ta, a).await;
        let mut ws_b = connect(addr, &tb, b).await;
        // Registration is processed on the relay's read loop; give B's
        // registry insert a beat before A sends.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let mut frame = b.to_vec();
        frame.extend_from_slice(&[1, 2, 3]);
        ws_a.send(WsMsg::Binary(frame.into())).await.unwrap();

        let got = tokio::time::timeout(std::time::Duration::from_secs(5), ws_b.next())
            .await
            .expect("B receives within 5s")
            .unwrap()
            .unwrap();
        let data = got.into_data();
        assert_eq!(&data[..32], &a, "src prefix rewritten to the sender");
        assert_eq!(&data[32..], &[1, 2, 3]);
    }

    #[tokio::test]
    async fn never_crosses_networks_and_rejects_bad_tickets() {
        let (signer, key) = test_signer();
        let (addr, _) = serve(key).await;
        let (a, b) = (pk(0x01), pk(0x02));
        let (ta, _) = signer.mint("net1", &BASE64.encode(a)).unwrap();
        // Same pubkey B, registered in ANOTHER network.
        let (tb, _) = signer.mint("net2", &BASE64.encode(b)).unwrap();
        let mut ws_a = connect(addr, &ta, a).await;
        let mut ws_b = connect(addr, &tb, b).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let mut frame = b.to_vec();
        frame.extend_from_slice(&[9]);
        ws_a.send(WsMsg::Binary(frame.into())).await.unwrap();
        // Cross-network: B must receive nothing.
        let r = tokio::time::timeout(std::time::Duration::from_millis(500), ws_b.next()).await;
        assert!(r.is_err(), "cross-network frame must not be delivered");

        // A ticket signed by a FOREIGN key is refused at upgrade.
        let (foreign_signer, _) = test_signer();
        let (bad, _) = foreign_signer.mint("net1", &BASE64.encode(a)).unwrap();
        let url = format!("ws://{addr}/derp?ticket={bad}");
        assert!(
            tokio_tungstenite::connect_async(&url).await.is_err(),
            "foreign-signed ticket must 401"
        );
    }

    type Ws = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// #3656 — dial `/derp` with the ticket in the query, in an
    /// `Authorization` value, both or neither. The refusal's status and its
    /// `WWW-Authenticate` when the upgrade is refused.
    async fn dial(
        addr: std::net::SocketAddr,
        query_ticket: Option<&str>,
        authorization: Option<&str>,
    ) -> Result<Ws, (u16, Option<String>)> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        use tokio_tungstenite::tungstenite::http::{HeaderValue, header};
        let url = match query_ticket {
            Some(t) => format!("ws://{addr}/derp?ticket={t}&tid=t1"),
            None => format!("ws://{addr}/derp?tid=t1"),
        };
        let mut req = url.into_client_request().unwrap();
        if let Some(a) = authorization {
            req.headers_mut()
                .insert(header::AUTHORIZATION, HeaderValue::from_str(a).unwrap());
        }
        match tokio_tungstenite::connect_async(req).await {
            Ok((ws, _)) => Ok(ws),
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Err((
                resp.status().as_u16(),
                resp.headers()
                    .get(header::WWW_AUTHENTICATE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string),
            )),
            Err(e) => panic!("the upgrade failed oddly: {e}"),
        }
    }

    /// #3656 — a ticket in an `Authorization: Bearer` header admits a node as
    /// the query form does, and the two meet: a node that dials with the
    /// header relays to one that dialled as every released daemon does.
    #[tokio::test]
    async fn a_ticket_in_a_bearer_header_registers_and_relays() {
        let (signer, key) = test_signer();
        let (addr, _) = serve(key).await;
        let (a, b) = (pk(0xA1), pk(0xB1));
        let (ta, _) = signer.mint("net1", &BASE64.encode(a)).unwrap();
        let (tb, _) = signer.mint("net1", &BASE64.encode(b)).unwrap();
        let mut ws_a = dial(addr, None, Some(&format!("Bearer {ta}")))
            .await
            .expect("the header form upgrades");
        ws_a.send(WsMsg::Binary(a.to_vec().into())).await.unwrap();
        let mut ws_b = connect(addr, &tb, b).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let mut frame = b.to_vec();
        frame.extend_from_slice(&[7, 7]);
        ws_a.send(WsMsg::Binary(frame.into())).await.unwrap();
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), ws_b.next())
            .await
            .expect("B receives within 5s")
            .unwrap()
            .unwrap();
        let data = got.into_data();
        assert_eq!(&data[..32], &a, "src prefix rewritten to the sender");
        assert_eq!(&data[32..], &[7, 7]);
    }

    /// #3656 — the header decides when both carriers hold a ticket, another
    /// scheme leaves the query form alone, and every refusal carries the
    /// challenge a new daemon reads before it would try the query form.
    #[tokio::test]
    async fn the_header_decides_and_a_refusal_says_bearer() {
        use roomler_ai_remote_control::upgrade_auth::{
            CHALLENGE, CHALLENGE_REFUSED, asks_for_query_form,
        };
        let (signer, key) = test_signer();
        let (addr, _) = serve(key).await;
        let a = pk(0xA2);
        let (good, _) = signer.mint("net1", &BASE64.encode(a)).unwrap();
        let (foreign_signer, _) = test_signer();
        let (bad, _) = foreign_signer.mint("net1", &BASE64.encode(a)).unwrap();

        assert!(
            dial(addr, Some(&bad), Some(&format!("Bearer {good}")))
                .await
                .is_ok(),
            "a good header beside a bad query: the header decides"
        );
        let refused = dial(addr, Some(&good), Some(&format!("Bearer {bad}")))
            .await
            .err();
        assert_eq!(
            refused,
            Some((401, Some(CHALLENGE_REFUSED.to_string()))),
            "a good query does not rescue a refused header"
        );
        assert!(!asks_for_query_form(401, [CHALLENGE_REFUSED]));
        assert_eq!(
            dial(addr, None, None).await.err(),
            Some((401, Some(CHALLENGE.to_string()))),
            "no ticket at all is a 401 with a challenge, not a 400"
        );
        assert_eq!(
            dial(addr, Some(&bad), None).await.err(),
            Some((401, Some(CHALLENGE_REFUSED.to_string()))),
            "a released daemon's refused query ticket"
        );
        assert!(
            dial(addr, Some(&good), Some("Basic dXNlcjpwYXNz"))
                .await
                .is_ok(),
            "a Basic header leaves the query form alone"
        );
    }

    #[tokio::test]
    async fn stats_serves_system_snapshot() {
        let (_, key) = test_signer();
        let (addr, _) = serve(key).await;
        let body = reqwest_lite(addr, "/stats").await;
        let v: serde_json::Value = serde_json::from_str(&body).expect("stats is JSON");
        // /proc-backed fields exist on Linux; on other CI hosts they parse to
        // zero — the shape is the contract either way.
        assert!(v["cpus"].as_u64().unwrap() >= 1);
        assert!(v["load1"].is_number());
        assert!(v["derp_registrations"].is_u64());
        // No coturn exporter in the test env → explicit null, not an error.
        assert!(v["coturn"].is_null());
        // #2763 — the process the counters belong to, the same on every read.
        let b = v["boot"].as_str().expect("boot");
        assert!(!b.is_empty());
        let again: serde_json::Value =
            serde_json::from_str(&reqwest_lite(addr, "/stats").await).unwrap();
        assert_eq!(again["boot"], b);
    }

    /// Tiny HTTP/1.0 GET so the test needs no client dependency.
    async fn reqwest_lite(addr: std::net::SocketAddr, path: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(format!("GET {path} HTTP/1.0\r\nHost: t\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        resp.split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn registration_pubkey_must_match_ticket() {
        let (signer, key) = test_signer();
        let (addr, registry) = serve(key).await;
        let (a, victim) = (pk(0x0A), pk(0x0B));
        // Ticket names A, but the socket tries to register VICTIM's key.
        let (ta, _) = signer.mint("net1", &BASE64.encode(a)).unwrap();
        let _ws = connect(addr, &ta, victim).await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(
            registry.is_empty(),
            "mismatched registration must never enter the registry"
        );
    }

    // ── FR-76 P3 — a relay that serves only some networks ───────────────

    const NET_A: &str = "6a54bf440b4fd609a7356f97";
    const NET_B: &str = "6a54bf440b4fd609a7356f98";

    fn mint(signer: &DerpTicketSigner, net: &str, p: DerpPubKey) -> String {
        signer.mint(net, &BASE64.encode(p)).unwrap().0
    }

    /// The HTTP status a `/derp` upgrade is refused with; `None` when it is
    /// admitted.
    async fn refusal(addr: std::net::SocketAddr, ticket: &str) -> Option<u16> {
        let url = format!("ws://{addr}/derp?ticket={ticket}");
        match tokio_tungstenite::connect_async(&url).await {
            Ok(_) => None,
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => Some(resp.status().as_u16()),
            Err(e) => panic!("{e}"),
        }
    }

    /// Unset, a relay serves every network as it always has (a shared
    /// regional PoP): tickets for two networks are both admitted and
    /// registered, and nothing is refused.
    #[tokio::test]
    async fn unset_derp_networks_serves_every_network() {
        let (signer, key) = test_signer();
        let (addr, registry, scope) = serve_state(key, None, None).await;
        let (a, b) = (pk(0x41), pk(0x42));
        let _ws_a = connect(addr, &mint(&signer, NET_A, a), a).await;
        let _ws_b = connect(addr, &mint(&signer, NET_B, b), b).await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(registry.contains_key(&(NET_A.to_string(), a)), "network A");
        assert!(registry.contains_key(&(NET_B.to_string(), b)), "network B");
        assert_eq!(scope.refused_total.load(Ordering::Relaxed), 0);
    }

    /// AC4 — a relay serving network B answers a VALID ticket for network A
    /// 403 at the upgrade, registers nothing for it, and still admits network
    /// B. A foreign key is still 401: the scope never reads a ticket whose
    /// signature failed.
    #[tokio::test]
    async fn a_relay_serving_one_network_refuses_another_before_registering() {
        let (signer, key) = test_signer();
        let (addr, registry, scope) = serve_scoped(key, &[NET_B]).await;
        let (a, b) = (pk(0x51), pk(0x52));
        assert_eq!(
            refusal(addr, &mint(&signer, NET_A, a)).await,
            Some(403),
            "network A's valid ticket"
        );
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(
            registry.is_empty(),
            "nothing is registered for a refused ticket"
        );
        assert_eq!(scope.refused_total.load(Ordering::Relaxed), 1);

        let _ws_b = connect(addr, &mint(&signer, NET_B, b), b).await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(registry.len(), 1);
        assert!(registry.contains_key(&(NET_B.to_string(), b)), "network B");

        let (foreign, _) = test_signer();
        assert_eq!(
            refusal(addr, &mint(&foreign, NET_A, a)).await,
            Some(401),
            "a foreign key"
        );
        assert_eq!(
            scope.refused_total.load(Ordering::Relaxed),
            1,
            "a 401 is not a scope refusal"
        );
    }

    /// A relay serving networks A and B admits both.
    #[tokio::test]
    async fn a_relay_serving_two_networks_admits_both() {
        let (signer, key) = test_signer();
        let (addr, registry, scope) = serve_scoped(key, &[NET_B, NET_A]).await;
        let (a, b) = (pk(0x61), pk(0x62));
        let _ws_a = connect(addr, &mint(&signer, NET_A, a), a).await;
        let _ws_b = connect(addr, &mint(&signer, NET_B, b), b).await;
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(registry.contains_key(&(NET_A.to_string(), a)), "network A");
        assert!(registry.contains_key(&(NET_B.to_string(), b)), "network B");
        assert_eq!(scope.refused_total.load(Ordering::Relaxed), 0);
        assert_eq!(scope.shown, format!("{NET_A},{NET_B}"));
    }

    /// The scope matches a network id exactly: one character short, one
    /// longer, or the same id in capitals is another network.
    #[test]
    fn the_scope_matches_a_network_id_exactly() {
        let scope = NetworkScope::new(Some(HashSet::from([NET_B.to_string()])));
        assert!(scope.serves(NET_B));
        let longer = format!("{NET_B}0");
        let capitals = NET_B.to_uppercase();
        for other in [NET_A, &NET_B[..23], &longer, &capitals, ""] {
            assert!(!scope.serves(other), "{other:?}");
        }
        let every = NetworkScope::new(None);
        for any in [NET_A, NET_B, &capitals, ""] {
            assert!(every.serves(any), "unset serves {any:?}");
        }
    }

    /// `DERP_NETWORKS`: unset is every network and a list of ids is those
    /// networks. Set but empty, or holding anything but ids, refuses to start
    /// with an error that names the variable.
    #[test]
    fn an_empty_or_malformed_derp_networks_refuses_to_start() {
        use std::env::VarError;
        assert_eq!(parse_networks(Err(VarError::NotPresent)), Ok(None));
        assert_eq!(
            parse_networks(Ok(format!(" {NET_A} ,{NET_B},{NET_A}"))),
            Ok(Some(HashSet::from([NET_A.to_string(), NET_B.to_string()])))
        );
        for bad in [
            String::new(),
            " ".into(),
            ",".into(),
            format!("{NET_A},"),
            format!("{NET_A},,{NET_B}"),
            format!("{NET_A};{NET_B}"),
            NET_A.to_uppercase(),
            NET_A[..23].to_string(),
            format!("{NET_A}0"),
            "6a54bf440b4fd609a7356fzz".into(),
        ] {
            let err = parse_networks(Ok(bad.clone())).expect_err(&bad);
            assert!(err.starts_with("DERP_NETWORKS"), "{bad:?}: {err}");
        }
        let err = parse_networks(Err(VarError::NotUnicode(Default::default()))).unwrap_err();
        assert!(err.starts_with("DERP_NETWORKS"), "{err}");
    }

    /// A refusal is counted every time and logged once per network per
    /// window, as the allowance's drops are.
    #[test]
    fn a_refusal_is_logged_once_per_network_per_window() {
        let scope = NetworkScope::new(Some(HashSet::from([NET_B.to_string()])));
        assert!(scope.refused(NET_A), "a network's first refusal is logged");
        assert!(
            !scope.refused(NET_A),
            "the next, inside the window, is counted"
        );
        assert!(
            scope.refused("6a54bf440b4fd609a7356f99"),
            "another network has its own window"
        );
        assert_eq!(scope.refused_total.load(Ordering::Relaxed), 3);
        assert_eq!(scope.shown, NET_B);
    }

    // ── FR-148 D52 — the drops `forward_frame` counts ───────────────────

    /// A relay's forwarding state without a socket: what `forward_frame`
    /// takes.
    #[derive(Default)]
    struct Forwarder {
        registry: Registry,
        bytes: NetworkBytes,
        allowance: Allowance,
        drops: ForwardDrops,
    }

    impl Forwarder {
        /// One WireGuard-shaped frame from `[1; 32]` to `dst` within `network`.
        fn send(&self, network: &str, dst: DerpPubKey) {
            let mut frame = dst.to_vec();
            frame.extend_from_slice(&[1, 0, 0, 0]);
            forward_frame(
                &self.registry,
                &self.bytes,
                &self.allowance,
                &self.drops,
                network,
                &[1u8; 32],
                &frame,
            );
        }

        /// `(miss, full)` drops so far.
        fn counts(&self) -> (u64, u64) {
            (
                self.drops.miss_total.load(Ordering::Relaxed),
                self.drops.full_total.load(Ordering::Relaxed),
            )
        }
    }

    /// FR-148 D52 — a frame for a destination with no registration in its
    /// network is dropped and counted, once per frame, and a pair's first
    /// miss books its line: an unknown key, and a registered key seen from
    /// another network, are two pairs.
    #[test]
    fn a_frame_for_an_unknown_destination_is_counted() {
        let relay = Forwarder::default();
        let (tx, _rx) = mpsc::channel(DERP_SEND_QUEUE);
        relay.registry.insert(
            (NET_A.to_string(), [2u8; 32]),
            Registered {
                tx,
                generation: None,
            },
        );
        relay.send(NET_A, [3u8; 32]);
        relay.send(NET_A, [3u8; 32]);
        relay.send(NET_B, [2u8; 32]);
        assert_eq!(relay.counts(), (3, 0));
        assert_eq!(
            relay.drops.miss_lines.at.len(),
            2,
            "one line slot per network and destination"
        );
    }

    /// FR-148 D52 — a frame its destination's full queue refuses is dropped
    /// and counted, once per frame; a delivered frame is not.
    #[test]
    fn a_frame_a_full_destination_queue_refuses_is_counted() {
        let relay = Forwarder::default();
        let (tx, _rx) = mpsc::channel(DERP_SEND_QUEUE);
        relay.registry.insert(
            (NET_A.to_string(), [2u8; 32]),
            Registered {
                tx,
                generation: None,
            },
        );
        for _ in 0..DERP_SEND_QUEUE {
            relay.send(NET_A, [2u8; 32]);
        }
        assert_eq!(
            relay.counts(),
            (0, 0),
            "a queue filled to its bound has refused nothing"
        );
        for _ in 0..3 {
            relay.send(NET_A, [2u8; 32]);
        }
        assert_eq!(relay.counts(), (0, 3));
        assert_eq!(relay.drops.full_lines.at.len(), 1);
    }

    /// FR-148 D52 — a drop line is due once per window per network and
    /// destination: the next inside the window is counted only, while
    /// another destination, or the same key in another network, has its own
    /// window.
    #[test]
    fn a_drop_line_is_due_once_per_window_per_network_and_destination() {
        let lines = DropLines::default();
        let t0 = Instant::now();
        let a1 = (NET_A.to_string(), [1u8; 32]);
        let a2 = (NET_A.to_string(), [2u8; 32]);
        let b1 = (NET_B.to_string(), [1u8; 32]);
        let soon = t0 + Duration::from_secs(1);
        assert!(
            drop_log_due(&lines, &a1, t0),
            "a pair's first drop is logged"
        );
        assert!(
            !drop_log_due(&lines, &a1, soon),
            "the next, inside the window, is not"
        );
        assert!(
            drop_log_due(&lines, &a2, soon),
            "another destination has its own window"
        );
        assert!(
            drop_log_due(&lines, &b1, soon),
            "and so does the same key in another network"
        );
        assert!(
            !drop_log_due(&lines, &a1, t0 + DROP_LOG_EVERY - Duration::from_millis(1)),
            "the window holds to its end"
        );
        assert!(
            drop_log_due(&lines, &a1, t0 + DROP_LOG_EVERY),
            "and the pair is due again once it has passed"
        );
    }

    /// FR-148 D52 — a full line book takes no new pair until a sweep frees a
    /// slot, and sweeps at most once a window.
    #[test]
    fn a_full_drop_line_book_sweeps_once_a_window() {
        let lines = DropLines::default();
        let t0 = Instant::now();
        for k in 0..DROP_LOG_KEYS {
            let mut dst = [0u8; 32];
            dst[..8].copy_from_slice(&(k as u64).to_le_bytes());
            assert!(drop_log_due(&lines, &(NET_A.to_string(), dst), t0));
        }
        let late = (NET_A.to_string(), [0xEE; 32]);
        let swept_at = t0 + Duration::from_secs(1);
        assert!(
            !drop_log_due(&lines, &late, swept_at),
            "a book full of fresh pairs has no slot"
        );
        assert!(
            !drop_log_due(&lines, &late, t0 + DROP_LOG_EVERY),
            "and is not swept again inside the window"
        );
        assert!(
            drop_log_due(&lines, &late, swept_at + DROP_LOG_EVERY),
            "a sweep a window later frees the pairs whose window passed"
        );
        assert_eq!(lines.at.len(), 1);
    }

    // ── FR-115 P4a-2 — the relay allowance on a PoP ─────────────────────

    use roomler_ai_remote_control::derp_ticket::jsonwebtoken::{
        self, Algorithm, EncodingKey, Header,
    };

    /// A signer plus the raw PKCS#8 key, to sign hand-made claims with.
    fn test_keys() -> (DerpTicketSigner, DecodingKey, EncodingKey) {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let signer = DerpTicketSigner::from_pkcs8_b64(&BASE64.encode(pkcs8.as_ref())).unwrap();
        let key = derp_ticket::decoding_key_from_public_b64(signer.public_key_b64()).unwrap();
        (signer, key, EncodingKey::from_ed_der(pkcs8.as_ref()))
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn claims(set: &[(&str, u64)], iat: u64, ttl: u64) -> AllowanceSetClaims {
        AllowanceSetClaims {
            aud: derp_ticket::ALLOWANCE_AUDIENCE.to_string(),
            iat,
            exp: iat + ttl,
            ttl,
            set: set.iter().map(|(n, r)| (n.to_string(), *r)).collect(),
        }
    }

    fn sign(enc: &EncodingKey, c: &AllowanceSetClaims) -> String {
        jsonwebtoken::encode(&Header::new(Algorithm::EdDSA), c, enc).unwrap()
    }

    /// Tiny HTTP/1.0 POST; the status code.
    async fn post_lite(addr: std::net::SocketAddr, path: &str, body: &str) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST {path} HTTP/1.0\r\nHost: t\r\nContent-Type: application/jwt\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        resp.split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0)
    }

    /// Frames `ws` receives until it has been quiet for 400 ms.
    async fn drain(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> usize {
        let mut n = 0;
        while let Ok(Some(Ok(m))) =
            tokio::time::timeout(std::time::Duration::from_millis(400), ws.next()).await
        {
            if matches!(m, WsMsg::Binary(_)) {
                n += 1;
            }
        }
        n
    }

    /// A pushed set holds a listed network's BULK frames to its rate (here
    /// the 64 KiB minimum burst, at 1 kB/s), lets every WireGuard handshake
    /// through, and leaves a network it does not name alone.
    #[tokio::test]
    async fn a_pushed_set_holds_bulk_and_passes_the_handshake() {
        let (signer, key) = test_signer();
        let (addr, _) = serve(key).await;
        let (a, b, c, d) = (pk(0x31), pk(0x32), pk(0x33), pk(0x34));
        let mint = |net: &str, p: DerpPubKey| signer.mint(net, &BASE64.encode(p)).unwrap().0;
        let mut ws_a = connect(addr, &mint("net1", a), a).await;
        let mut ws_b = connect(addr, &mint("net1", b), b).await;
        let mut ws_c = connect(addr, &mint("net2", c), c).await;
        let mut ws_d = connect(addr, &mint("net2", d), d).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let token = signer
            .sign_allowance_set(
                std::collections::BTreeMap::from([("net1".to_string(), 1_000)]),
                90,
            )
            .unwrap();
        assert_eq!(post_lite(addr, "/stats", &token).await, 204);

        // 100 WireGuard data frames of 1436 bytes = 143,600 bytes: about 45
        // fit the 65,536-byte burst.
        let bulk = |dst: DerpPubKey| {
            let mut f = dst.to_vec();
            f.extend_from_slice(&[4, 0, 0, 0]);
            f.extend_from_slice(&[0xAB; 1400]);
            f
        };
        for _ in 0..100 {
            ws_a.send(WsMsg::Binary(bulk(b).into())).await.unwrap();
        }
        let got = drain(&mut ws_b).await;
        assert!(
            (30..60).contains(&got),
            "net1 is held to its burst: {got} of 100"
        );

        // Handshakes always pass, whatever the bucket holds.
        for _ in 0..20 {
            let mut f = b.to_vec();
            f.extend_from_slice(&[1, 0, 0, 0]);
            f.extend_from_slice(&[0xCD; 144]);
            ws_a.send(WsMsg::Binary(f.into())).await.unwrap();
        }
        assert_eq!(drain(&mut ws_b).await, 20, "every handshake passes");

        // A network the set does not name is not throttled at all.
        for _ in 0..100 {
            ws_c.send(WsMsg::Binary(bulk(d).into())).await.unwrap();
        }
        assert_eq!(drain(&mut ws_d).await, 100, "net2 is untouched");
    }

    /// Only a set the API signed is held: a foreign key and a ticket are
    /// 401, a set older than the one held is 409, and `/stats` says what
    /// is held.
    #[tokio::test]
    async fn only_the_apis_newest_set_is_held() {
        let (signer, key, enc) = test_keys();
        let (addr, _) = serve(key).await;
        let now = now_secs();

        let (foreign, _, _) = test_keys();
        let set = std::collections::BTreeMap::from([("net1".to_string(), 500_000)]);
        let alien = foreign.sign_allowance_set(set, 90).unwrap();
        assert_eq!(
            post_lite(addr, "/stats", &alien).await,
            401,
            "a foreign key"
        );
        let (ticket, _) = signer.mint("net1", &BASE64.encode(pk(1))).unwrap();
        assert_eq!(
            post_lite(addr, "/stats", &ticket).await,
            401,
            "a ticket is not a set"
        );

        let newer = sign(&enc, &claims(&[("net1", 500_000)], now, 90));
        assert_eq!(post_lite(addr, "/stats", &newer).await, 204);
        let older = sign(&enc, &claims(&[], now - 10, 90));
        assert_eq!(
            post_lite(addr, "/stats", &older).await,
            409,
            "an older set never replaces a newer one"
        );

        let v: serde_json::Value =
            serde_json::from_str(&reqwest_lite(addr, "/stats").await).unwrap();
        assert_eq!(v["allowance"]["networks"], 1, "{v}");
        assert!(v["allowance"]["age_s"].is_u64(), "{v}");
    }

    /// A held set lapses `ttl` after it arrived: nothing is throttled (fail
    /// open), and the hot path is back to one load.
    #[test]
    fn a_set_lapses_after_its_ttl() {
        let a = Allowance::default();
        assert!(a.apply(claims(&[("net1", 1_000)], now_secs(), 1)));
        assert_eq!(a.rate_of("net1"), Some(1_000));
        assert_eq!(a.rate_of("net2"), None);
        std::thread::sleep(std::time::Duration::from_millis(1_100));
        assert_eq!(a.rate_of("net1"), None, "lapsed: nothing is throttled");
        assert_eq!(a.len.load(Ordering::Relaxed), 0);
        assert_eq!(a.snapshot()["networks"], 0);
        // Once the held set has lapsed, even an older one is taken.
        assert!(a.apply(claims(&[("net1", 2_000)], now_secs() - 5, 60)));
        assert_eq!(a.rate_of("net1"), Some(2_000));
    }

    // ── FR-115 P4b-2 — coturn's totals, kept for the API to pull ────────

    const TOTAL: &str = "turn/realm/coturn-us-east.example/user/1792000000:u:org-6a975e17971e2d55ddcdedb2/allocation/001000000000000042/total_traffic";

    /// Tiny HTTP/1.0 GET with an optional bearer; the status and the body.
    async fn get_lite(
        addr: std::net::SocketAddr,
        path: &str,
        bearer: Option<&str>,
    ) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let auth = bearer.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
        s.write_all(format!("GET {path} HTTP/1.0\r\nHost: t\r\n{auth}\r\n").as_bytes())
            .await
            .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        let status = resp
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let body = resp
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or_default();
        (status, body)
    }

    /// Totals are numbered in arrival order and read after a cursor, a page
    /// at a time; a cursor from another process starts from the oldest kept.
    #[test]
    fn totals_are_numbered_and_read_after_a_cursor() {
        let u = TurnUsage::new();
        let now = now_secs();
        for i in 0..5 {
            u.keep(
                TOTAL.into(),
                format!("rcvp=1, rcvb=1, sentp=1, sentb={i}"),
                now,
            );
        }
        let (all, more) = u.after(None, 0, now);
        assert_eq!(
            all.iter().map(|t| t.seq).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );
        assert!(!more);
        let (rest, _) = u.after(Some(&u.boot), 3, now);
        assert_eq!(rest.iter().map(|t| t.seq).collect::<Vec<_>>(), [4, 5]);
        let (stale, _) = u.after(Some("another-process"), 3, now);
        assert_eq!(
            stale.len(),
            5,
            "an old process's cursor reads from the oldest"
        );
        assert_eq!(u.snapshot()["kept"], 5);
        assert_eq!(u.snapshot()["last_seq"], 5);
    }

    /// Past the retention a total is gone; past a page, `more` says so.
    #[test]
    fn totals_age_out_and_page() {
        let u = TurnUsage::new();
        let now = now_secs();
        u.keep(
            TOTAL.into(),
            "sentb=1".into(),
            now - TURN_USAGE_RETENTION_SECS - 10,
        );
        for _ in 0..TURN_USAGE_PAGE + 3 {
            u.keep(TOTAL.into(), "sentb=2".into(), now);
        }
        let (page, more) = u.after(None, 0, now);
        assert_eq!(page.len(), TURN_USAGE_PAGE);
        assert!(more);
        assert_eq!(page[0].seq, 2, "the total past the retention is gone");
        let (rest, more) = u.after(Some(&u.boot), page.last().unwrap().seq, now);
        assert_eq!(rest.len(), 3);
        assert!(!more);
    }

    /// Only the API's request for THIS region reads the totals; `/stats`
    /// carries the marker the API pulls by, and a relay keeping no totals
    /// has neither.
    #[tokio::test]
    async fn only_the_apis_request_for_this_region_reads_the_totals() {
        let (signer, key) = test_signer();
        let (addr, _, usage) = serve_with(key, Some(Arc::new(TurnUsage::new()))).await;
        let usage = usage.unwrap();
        usage.keep(
            TOTAL.into(),
            "rcvp=10, rcvb=1200, sentp=12, sentb=34567".into(),
            now_secs(),
        );

        assert_eq!(
            get_lite(addr, "/stats/turn-usage", None).await.0,
            401,
            "no request"
        );
        let other = signer.sign_turn_usage_request("eu-north").unwrap();
        assert_eq!(
            get_lite(addr, "/stats/turn-usage", Some(&other)).await.0,
            401,
            "signed for another PoP"
        );
        let (foreign, _) = test_signer();
        let alien = foreign.sign_turn_usage_request("us-east").unwrap();
        assert_eq!(
            get_lite(addr, "/stats/turn-usage", Some(&alien)).await.0,
            401,
            "a foreign key"
        );
        let (ticket, _) = signer.mint("net1", &BASE64.encode(pk(1))).unwrap();
        assert_eq!(
            get_lite(addr, "/stats/turn-usage", Some(&ticket)).await.0,
            401,
            "a ticket is not a request"
        );

        let ok = signer.sign_turn_usage_request("us-east").unwrap();
        let (status, body) = get_lite(addr, "/stats/turn-usage?after=0", Some(&ok)).await;
        assert_eq!(status, 200, "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["boot"], usage.boot.as_str());
        assert_eq!(v["more"], false);
        assert_eq!(v["totals"][0]["seq"], 1);
        assert_eq!(v["totals"][0]["ch"], TOTAL);
        assert_eq!(
            v["totals"][0]["p"],
            "rcvp=10, rcvb=1200, sentp=12, sentb=34567"
        );
        let path = format!("/stats/turn-usage?boot={}&after=1", usage.boot);
        let (_, body) = get_lite(addr, &path, Some(&ok)).await;
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            v["totals"].as_array().unwrap().len(),
            0,
            "nothing after the cursor"
        );

        let v: serde_json::Value =
            serde_json::from_str(&reqwest_lite(addr, "/stats").await).unwrap();
        assert_eq!(v["turn_usage"]["kept"], 1, "{v}");
        assert_eq!(v["region"], "us-east");
        assert_eq!(
            v["boot"], v["turn_usage"]["boot"],
            "one process, one boot id: the counters and the totals restart together"
        );

        let (_, plain_key) = test_signer();
        let (plain, _) = serve(plain_key).await;
        let v: serde_json::Value =
            serde_json::from_str(&reqwest_lite(plain, "/stats").await).unwrap();
        assert!(v["turn_usage"].is_null(), "no totals kept, no marker: {v}");
        assert_eq!(get_lite(plain, "/stats/turn-usage", Some(&ok)).await.0, 404);
    }

    /// #3952 (T6) — a Redis that takes the connection and never answers fails
    /// the statistics subscription within the bound, so the loop tries again,
    /// instead of waiting in the handshake for as long as the socket lives.
    #[tokio::test]
    async fn a_statistics_subscribe_to_a_silent_listener_gives_up_within_the_bound() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Taken, never read, never answered, never closed.
        let accept = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        let usage = TurnUsage::new();
        let started = std::time::Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(10),
            subscribe_turn_usage(&format!("redis://{addr}"), &usage),
        )
        .await;
        let took = started.elapsed();
        eprintln!(
            "W18-RESULT T6 relay statistics subscribe to a silent listener: {} after {took:?}",
            match &res {
                Ok(Ok(())) => "ended",
                Ok(Err(_)) => "failed",
                Err(_) => "still waiting",
            }
        );
        accept.abort();
        assert!(
            res.is_ok(),
            "W18-RED the relay's statistics subscribe to a listener that never answers was \
             still waiting after {took:?}: nothing bounds its connect or its subscribe"
        );
        assert!(
            res.unwrap().is_err(),
            "a listener that never answers cannot have taken the subscription"
        );
        assert!(
            took <= Duration::from_secs(5),
            "it failed after {took:?}; the bound is 3 s"
        );
    }

    /// #3938 — the relay's log colour. Each test writes one event with a field
    /// through [`log_subscriber`], the log `main` installs, into a buffer and
    /// under a scoped subscriber: the test binary shares its process.
    mod colour {
        use super::super::*;

        /// What the relay's stdout would have received: under a service or a
        /// container runtime, a pipe whose bytes the host stores.
        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
            type Writer = Captured;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        /// The line [`log_subscriber`] writes, under the default filter.
        fn written(colour: bool) -> String {
            let out = Captured::default();
            let filter = tracing_subscriber::EnvFilter::new("info");
            let subscriber = log_subscriber(filter, out.clone(), colour).finish();
            roomler_log_capture::with_default(subscriber, || {
                info!(peers = 3, "a relay line with a field");
            });
            let bytes = out.0.lock().unwrap().clone();
            String::from_utf8(bytes).expect("the log is UTF-8")
        }

        /// With colour off the line holds no ESC byte, and its text is the same.
        #[test]
        fn a_log_line_without_colour_holds_no_escape_byte() {
            let line = written(false);
            assert!(
                line.contains("a relay line with a field"),
                "the event is written: {line:?}"
            );
            assert!(
                !line.contains('\x1b'),
                "no colour code when colour is off: {line:?}"
            );
            assert!(
                line.contains(" INFO "),
                "the level reads as before: {line:?}"
            );
            assert!(
                line.contains("peers=3"),
                "the field reads as before: {line:?}"
            );
        }

        /// A terminal keeps its colour: the codes are there, around the same text.
        #[test]
        fn a_log_line_with_colour_holds_escape_codes() {
            let line = written(true);
            assert!(
                line.contains("a relay line with a field"),
                "the event is written: {line:?}"
            );
            assert!(
                line.contains('\x1b'),
                "a terminal gets colour codes: {line:?}"
            );
        }

        /// The server's table, word for word (`crates/api/src/logging.rs`): colour
        /// only on a terminal, and never under a non-empty `NO_COLOR`.
        #[test]
        fn colour_only_on_a_terminal_and_never_under_no_color() {
            use std::ffi::OsStr;
            let cases: [(bool, Option<&str>, bool); 8] = [
                (true, None, true),
                (true, Some(""), true),
                (true, Some("1"), false),
                (true, Some("0"), false),
                (false, None, false),
                (false, Some(""), false),
                (false, Some("1"), false),
                (false, Some("0"), false),
            ];
            for (terminal, no_color, want) in cases {
                assert_eq!(
                    colour(terminal, no_color.map(OsStr::new)),
                    want,
                    "terminal={terminal} NO_COLOR={no_color:?}"
                );
            }
        }
    }

    // ── FR-155 P1e — the generation floors on a PoP ─────────────────────

    use roomler_ai_remote_control::derp_ticket::{FloorSetClaims, GenerationFloor};

    /// A relay for region `us-east` that keeps its floors in `file`, as
    /// `DERP_FLOORS_FILE` names it (`None`: unset), and the task serving it.
    async fn serve_floors(
        key: DecodingKey,
        file: Option<std::path::PathBuf>,
    ) -> (std::net::SocketAddr, Registry, tokio::task::JoinHandle<()>) {
        let state = RelayState::new(key, "us-east".into(), None, NetworkScope::new(None), file);
        let registry = state.registry.clone();
        let app = router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (addr, registry, served)
    }

    /// A file of its own for one cell's floors.
    fn floors_file(cell: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "derp-relay-floors-{cell}-{}-{nanos}.json",
            std::process::id()
        ))
    }

    /// A ticket for `key` in `net`, minted under `generation`.
    fn ticket_at(signer: &DerpTicketSigner, net: &str, key: DerpPubKey, generation: u32) -> String {
        signer
            .mint_at(net, &BASE64.encode(key), generation)
            .unwrap()
            .0
    }

    /// A ticket for `key` in `net` without the generation.
    fn ticket_without(signer: &DerpTicketSigner, net: &str, key: DerpPubKey) -> String {
        signer.mint(net, &BASE64.encode(key)).unwrap().0
    }

    /// Sign `floors` (network, key, generation, until) as the API does,
    /// signed at `iat`, and push them; the status.
    async fn push_floors(
        addr: std::net::SocketAddr,
        enc: &EncodingKey,
        floors: &[(&str, DerpPubKey, u32, u64)],
        iat: u64,
    ) -> u16 {
        let claims = FloorSetClaims {
            aud: derp_ticket::FLOORS_AUDIENCE.to_string(),
            iat,
            exp: iat + 90,
            ttl: 90,
            floors: floors
                .iter()
                .map(|(net, key, generation, until)| GenerationFloor {
                    net: net.to_string(),
                    pk: BASE64.encode(key),
                    generation: *generation,
                    until: *until,
                })
                .collect(),
        };
        let token = jsonwebtoken::encode(&Header::new(Algorithm::EdDSA), &claims, enc).unwrap();
        post_lite(addr, "/stats/floors", &token).await
    }

    /// Whether the upgrade of `ticket` is refused with the ticket's 401.
    async fn refused_at(addr: std::net::SocketAddr, ticket: &str) -> bool {
        matches!(dial(addr, Some(ticket), None).await, Err((401, _)))
    }

    /// Whether a frame `from` (registered as `from_key`) sends to `to_key`
    /// reaches `to` within 2 s, with the sender's key in front. Sent again
    /// every 50 ms, since a frame for a key not yet registered is dropped.
    async fn relays(from: &mut Ws, from_key: DerpPubKey, to: &mut Ws, to_key: DerpPubKey) -> bool {
        let payload = *b"fr155-p1e";
        let mut frame = to_key.to_vec();
        frame.extend_from_slice(&payload);
        let mut want = from_key.to_vec();
        want.extend_from_slice(&payload);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if from
                .send(WsMsg::Binary(frame.clone().into()))
                .await
                .is_err()
            {
                return false;
            }
            let wait = tokio::time::Instant::now() + std::time::Duration::from_millis(50);
            loop {
                let left = wait.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(left, to.next()).await {
                    Ok(Some(Ok(WsMsg::Binary(b)))) if b[..] == want[..] => return true,
                    Ok(Some(Ok(_))) => {}
                    Err(_) => break,
                    Ok(None) | Ok(Some(Err(_))) => return false,
                }
            }
        }
        false
    }

    /// Whether `ws` is closed within `wait`.
    async fn closes(ws: &mut Ws, wait: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(left, ws.next()).await {
                Err(_) => return false,
                Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(WsMsg::Close(_)))) => return true,
                Ok(Some(Ok(_))) => {}
            }
        }
    }

    /// T26 (FR-155 P1e): a ticket below the floor for its key is refused,
    /// and writes nothing: the registration in place stays and keeps
    /// relaying. A ticket at or above the floor is admitted. A ticket without
    /// the generation is admitted for a key with no floor, and refused for a
    /// key with one.
    #[tokio::test]
    async fn a_relay_refuses_a_ticket_below_its_floor() {
        let (signer, key, enc) = test_keys();
        let (addr, registry, _served) = serve_floors(key, None).await;
        let (node, peer, other) = (pk(0x31), pk(0x32), pk(0x33));
        let pushed = push_floors(
            addr,
            &enc,
            &[("net1", node, 5, now_secs() + 3600)],
            now_secs(),
        )
        .await;
        let mut peer_ws = connect(addr, &ticket_without(&signer, "net1", peer), peer).await;

        let mut at = connect(addr, &ticket_at(&signer, "net1", node, 5), node).await;
        assert!(
            relays(&mut peer_ws, peer, &mut at, node).await,
            "a ticket at its key's floor is admitted"
        );
        let held = registry.len();
        assert!(
            refused_at(addr, &ticket_at(&signer, "net1", node, 4)).await,
            "a ticket below its key's floor is refused (the floor set was answered {pushed})"
        );
        assert_eq!(pushed, 204, "a relay takes a floor set");
        assert_eq!(registry.len(), held, "a refused ticket writes nothing");
        assert!(
            relays(&mut peer_ws, peer, &mut at, node).await,
            "the registration in place stays and keeps relaying"
        );

        let mut above = connect(addr, &ticket_at(&signer, "net1", node, 6), node).await;
        assert!(
            relays(&mut peer_ws, peer, &mut above, node).await,
            "a ticket above its key's floor is admitted"
        );
        assert!(
            refused_at(addr, &ticket_without(&signer, "net1", node)).await,
            "a ticket without the generation is refused for a key with a floor"
        );
        let mut without = connect(addr, &ticket_without(&signer, "net1", other), other).await;
        assert!(
            relays(&mut peer_ws, peer, &mut without, other).await,
            "a ticket without the generation is admitted for a key with no floor"
        );
    }

    /// T27 (FR-155 P1e): a floor that arrives ends each live connection below
    /// it through the socket's own close: the registration in place, and a
    /// connection whose registration a newer one replaced. The registration
    /// at the floor stays and relays, and a new one at the floor is admitted.
    #[tokio::test]
    async fn a_relay_ends_a_registration_below_a_floor_that_arrives() {
        let (signer, key, enc) = test_keys();
        let (addr, registry, _served) = serve_floors(key, None).await;
        let (node, peer, moved) = (pk(0x41), pk(0x42), pk(0x43));
        let mut peer_ws = connect(addr, &ticket_without(&signer, "net1", peer), peer).await;

        let mut at_g = connect(addr, &ticket_at(&signer, "net1", node, 3), node).await;
        assert!(
            relays(&mut peer_ws, peer, &mut at_g, node).await,
            "the registration at G relays"
        );
        let mut replaced = connect(addr, &ticket_at(&signer, "net1", moved, 3), moved).await;
        assert!(relays(&mut peer_ws, peer, &mut replaced, moved).await);
        let mut moved_next = connect(addr, &ticket_at(&signer, "net1", moved, 4), moved).await;
        assert!(
            relays(&mut peer_ws, peer, &mut moved_next, moved).await,
            "a registration at G+1 replaces the one at G"
        );

        let until = now_secs() + 3600;
        let pushed = push_floors(
            addr,
            &enc,
            &[("net1", node, 4, until), ("net1", moved, 4, until)],
            now_secs(),
        )
        .await;
        let wait = std::time::Duration::from_secs(2);
        assert!(
            closes(&mut at_g, wait).await,
            "a registration below a floor that arrives ends (the floor set was answered {pushed})"
        );
        assert!(
            closes(&mut replaced, wait).await,
            "a connection below the floor ends, also when a newer registration replaced it"
        );
        let gone = ("net1".to_string(), node);
        for _ in 0..40 {
            if !registry.contains_key(&gone) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            !registry.contains_key(&gone),
            "the ended registration leaves the registry"
        );
        assert!(
            relays(&mut peer_ws, peer, &mut moved_next, moved).await,
            "the registration at the floor stays and keeps relaying"
        );
        let mut at_next = connect(addr, &ticket_at(&signer, "net1", node, 4), node).await;
        assert!(
            relays(&mut peer_ws, peer, &mut at_next, node).await,
            "a registration at the floor is admitted, stays and relays"
        );
    }

    /// The key of round `round`.
    fn round_key(round: u32) -> DerpPubKey {
        let mut key = [0x70; 32];
        key[..4].copy_from_slice(&round.to_be_bytes());
        key
    }

    /// A probe `peer` sends to `node`, numbered `seq`, and what `node`
    /// receives of it.
    fn probe(node: DerpPubKey, seq: u32) -> Vec<u8> {
        let mut frame = node.to_vec();
        frame.extend_from_slice(&seq.to_be_bytes());
        frame
    }

    /// The number of the probe a frame `from` relayed carries, if it is one.
    fn probe_number(frame: &[u8], from: DerpPubKey) -> Option<u32> {
        if frame.len() != 36 || frame[..32] != from {
            return None;
        }
        Some(u32::from_be_bytes(frame[32..36].try_into().unwrap()))
    }

    /// Whether `ws` receives probe `seq` from `from` within `wait`.
    async fn hears(ws: &mut Ws, from: DerpPubKey, seq: u32, wait: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(left, ws.next()).await {
                Ok(Some(Ok(WsMsg::Binary(b)))) if probe_number(&b, from) == Some(seq) => {
                    return true;
                }
                Ok(Some(Ok(_))) => {}
                _ => return false,
            }
        }
    }

    /// T28 (FR-155 P1e): while a relay holds a floor set (the API pushes one
    /// every poll while the token rotation is on), the registration of the
    /// higher generation stays. Two registrations of one key at two
    /// generations at once leave the higher one in place, 500 times: once it
    /// hears a probe, every later probe reaches it and none the lower one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_relay_keeps_the_registration_of_the_higher_generation() {
        let (signer, key, enc) = test_keys();
        let (addr, _registry, _served) = serve_floors(key, None).await;
        let pushed = push_floors(addr, &enc, &[], now_secs()).await;
        let peer = pk(0x51);
        let mut peer_ws = connect(addr, &ticket_without(&signer, "net1", peer), peer).await;
        let mut seq = 0u32;
        for round in 0..500u32 {
            let node = round_key(round);
            let low_ticket = ticket_at(&signer, "net1", node, 5);
            let high_ticket = ticket_at(&signer, "net1", node, 6);
            let (low, high) = tokio::join!(
                dial(addr, Some(&low_ticket), None),
                dial(addr, Some(&high_ticket), None)
            );
            let (mut low, mut high) = (
                low.expect("the lower upgrade"),
                high.expect("the higher upgrade"),
            );
            let registration = || WsMsg::Binary(node.to_vec().into());
            let (sent_low, sent_high) =
                tokio::join!(low.send(registration()), high.send(registration()));
            sent_low.unwrap();
            sent_high.unwrap();

            // Probe until the higher one hears: its registration is in.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            let first = loop {
                seq += 1;
                peer_ws
                    .send(WsMsg::Binary(probe(node, seq).into()))
                    .await
                    .unwrap();
                if hears(&mut high, peer, seq, std::time::Duration::from_millis(30)).await {
                    break seq;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "round {round}: two registrations at once leave the higher generation in place, \
                     but it heard no probe within 2 s (the floor set was answered {pushed})"
                );
            };
            for _ in 0..3 {
                seq += 1;
                peer_ws
                    .send(WsMsg::Binary(probe(node, seq).into()))
                    .await
                    .unwrap();
                assert!(
                    hears(&mut high, peer, seq, std::time::Duration::from_secs(1)).await,
                    "round {round}: two registrations at once leave the higher generation in place \
                     (the floor set was answered {pushed})"
                );
            }
            while let Ok(Some(Ok(m))) =
                tokio::time::timeout(std::time::Duration::from_millis(20), low.next()).await
            {
                if let WsMsg::Binary(b) = m {
                    assert!(
                        probe_number(&b, peer).is_none_or(|n| n < first),
                        "round {round}: no probe reaches the lower registration once the higher one is in"
                    );
                }
            }
        }
    }

    /// T29 (FR-155 P1e): a relay's floors only rise, and last until their
    /// tickets end. An older set with a lower floor, the same set again, and
    /// a set without the key lower no floor. A floor holds to its `until` and
    /// is dropped past it. A relay that restarts holds the floors it held,
    /// from the file `DERP_FLOORS_FILE` names, before any push reaches it.
    #[tokio::test]
    async fn a_relays_floors_only_rise_and_last_until_their_tickets_end() {
        let (signer, key, enc) = test_keys();
        let file = floors_file("rise");
        let (addr, _registry, served) = serve_floors(key.clone(), Some(file.clone())).await;
        let (node, brief, other) = (pk(0x61), pk(0x62), pk(0x63));
        let now = now_secs();
        let first = [("net1", node, 5, now + 3600), ("net1", brief, 5, now + 4)];
        let pushed = push_floors(addr, &enc, &first, now).await;
        assert!(
            refused_at(addr, &ticket_at(&signer, "net1", node, 4)).await,
            "a ticket below its key's floor is refused (the floor set was answered {pushed})"
        );
        assert_eq!(pushed, 204, "a relay takes a floor set");

        assert_eq!(
            push_floors(addr, &enc, &[("net1", node, 3, now + 7200)], now - 60).await,
            204
        );
        assert!(
            refused_at(addr, &ticket_at(&signer, "net1", node, 4)).await,
            "an older set with a lower floor lowers none"
        );
        assert_eq!(push_floors(addr, &enc, &first, now).await, 204);
        assert!(
            refused_at(addr, &ticket_at(&signer, "net1", node, 4)).await,
            "the same set again lowers none"
        );
        assert_eq!(
            push_floors(addr, &enc, &[("net1", other, 2, now + 3600)], now + 1).await,
            204
        );
        assert!(
            refused_at(addr, &ticket_at(&signer, "net1", node, 4)).await,
            "a set without the key lowers none"
        );
        assert!(
            dial(addr, Some(&ticket_at(&signer, "net1", node, 5)), None)
                .await
                .is_ok(),
            "a ticket at the floor is admitted"
        );

        assert!(
            refused_at(addr, &ticket_at(&signer, "net1", brief, 4)).await,
            "a floor holds until its until"
        );
        // Past `until` on the relay's clock: the second after it, and a beat.
        let past = std::time::UNIX_EPOCH + std::time::Duration::from_millis((now + 5) * 1000 + 200);
        if let Ok(left) = past.duration_since(std::time::SystemTime::now()) {
            tokio::time::sleep(left).await;
        }
        assert!(
            dial(addr, Some(&ticket_at(&signer, "net1", brief, 4)), None)
                .await
                .is_ok(),
            "past its until, a floor is dropped"
        );

        served.abort();
        let (restarted, _, _served) = serve_floors(key, Some(file.clone())).await;
        assert!(
            refused_at(restarted, &ticket_at(&signer, "net1", node, 4)).await,
            "a relay that restarts holds its floors before any push reaches it"
        );
        assert!(
            dial(restarted, Some(&ticket_at(&signer, "net1", node, 5)), None)
                .await
                .is_ok(),
            "and admits a ticket at the floor"
        );
        let _ = std::fs::remove_file(&file);
    }

    // ── #4600 — a socket that goes silent is ended ──────────────────────

    /// The period the cells below run the relay's keepalive at, in place of
    /// its 30 s ([`RelayState::ping_every`]).
    const PING_EVERY: Duration = Duration::from_secs(1);
    /// [`DERP_SILENT_PERIODS`] periods with no frame from the node end its
    /// socket.
    const DEADLINE: Duration =
        Duration::from_secs(PING_EVERY.as_secs() * DERP_SILENT_PERIODS as u64);
    /// What a loaded runner may add to a deadline before a cell reads the
    /// end: the timer's wake, the teardown, and the look that finds it. No
    /// cell's verdict rests on two timers closer than a second.
    const SLACK: Duration = Duration::from_secs(2);

    /// A relay for region `us-east` whose sockets run the keepalive at
    /// [`PING_EVERY`], so the receive deadline at [`DEADLINE`], set in this
    /// process as only a test sets it; and its state, to read its registry
    /// and its list of connections.
    async fn serve_keepalive(key: DecodingKey) -> (std::net::SocketAddr, RelayState) {
        let mut state = RelayState::new(key, "us-east".into(), None, NetworkScope::new(None), None);
        state.ping_every = PING_EVERY;
        let app = router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (addr, state)
    }

    /// Whether the relay holds a registration of `key` in `net1`.
    fn registered(state: &RelayState, key: DerpPubKey) -> bool {
        state.registry.contains_key(&("net1".to_string(), key))
    }

    /// How many live connections of `key` in `net1` the relay lists: FR-155
    /// P1e's list, which holds every admitted socket until it ends.
    fn connections(state: &RelayState, key: DerpPubKey) -> usize {
        let key = ("net1".to_string(), key);
        state.conns.iter().filter(|c| c.value().key == key).count()
    }

    /// Whether `holds` is true by `by`, looked at every 50 ms. The clock is
    /// read before each look, so a look that finds it false was made at the
    /// time read or later.
    async fn holds_by(by: tokio::time::Instant, mut holds: impl FnMut() -> bool) -> bool {
        loop {
            let now = tokio::time::Instant::now();
            if holds() {
                return true;
            }
            if now >= by {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// What a node's reading came to.
    struct Reading {
        ws: Ws,
        /// The relay's Pings it read. tungstenite answers each one on the
        /// read after.
        pings: usize,
        /// The socket ended while the node read it.
        ended: bool,
    }

    /// Read `ws` as a daemon reads its `/derp` socket, so that each of the
    /// relay's Pings is answered, until `stop` fires or the socket ends; then
    /// hand it back, read no more. The node sends nothing of its own.
    async fn read_until(mut ws: Ws, mut stop: tokio::sync::oneshot::Receiver<()>) -> Reading {
        let mut pings = 0;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => return Reading { ws, pings, ended: false },
                frame = ws.next() => match frame {
                    Some(Ok(WsMsg::Ping(_))) => pings += 1,
                    Some(Ok(WsMsg::Close(_))) | Some(Err(_)) | None => {
                        return Reading { ws, pings, ended: true };
                    }
                    Some(Ok(_)) => {}
                },
            }
        }
    }

    /// Send `message` every `every`, the first at once, and read nothing,
    /// until `stop` fires; then hand the socket back. `false` once one could
    /// not be written.
    async fn send_every(
        mut ws: Ws,
        message: WsMsg,
        every: Duration,
        mut stop: tokio::sync::oneshot::Receiver<()>,
    ) -> (Ws, bool) {
        let mut tick = tokio::time::interval(every);
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => return (ws, true),
                _ = tick.tick() => {
                    if ws.send(message.clone()).await.is_err() {
                        return (ws, false);
                    }
                }
            }
        }
    }

    /// A node's socket, read by a task that answers the relay's Pings.
    struct Node {
        stop: tokio::sync::oneshot::Sender<()>,
        reader: tokio::task::JoinHandle<Reading>,
    }

    impl Node {
        /// Read `ws` from now on.
        fn reading(ws: Ws) -> Self {
            let (stop, stopped) = tokio::sync::oneshot::channel();
            Self {
                stop,
                reader: tokio::spawn(read_until(ws, stopped)),
            }
        }

        /// Upgrade a socket with `ticket`, send its registration frame for
        /// `key`, and read it from then on.
        async fn register(addr: std::net::SocketAddr, ticket: &str, key: DerpPubKey) -> Self {
            Self::reading(connect(addr, ticket, key).await)
        }

        /// The node stops reading, so it answers nothing, and sends nothing,
        /// without closing: as a laptop that slept or a NAT that dropped its
        /// mapping leaves its socket. The socket comes back, read until now.
        async fn stop_reading(self) -> Reading {
            let _ = self.stop.send(());
            self.reader.await.unwrap()
        }
    }

    /// #4600 — a deployment pings every 30 s and ends a socket silent for
    /// 90 s: three periods. `main` builds its state with `RelayState::new`,
    /// and only a test sets another period; the deadline stays three of its
    /// periods.
    #[test]
    fn a_deployment_pings_every_30_s_and_ends_a_socket_silent_for_90_s() {
        let (_, key) = test_signer();
        let mut state = RelayState::new(key, "us-east".into(), None, NetworkScope::new(None), None);
        assert_eq!(
            state.keepalive(),
            (Duration::from_secs(30), Duration::from_secs(90))
        );
        state.ping_every = Duration::from_millis(400);
        assert_eq!(
            state.keepalive(),
            (Duration::from_millis(400), Duration::from_millis(1200))
        );
    }

    /// #4600 — a node that stops reading and sends nothing, without closing.
    /// While it read, it answered the relay's Pings and stayed past a
    /// deadline. Once it is silent, a peer's frames to it fill its queue, so
    /// the relay's write to it is stuck; its socket is ended within the
    /// deadline all the same, as a lost link. Its registration leaves the
    /// registry and its connection the list, the peer's next frames to its
    /// key are dropped as frames for a key with no registration, the peer's
    /// own registration stays, and the silent node's socket is closed.
    #[tokio::test]
    async fn a_node_gone_silent_is_ended_within_the_deadline_though_the_write_to_it_is_stuck() {
        let (signer, key) = test_signer();
        let (addr, state) = serve_keepalive(key).await;
        let (quiet, peer) = (pk(0xC1), pk(0xC2));
        let node = Node::register(addr, &mint(&signer, "net1", quiet), quiet).await;
        assert!(
            holds_by(tokio::time::Instant::now() + SLACK, || registered(
                &state, quiet
            ))
            .await,
            "the node's registration never landed"
        );
        // While it reads, it answers the relay's Pings: past a deadline from
        // its registration, it is registered still.
        tokio::time::sleep(DEADLINE + PING_EVERY).await;
        assert!(
            registered(&state, quiet),
            "the relay ended a node that answered its Pings"
        );
        let read = node.stop_reading().await;
        let silent_at = tokio::time::Instant::now();
        assert!(!read.ended, "the socket ended while the node still read it");
        let mut quiet_ws = read.ws;

        // A peer sends to the silent node until the node's queue refuses a
        // frame: from then on the relay's write to it is stuck, as the node
        // reads nothing.
        let mut sender = connect(addr, &mint(&signer, "net1", peer), peer).await;
        assert!(
            holds_by(tokio::time::Instant::now() + SLACK, || registered(
                &state, peer
            ))
            .await,
            "the peer's registration never landed"
        );
        let mut frame = quiet.to_vec();
        frame.resize(DERP_MAX_FRAME, 0x5A);
        let refused = || state.drops.full_total.load(Ordering::Relaxed);
        let mut sent = 0;
        while refused() == 0 && sent < 16_384 {
            sender
                .send(WsMsg::Binary(frame.clone().into()))
                .await
                .unwrap();
            sent += 1;
        }
        assert!(
            holds_by(tokio::time::Instant::now() + SLACK, || refused() > 0).await,
            "the node's queue never filled ({sent} frames sent): its write was never stuck"
        );
        assert!(
            registered(&state, quiet),
            "the node was ended {:?} after it went silent, before its write was stuck",
            silent_at.elapsed()
        );
        // The peer goes on sending to the node's key, every 250 ms, which
        // keeps the peer's own socket live too.
        let (stop_sending, stopped) = tokio::sync::oneshot::channel();
        let sending = tokio::spawn(send_every(
            sender,
            WsMsg::Binary(frame.into()),
            Duration::from_millis(250),
            stopped,
        ));

        let ended = holds_by(silent_at + DEADLINE + SLACK, || !registered(&state, quiet)).await;
        assert!(
            ended,
            "the node was registered still {:?} after it went silent, its write stuck",
            DEADLINE + SLACK
        );
        assert_eq!(
            connections(&state, quiet),
            0,
            "its connection stayed in the list"
        );
        let missed = || state.drops.miss_total.load(Ordering::Relaxed);
        assert!(
            holds_by(tokio::time::Instant::now() + SLACK, || missed() > 0).await,
            "a frame to its key was not dropped as one for a key with no registration"
        );
        assert!(
            closes(&mut quiet_ws, Duration::from_secs(10)).await,
            "the relay let the registration go and left the socket open"
        );
        let _ = stop_sending.send(());
        let (_, wrote) = sending.await.unwrap();
        assert!(wrote, "the relay ended the peer, which sent all along");
        assert!(
            registered(&state, peer),
            "the peer's registration went with the silent node's"
        );
    }

    /// #4600 — a healthy node is never ended by the deadline, though it sends
    /// no data: one that reads, so it answers the relay's Pings, and one that
    /// reads nothing and sends a Ping of its own each period, as a daemon's
    /// keepalive does. Both stay registered and listed past three deadlines,
    /// the one that reads was pinged all along, and each relays to the other
    /// after.
    #[tokio::test]
    async fn a_node_that_answers_or_pings_stays_registered_and_relays_past_three_deadlines() {
        let (signer, key) = test_signer();
        let (addr, state) = serve_keepalive(key).await;
        let (answers, pings) = (pk(0xD1), pk(0xD2));
        let answering = Node::register(addr, &mint(&signer, "net1", answers), answers).await;
        let ws = connect(addr, &mint(&signer, "net1", pings), pings).await;
        let (stop_pinging, stopped) = tokio::sync::oneshot::channel();
        let pinger = tokio::spawn(send_every(
            ws,
            WsMsg::Ping(Vec::new().into()),
            PING_EVERY,
            stopped,
        ));
        let nodes = [
            (answers, "the node that answers"),
            (pings, "the node that pings"),
        ];
        assert!(
            holds_by(tokio::time::Instant::now() + SLACK, || nodes
                .iter()
                .all(|(key, _)| registered(&state, *key)))
            .await,
            "the registrations never landed"
        );

        let start = tokio::time::Instant::now();
        while start.elapsed() < 3 * DEADLINE + PING_EVERY {
            for (key, what) in nodes {
                assert!(
                    registered(&state, key) && connections(&state, key) == 1,
                    "{what} lost its registration {:?} in",
                    start.elapsed()
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }

        let read = answering.stop_reading().await;
        let _ = stop_pinging.send(());
        let (mut pinging, wrote) = pinger.await.unwrap();
        assert!(
            !read.ended,
            "the relay ended a node that answered its Pings"
        );
        assert!(wrote, "the relay ended a node that sent its own Pings");
        assert!(
            read.pings >= 3,
            "the relay sent {} Pings in {:?}",
            read.pings,
            start.elapsed()
        );
        let mut answering = read.ws;
        assert!(
            relays(&mut answering, answers, &mut pinging, pings).await,
            "a frame from the node that answers did not reach the node that pings"
        );
        assert!(
            relays(&mut pinging, pings, &mut answering, answers).await,
            "a frame from the node that pings did not reach the node that answers"
        );
    }

    /// #4600 — each kind of frame resets the deadline on its own. Four nodes
    /// that read nothing are each sent one kind every half deadline for three
    /// deadlines: data, the node's own Ping, a Pong nobody asked for, and
    /// text. All stay registered. Once the frames stop, each is ended a
    /// deadline after its last, and not a second sooner, and its socket is
    /// closed. A Close is a frame too, and the node's own end: sent right
    /// after a frame, it ends its socket at once, two seconds ahead of a
    /// deadline.
    #[tokio::test]
    async fn each_kind_of_frame_resets_the_deadline_and_a_close_ends_the_socket_at_once() {
        let (signer, key) = test_signer();
        let (addr, state) = serve_keepalive(key).await;
        // Data to a key nobody registers: a frame from the node all the same.
        let mut data = pk(0x99).to_vec();
        data.extend_from_slice(&[7; 8]);
        let kinds = [
            ("data", WsMsg::Binary(data.into())),
            ("the node's own Ping", WsMsg::Ping(Vec::new().into())),
            ("a Pong nobody asked for", WsMsg::Pong(Vec::new().into())),
            ("text", WsMsg::Text("{}".into())),
        ];
        let keys = [pk(0xA0), pk(0xA1), pk(0xA2), pk(0xA3)];
        let closing = pk(0xAF);
        let mut nodes = Vec::new();
        for key in keys {
            nodes.push(connect(addr, &mint(&signer, "net1", key), key).await);
        }
        let mut closer = connect(addr, &mint(&signer, "net1", closing), closing).await;
        assert!(
            holds_by(tokio::time::Instant::now() + SLACK, || keys
                .iter()
                .chain([&closing])
                .all(|key| registered(&state, *key)))
            .await,
            "the registrations never landed"
        );

        let started = tokio::time::Instant::now();
        let mut last = started;
        while started.elapsed() < 3 * DEADLINE {
            // Read before the frames go: each node's last frame is later still.
            last = tokio::time::Instant::now();
            for ((_, frame), ws) in kinds.iter().zip(nodes.iter_mut()) {
                ws.send(frame.clone()).await.unwrap();
            }
            closer.send(WsMsg::Text("{}".into())).await.unwrap();
            tokio::time::sleep(DEADLINE / 2).await;
        }
        for ((what, _), key) in kinds.iter().zip(keys) {
            assert!(
                registered(&state, key),
                "a node sent {what} every half deadline was ended"
            );
        }
        // A second short of the deadline from the last frames, every node is
        // registered still.
        tokio::time::sleep_until(last + DEADLINE - Duration::from_secs(1)).await;
        for ((what, _), key) in kinds.iter().zip(keys) {
            assert!(
                registered(&state, key),
                "{what}: the node was ended {:?} after its last frame, before its deadline",
                last.elapsed()
            );
        }

        // The closer sends a frame and then its Close: the frame would hold
        // its socket a deadline more, and the Close ends it at once.
        let closed_at = tokio::time::Instant::now();
        closer.send(WsMsg::Text("{}".into())).await.unwrap();
        closer.send(WsMsg::Close(None)).await.unwrap();
        assert!(
            holds_by(closed_at + Duration::from_secs(1), || !registered(
                &state, closing
            ))
            .await,
            "a Close did not end its socket at once"
        );

        for ((what, _), key) in kinds.iter().zip(keys) {
            assert!(
                holds_by(last + DEADLINE + SLACK, || !registered(&state, key)).await,
                "{what}: the node was registered still {:?} after its last frame",
                last.elapsed()
            );
            assert_eq!(connections(&state, key), 0, "{what}: its connection");
        }
        for ((what, _), ws) in kinds.iter().zip(nodes.iter_mut()) {
            assert!(
                closes(ws, SLACK).await,
                "{what}: the registration went and the socket stayed open"
            );
        }
    }

    /// #4600 — the registration frame is awaited under the deadline armed at
    /// the upgrade. A socket that never sends it is dropped within the
    /// deadline, with nothing written to it, and nothing registered or listed
    /// for it. One that sends it a second before that deadline is admitted,
    /// and the frame resets the deadline: it is registered a second past the
    /// deadline armed at its upgrade, and ended a deadline after its
    /// registration.
    #[tokio::test]
    async fn a_socket_that_never_registers_is_dropped_and_a_late_registration_resets_the_deadline()
    {
        let (signer, key) = test_signer();
        let (addr, state) = serve_keepalive(key).await;
        let (mute, late) = (pk(0xB1), pk(0xB2));
        let mut mute_ws = dial(addr, Some(&mint(&signer, "net1", mute)), None)
            .await
            .expect("the upgrade of the socket that never registers");
        let mut late_ws = dial(addr, Some(&mint(&signer, "net1", late)), None)
            .await
            .expect("the upgrade of the socket that registers late");
        let opened = tokio::time::Instant::now();

        tokio::time::sleep_until(opened + DEADLINE - Duration::from_secs(1)).await;
        late_ws
            .send(WsMsg::Binary(late.to_vec().into()))
            .await
            .unwrap();
        let registered_at = tokio::time::Instant::now();

        let end = tokio::time::timeout_at(opened + DEADLINE + SLACK, mute_ws.next()).await;
        let took = opened.elapsed();
        let Ok(end) = end else {
            panic!(
                "the socket was open still {:?} after its upgrade",
                DEADLINE + SLACK
            );
        };
        assert!(
            matches!(end, Some(Err(_)) | None),
            "the relay wrote to a socket that never registered: {end:?}"
        );
        // The end was read at `took` or earlier: a second short of the
        // deadline is a deadline that did not hold.
        assert!(
            took >= DEADLINE - Duration::from_secs(1),
            "the socket was dropped {took:?} after its upgrade, before its deadline"
        );
        assert!(
            !registered(&state, mute) && connections(&state, mute) == 0,
            "the socket that never registered left a registration or a connection"
        );

        tokio::time::sleep_until(opened + DEADLINE + Duration::from_secs(1)).await;
        assert!(
            registered(&state, late),
            "the late registration was ended by the deadline armed at its upgrade"
        );
        assert!(
            holds_by(registered_at + DEADLINE + SLACK, || !registered(
                &state, late
            ))
            .await,
            "the late registration was registered still {:?} after it",
            DEADLINE + SLACK
        );
        assert_eq!(connections(&state, late), 0);
    }

    /// #4600 — the end of a socket whose key a newer registration took
    /// leaves that registration in place. A node registers its key on one
    /// socket, then again on a second, as a reconnect does (last writer
    /// wins), and the first goes silent without closing: it is ended within
    /// the deadline and its socket closed, and the second keeps the key's
    /// registration and relays.
    #[tokio::test]
    async fn the_end_of_a_silent_socket_leaves_a_newer_registration_of_its_key_in_place() {
        let (signer, key) = test_signer();
        let (addr, state) = serve_keepalive(key).await;
        let (node, peer) = (pk(0xE1), pk(0xE2));
        let ticket = mint(&signer, "net1", node);
        let older = Node::register(addr, &ticket, node).await;
        let mut peer_ws = connect(addr, &mint(&signer, "net1", peer), peer).await;
        assert!(
            holds_by(tokio::time::Instant::now() + SLACK, || registered(
                &state, node
            ) && registered(
                &state, peer
            ))
            .await,
            "the registrations never landed"
        );
        let mut newer_ws = connect(addr, &ticket, node).await;
        assert!(
            holds_by(tokio::time::Instant::now() + SLACK, || connections(
                &state, node
            ) == 2)
            .await,
            "the newer socket was never listed beside the older"
        );
        assert!(
            relays(&mut peer_ws, peer, &mut newer_ws, node).await,
            "the newer socket did not take the key's registration"
        );
        let (peer_node, newer) = (Node::reading(peer_ws), Node::reading(newer_ws));

        let read = older.stop_reading().await;
        let silent_at = tokio::time::Instant::now();
        assert!(
            !read.ended,
            "the older socket ended while the node still read it"
        );
        let mut older_ws = read.ws;
        assert!(
            holds_by(silent_at + DEADLINE + SLACK, || connections(&state, node)
                == 1)
            .await,
            "the older socket was open still {:?} after it went silent",
            DEADLINE + SLACK
        );
        assert!(
            closes(&mut older_ws, SLACK).await,
            "the older socket's connection is gone and its socket open"
        );
        assert!(
            registered(&state, node),
            "the older socket's end took the newer registration"
        );

        let (peer_read, newer_read) = (peer_node.stop_reading().await, newer.stop_reading().await);
        assert!(
            !peer_read.ended && !newer_read.ended,
            "the relay ended a socket that read all along"
        );
        let (mut peer_ws, mut newer_ws) = (peer_read.ws, newer_read.ws);
        assert!(
            relays(&mut peer_ws, peer, &mut newer_ws, node).await,
            "a frame to the key did not reach the newer socket after the older one's end"
        );
        assert!(
            relays(&mut newer_ws, node, &mut peer_ws, peer).await,
            "a frame from the newer socket did not reach the peer after the older one's end"
        );
    }
}
