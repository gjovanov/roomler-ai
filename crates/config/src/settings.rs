// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use config::{Config, ConfigError, Environment, File};
use serde::Deserialize;

/// The development default for `app.frontend_url`.
///
/// A constant rather than a literal because two places need to agree on it: the
/// default below, and the production startup check that warns when a deployment
/// is still running on it (FR-50 P3, `crates/api/src/main.rs`). Written twice,
/// they drift, and the drift is silent in the direction that matters — the
/// check simply stops firing and nobody learns their links are broken.
pub const DEFAULT_FRONTEND_URL: &str = "http://localhost:5000";

#[derive(Debug, Deserialize, Clone)]
pub struct Settings {
    pub app: AppSettings,
    pub database: DatabaseSettings,
    pub jwt: JwtSettings,
    pub redis: RedisSettings,
    pub s3: S3Settings,
    pub mediasoup: MediasoupSettings,
    pub turn: TurnSettings,
    pub oauth: OAuthSettings,
    pub stripe: StripeSettings,
    pub giphy: GiphySettings,
    pub email: EmailSettings,
    /// FR-58 — the newsletter From identity. `#[serde(default)]` so existing
    /// config files and env sets stay valid; unset falls back to `email.from_*`.
    #[serde(default)]
    pub newsletter: NewsletterSettings,
    pub push: PushSettings,
    pub auth: AuthSettings,
    pub rc: RcSettings,
    pub relay: RelaySettings,
    pub releases: ReleasesSettings,
    pub overlay: OverlaySettings,
    pub stats: StatsSettings,
    /// FR-102 — growth observability: the exclusion list and the taxonomy's
    /// routes (P1), the daily digest (P1d). Absent ⇒ the routes serve and the
    /// digest is OFF.
    #[serde(default)]
    pub growth: GrowthSettings,
    /// FR-20 P5 — unit costs for the metered resources. Deliberately
    /// **not** `Default`: absent means *not priced*, never zero.
    #[serde(default)]
    pub relay_costs: RelayCosts,
    /// FR-69 — per-module runtime switches. Absent ⇒ everything on, which is
    /// exactly today's server.
    #[serde(default)]
    pub modules: ModulesSettings,
    /// #1731 — the stall watchdog. Absent ⇒ on, with its defaults.
    #[serde(default)]
    pub diag: DiagSettings,
    /// FR-115 P5 — the plan's meeting-length cap. Absent ⇒ on.
    #[serde(default)]
    pub meetings: MeetingsSettings,
    /// FR-115 P4a — the relay allowance on DERP. Absent ⇒ off.
    #[serde(default)]
    pub relay_allowance: RelayAllowanceSettings,
    /// FR-129 A1 — device pairing (`/api/pair/*`). Absent ⇒ on, with its
    /// defaults.
    #[serde(default)]
    pub pairing: PairingSettings,
    /// FR-129 B1-s — what `GET /api/setup/features` advertises to the
    /// installers and the download cards. Absent ⇒ every switch off.
    #[serde(default)]
    pub setup: SetupSettings,
    /// FR-162 — how many sockets one identity holds on a pod. Absent ⇒
    /// `shadow`: sockets are counted and none is ended.
    #[serde(default)]
    pub ws: WsSettings,
}

/// FR-129 B1-s — `[setup]`, env `ROOMLER__SETUP__*`: the switches
/// `GET /api/setup/features` advertises (`crates/modules/fleet/src/setup_release.rs`,
/// `setup_features`). Each is the operator's assertion about a RELEASED
/// client, not a fact about this server, so each defaults **off** and is
/// flipped in the deploy env — later a default change — once the field run
/// that proves the client is on record. The one exception is
/// `wizard_reinstall_guard`, a kill switch for a guard, which ships on.
#[derive(Debug, Deserialize, Clone)]
pub struct SetupSettings {
    /// "The released Roomler Setup installs the full daemon on Linux, and it
    /// is field-proven" (FR-129 B1; AC11). One switch per OS (B1-s2), so
    /// Linux can go live while macOS still owes its field run. While off,
    /// the SPA's enrollment dialog and both homepages offer no wizard for a
    /// daemon on Linux, as before FR-129, and the wizard shows no Linux
    /// daemon card (AC14, key design B.6) — so the cards can be turned off
    /// without a release. Read it through [`Self::linux_daemon`], which adds
    /// the legacy key. Default **off**.
    /// Env: `ROOMLER__SETUP__WIZARD_LINUX_DAEMON`.
    #[serde(default)]
    pub wizard_linux_daemon: bool,
    /// The same for macOS. Read it through [`Self::macos_daemon`].
    /// Default **off**. Env: `ROOMLER__SETUP__WIZARD_MACOS_DAEMON`.
    #[serde(default)]
    pub wizard_macos_daemon: bool,
    /// The legacy key, from before the switch was split per OS (B1-s): Linux
    /// AND macOS. It keeps meaning that, so a deployment that set it keeps
    /// both OSes' cards: it turns both per-OS switches on, and a per-OS key
    /// set `false` beside it does not turn that OS back off (for one OS
    /// alone, unset this and set that OS's key). Default **off**.
    /// Env: `ROOMLER__SETUP__WIZARD_UNIX_DAEMON`.
    #[serde(default)]
    pub wizard_unix_daemon: bool,
    /// "The released Roomler Setup pairs — signs the person in from their
    /// browser instead of asking for a token (FR-129 A3) — and that is
    /// field-proven against this server." `pairing` on `/api/setup/features`
    /// is a fact about the SERVER (`/api/pair/*` answers; on by default); this
    /// is the claim about the DOWNLOAD, and both homepages word the install
    /// lead as "sign in from your browser" only when both are true. Without
    /// it, a server image promoted before the first `setup-v*` that carries
    /// A3 would promise a flow the wizard cannot do. Default **off**.
    /// Env: `ROOMLER__SETUP__WIZARD_PAIRING`.
    #[serde(default)]
    pub wizard_pairing: bool,
    /// FR-141 P3 — the wizard's one-row guard: on a Mac whose root daemon
    /// says it is one row already, the released wizard installs nothing and
    /// pairs nothing (`agents/roomler-setup/src/reinstall_guard.rs`). Unlike
    /// the claims above it is a kill switch for a guard, so it ships **on**,
    /// and a wizard reads anything but a JSON `false` as on. `false` gives
    /// back the wizard's install from before the guard, which over a one-row
    /// Mac leaves three rows (FR-141 P0, cell M5).
    /// Env: `ROOMLER__SETUP__WIZARD_REINSTALL_GUARD`.
    #[serde(default = "reinstall_guard_default_on")]
    pub wizard_reinstall_guard: bool,
    /// FR-141 P2 — "the released Roomler Setup makes a new Mac ONE device row
    /// (FR-43): root's daemon, supervising the person's screen worker, from
    /// one token and one approval — and that is field-proven." While it is
    /// on, the macOS daemon card with "Join the overlay network" ticked (the
    /// macOS default) installs one row on a Mac that is not enrolled yet;
    /// off, it installs the two rows of FR-129 B2, as before. An enrolled Mac
    /// keeps its layout either way. A claim like the others above: default
    /// **off**, flipped by the operator after P2's field read.
    /// Env: `ROOMLER__SETUP__WIZARD_MACOS_ONE_ROW`.
    #[serde(default)]
    pub wizard_macos_one_row: bool,
}

impl Default for SetupSettings {
    fn default() -> Self {
        Self {
            wizard_linux_daemon: false,
            wizard_macos_daemon: false,
            wizard_unix_daemon: false,
            wizard_pairing: false,
            wizard_reinstall_guard: reinstall_guard_default_on(),
            wizard_macos_one_row: false,
        }
    }
}

fn reinstall_guard_default_on() -> bool {
    true
}

impl SetupSettings {
    /// The Linux daemon cards' switch in effect (FR-129 B1-s2): its own key,
    /// or the legacy `wizard_unix_daemon`.
    pub fn linux_daemon(&self) -> bool {
        self.wizard_linux_daemon || self.wizard_unix_daemon
    }

    /// The macOS daemon cards' switch in effect: its own key, or the legacy
    /// `wizard_unix_daemon`.
    pub fn macos_daemon(&self) -> bool {
        self.wizard_macos_daemon || self.wizard_unix_daemon
    }
}

/// FR-129 A1 — `[pairing]`, env `ROOMLER__PAIRING__*`: the RFC 8628-shaped
/// device pairing an installer runs instead of asking for a pasted token
/// (`docs/fr/FR-129-guided-cross-platform-installer.md`, "The pairing API").
#[derive(Debug, Deserialize, Clone)]
pub struct PairingSettings {
    /// The kill switch. `false`: every `/api/pair/*` route answers the empty
    /// 404 an older server answers, so a client falls back to the paste
    /// step. Default **on**. Env: `ROOMLER__PAIRING__ENABLED`.
    #[serde(default = "pairing_default_on")]
    pub enabled: bool,
    /// How long a pairing lives from `start`, in seconds — the `expires_in`
    /// the installer is told, and the row's own expiry (every read compares
    /// it to the clock; the TTL sweep only tidies). Default 900 (15 min,
    /// operator decision 2, 2026-10-28). Env: `ROOMLER__PAIRING__TTL_SECS`.
    #[serde(default = "pairing_default_ttl_secs")]
    pub ttl_secs: u64,
    /// The polling interval the installer is told at `start`, in seconds; a
    /// poll sooner than the row's current interval answers `slow_down` and
    /// lengthens it by 5 s (RFC 8628 §3.5). Default 5.
    /// Env: `ROOMLER__PAIRING__POLL_INTERVAL_SECS`.
    #[serde(default = "pairing_default_poll_interval_secs")]
    pub poll_interval_secs: u64,
    /// How many pairings one client address may start per hour, on top of
    /// the global per-IP governor; past it `start` answers 429 (audited).
    /// `0` disables this ceiling. Per pod, in memory. Default 60: a
    /// corporate NAT rolling out a floor of machines must not be refused
    /// at install #21, and sixty is still a bound on the user-code space
    /// one address can fill. Env: `ROOMLER__PAIRING__START_PER_IP_PER_HOUR`.
    #[serde(default = "pairing_default_start_per_ip_per_hour")]
    pub start_per_ip_per_hour: u32,
    /// How many misses (a lookup or deny of a code that names no live
    /// pending pairing, an approval refused) one account may make per hour;
    /// past it that account's lookups, approvals and denials answer 429 for
    /// the rest of the hour (audited). `0` disables this ceiling. Per pod, in
    /// memory. Default 10. Env: `ROOMLER__PAIRING__MISSES_PER_ACCOUNT_PER_HOUR`.
    #[serde(default = "pairing_default_misses_per_account_per_hour")]
    pub misses_per_account_per_hour: u32,
}

fn pairing_default_on() -> bool {
    true
}

fn pairing_default_ttl_secs() -> u64 {
    900
}

fn pairing_default_poll_interval_secs() -> u64 {
    5
}

fn pairing_default_start_per_ip_per_hour() -> u32 {
    60
}

fn pairing_default_misses_per_account_per_hour() -> u32 {
    10
}

impl Default for PairingSettings {
    fn default() -> Self {
        Self {
            enabled: pairing_default_on(),
            ttl_secs: pairing_default_ttl_secs(),
            poll_interval_secs: pairing_default_poll_interval_secs(),
            start_per_ip_per_hour: pairing_default_start_per_ip_per_hour(),
            misses_per_account_per_hour: pairing_default_misses_per_account_per_hour(),
        }
    }
}

/// #1731 — `[diag]`, env `ROOMLER__DIAG__*`: the stall watchdog.
///
/// A `roomler2` pod went silent twice in 9 h — not one log line, `/health`
/// unanswered — until the liveness probe killed it ~105 s later, taking the
/// only evidence with it. The watchdog notices the runtime has stopped
/// making progress, writes every thread's stack and syscall to a file in
/// `stall_dump_dir`, and the NEXT process logs that file at boot. The
/// directory must outlive a container restart (an `emptyDir` in the
/// deployment) or the dump dies with the container it describes.
#[derive(Debug, Deserialize, Clone)]
pub struct DiagSettings {
    /// On or off. Unset follows `app.environment`: on in `production`, off
    /// elsewhere, because on a developer's box a debugger pause longer than the
    /// threshold would read as a stall and signal every thread.
    #[serde(default)]
    pub stall_watchdog: Option<bool>,
    /// How long the runtime's heartbeat may go unseen before it counts as a
    /// stall. Well inside the liveness budget (5 × 15 s probes + grace).
    #[serde(default = "diag_default_threshold_secs")]
    pub stall_threshold_secs: u64,
    #[serde(default = "diag_default_dump_dir")]
    pub stall_dump_dir: String,
}

fn diag_default_threshold_secs() -> u64 {
    10
}

fn diag_default_dump_dir() -> String {
    "/var/lib/roomler/diag".to_string()
}

impl Default for DiagSettings {
    fn default() -> Self {
        Self {
            stall_watchdog: None,
            stall_threshold_secs: diag_default_threshold_secs(),
            stall_dump_dir: diag_default_dump_dir(),
        }
    }
}

/// FR-115 P5 — `[meetings]`, env `ROOMLER__MEETINGS__*`. FR-127 adds the
/// levers that let a meeting grow past one mediasoup worker, each its own
/// switch, so a lever can be turned off per deployment without a release.
#[derive(Debug, Deserialize, Clone)]
pub struct MeetingsSettings {
    /// A plan's meeting-length cap: a Free meeting is warned five minutes
    /// before its sixty and ended at them. `false` lets every meeting run
    /// as long as it likes — the P5 kill switch. Default **on**.
    /// Env: `ROOMLER__MEETINGS__FREE_CAP`.
    #[serde(default = "meetings_default_on")]
    pub free_cap: bool,
    /// FR-127 P1 — receive what is visible: a client that declares
    /// `caps: ["view"]` on its `media:join` has its video consumers paused
    /// unless its `media:view` report names the producer; audio always flows.
    /// `false`: the server ignores `caps` and every `media:view`, every
    /// consumer is resumed at creation as before, and the client is told
    /// `meeting.view = false` so it stops reporting. Default **on**.
    /// Env: `ROOMLER__MEETINGS__VISIBLE_TILES`.
    #[serde(default = "meetings_default_on")]
    pub visible_tiles: bool,
    /// FR-127 P1 — Opus DTX on the client's microphone producer, announced
    /// as `meeting.audio_dtx` in `media:transport_created`: a silent
    /// participant then costs the worker about one packet every 400 ms
    /// instead of fifty a second. `false`: the client produces as before.
    /// Default **on**. Env: `ROOMLER__MEETINGS__AUDIO_DTX`.
    #[serde(default = "meetings_default_on")]
    pub audio_dtx: bool,
    /// FR-127 P1 — the most tiles one `media:view` report may name; a longer
    /// report is truncated in the order sent. A load guard (the UI's own grid
    /// maximum is 49), not a policy. Env: `ROOMLER__MEETINGS__VIEW_MAX`.
    #[serde(default = "meetings_default_view_max")]
    pub view_max: usize,
    /// The per-socket limit on `media:*` frames, a token bucket: this many
    /// frames at once. Sized from the deepest legitimate burst, a join into a
    /// full Business meeting (one `media:consume` per producer already in the
    /// call, back to back), measured in `conference_rate_tests`. `0` turns the
    /// limit off. Env: `ROOMLER__MEETINGS__MEDIA_FRAME_BURST`.
    #[serde(default = "meetings_default_media_frame_burst")]
    pub media_frame_burst: u32,
    /// The bucket's refill, in frames a second: what one socket may send for
    /// as long as it likes. `0` turns the limit off.
    /// Env: `ROOMLER__MEETINGS__MEDIA_FRAME_RATE`.
    #[serde(default = "meetings_default_media_frame_rate")]
    pub media_frame_rate: u32,
}

fn meetings_default_on() -> bool {
    true
}

fn meetings_default_view_max() -> usize {
    49
}

fn meetings_default_media_frame_burst() -> u32 {
    400
}

fn meetings_default_media_frame_rate() -> u32 {
    20
}

impl Default for MeetingsSettings {
    fn default() -> Self {
        Self {
            free_cap: meetings_default_on(),
            visible_tiles: meetings_default_on(),
            audio_dtx: meetings_default_on(),
            view_max: meetings_default_view_max(),
            media_frame_burst: meetings_default_media_frame_burst(),
            media_frame_rate: meetings_default_media_frame_rate(),
        }
    }
}

/// FR-115 P4a — `[relay_allowance]`, env `ROOMLER__RELAY_ALLOWANCE__*`: an
/// org past its plan's monthly relay allowance keeps its DERP floor, at a
/// throttled rate for bulk frames only (a WireGuard handshake and disco are
/// never held back). Default **off**: it ships dark, and is switched on
/// after the fleet measurement O3 asks for.
#[derive(Debug, Deserialize, Clone)]
pub struct RelayAllowanceSettings {
    /// The kill switch. `false`: no over-allowance set is published, and
    /// every pod drops the one it holds within a refresh period.
    /// Env: `ROOMLER__RELAY_ALLOWANCE__ENABLED`.
    #[serde(default)]
    pub enabled: bool,
    /// The throttled rate for a Free org over its allowance, in kbit/s, per
    /// network (the org's mesh). Env: `ROOMLER__RELAY_ALLOWANCE__FREE_RATE_KBPS`.
    #[serde(default = "relay_allowance_free_rate_kbps")]
    pub free_rate_kbps: u32,
    /// The same for a paid plan. Env: `ROOMLER__RELAY_ALLOWANCE__PAID_RATE_KBPS`.
    #[serde(default = "relay_allowance_paid_rate_kbps")]
    pub paid_rate_kbps: u32,
    /// FR-115 P4b — read coturn's statistics DB (`--redis-statsdb`) into
    /// `turn_bytes` per org. Off until coturn publishes there; `false` is
    /// the kill switch (no subscription). Env:
    /// `ROOMLER__RELAY_ALLOWANCE__TURN_ATTRIBUTION`.
    #[serde(default)]
    pub turn_attribution: bool,
    /// FR-115 P4c-0 — `turn_bytes` count toward the month's relay, beside
    /// `derp_bytes`, for the throttle and the org's page alike (the plan
    /// sells "DERP + TURN"). Default **off**: it ships dark and is switched
    /// on per deployment. Env: `ROOMLER__RELAY_ALLOWANCE__COUNT_TURN`.
    #[serde(default)]
    pub count_turn: bool,
    /// FR-115 P4c-1 — an over-allowance org's overlay pairs leave TURN for
    /// the DERP floor, where the throttle holds bulk and never a handshake:
    /// the server's verdict stamps them DERP, and their TURN grants are
    /// withheld. Default **off**. Env: `ROOMLER__RELAY_ALLOWANCE__TURN`.
    #[serde(default)]
    pub turn: bool,
    /// FR-115 — orgs the allowance never applies to, as comma-separated
    /// tenant ids: the operator's own orgs, whose test traffic must not
    /// throttle the operator's fleet. Unset or empty: none. An entry that is
    /// not an id is ignored. Env: `ROOMLER__RELAY_ALLOWANCE__EXEMPT_TENANTS`.
    #[serde(default)]
    pub exempt_tenants: Option<String>,
}

fn relay_allowance_free_rate_kbps() -> u32 {
    1_000
}

fn relay_allowance_paid_rate_kbps() -> u32 {
    4_000
}

impl Default for RelayAllowanceSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            free_rate_kbps: relay_allowance_free_rate_kbps(),
            paid_rate_kbps: relay_allowance_paid_rate_kbps(),
            turn_attribution: false,
            count_turn: false,
            turn: false,
            exempt_tenants: None,
        }
    }
}

/// FR-69 — the per-module runtime switches (`[modules]`, env
/// `ROOMLER__MODULES__<ID>=false`).
///
/// `false` unmounts a compiled module on a pod without a rebuild — the
/// per-module kill switch during the roll that introduces it. Each switch
/// takes effect with the PR that extracts its module (P2 onwards); until
/// then it is recorded and logged at boot, and `GET /api/capabilities`
/// reports it under `switched_off`, but the routes still serve.
#[derive(Debug, Deserialize, Clone)]
pub struct ModulesSettings {
    #[serde(default = "modules_default_on")]
    pub chat: bool,
    #[serde(default = "modules_default_on")]
    pub conference: bool,
    #[serde(default = "modules_default_on")]
    pub fleet: bool,
    #[serde(default = "modules_default_on")]
    pub remote: bool,
    #[serde(default = "modules_default_on")]
    pub network: bool,
    #[serde(default = "modules_default_on")]
    pub saas: bool,
}

fn modules_default_on() -> bool {
    true
}

impl Default for ModulesSettings {
    fn default() -> Self {
        Self {
            chat: true,
            conference: true,
            fleet: true,
            remote: true,
            network: true,
            saas: true,
        }
    }
}

impl ModulesSettings {
    /// The module ids an operator has switched off, in the composition order
    /// of `roomler_core::graph::MODULES`, so `modules = compiled − switched_off`
    /// holds.
    pub fn switched_off(&self) -> Vec<&'static str> {
        let mut off = Vec::new();
        if !self.saas {
            off.push("saas");
        }
        if !self.chat {
            off.push("chat");
        }
        if !self.conference {
            off.push("conference");
        }
        if !self.fleet {
            off.push("fleet");
        }
        if !self.remote {
            off.push("remote");
        }
        if !self.network {
            off.push("network");
        }
        off
    }
}

/// Multi-org P2b — tenant-block addressing for the overlay mesh.
///
/// Every tenant shares `100.64.0.0/10` today, with each network's host cursor
/// seeded at 1 — so tenant A's `100.64.0.7` and tenant B's `100.64.0.7` are
/// the same address on a host enrolled in both. Blocks carve each tenant a
/// disjoint slice so one daemon can carry N orgs on one interface.
///
/// FR-47 — carving is ON by default. It shipped `false` for a staged rollout
/// and then stayed off, which made isolation opt-in: measured on prod
/// 2026-08-31, two of four overlay networks were still on the shared `/10`
/// and **held overlapping addresses**, because nothing carves a network the
/// operator does not explicitly ask for. A default that has to be remembered
/// is not a default.
///
/// Flipping it affects only networks created AFTER the flip — `ensure_block`'s
/// virginity guard refuses to re-base a network that has already leased an
/// address. Migrating an existing tenant stays an explicit admin action
/// (`POST …/overlay-block/renumber`), because it has to cycle every node's WS
/// to re-bind their addresses.
///
/// `blocks_enabled=false` remains the kill switch, and is still exactly the
/// pre-P2b behaviour.
#[derive(Debug, Clone, Deserialize)]
pub struct OverlaySettings {
    /// Carve a fresh block for every NEWLY created tenant overlay network.
    /// Env: `ROOMLER__OVERLAY__BLOCKS_ENABLED`.
    pub blocks_enabled: bool,
    /// Prefix of a carved block, `/16` … `/22`. `/22` = 1022 devices per
    /// tenant and 4 032 tenants inside the `/10`.
    /// Env: `ROOMLER__OVERLAY__BLOCK_PREFIX`.
    pub block_prefix: u8,
    /// Minimum agent/tunnel-client version allowed on a renumbered tenant.
    /// Below this the boot reconciler purges the node's OWN on-link route at
    /// daemon start (it kept only the literal `100.64.0.0/…`), which
    /// blackholes the mesh for that host — so a migration refuses to run over
    /// a fleet that hasn't caught up. `--force` on the endpoint overrides.
    /// Env: `ROOMLER__OVERLAY__BLOCK_VERSION_FLOOR`.
    pub block_version_floor: String,
    /// FR-47 P5c — let a network hold MORE THAN ONE block, so an org that
    /// fills its first one is given another instead of being refused. The
    /// ordinal space is the blocks concatenated in allocation order, so
    /// growth costs no device its address.
    ///
    /// Default OFF, and off is exactly today's behaviour: `allocate_host`
    /// refuses at the single block's ceiling.
    ///
    /// ⚠️ Turning this on is a **one-way door for the schema**. The registry's
    /// partial-unique index on `overlay_blocks.network_id` IS the
    /// one-block-per-network invariant, so it has to be dropped before a
    /// second block can be inserted — and once a network holds two, putting
    /// the index back would fail. The drop happens at startup and only when
    /// this flag is on, so a deployment that never enables it keeps the guard.
    ///
    /// Env: `ROOMLER__OVERLAY__MULTI_BLOCK_ENABLED`.
    pub multi_block_enabled: bool,
}

impl Default for OverlaySettings {
    fn default() -> Self {
        Self {
            blocks_enabled: true,
            block_prefix: 22,
            // rc.301 shipped the P2a forward-compat set (prefix-aware
            // keep-set, bounded IPAM, remove-before-upsert deltas, gated DNS).
            block_version_floor: "0.3.0-rc.301".to_string(),
            multi_block_enabled: false,
        }
    }
}

/// Multi-region relay PoPs (regional coturn + DERP). Regions are fleet
/// infrastructure — like `turn.worker_urls` they live in operator config, not
/// the DB. `regions` is a JSON array of region specs (see
/// `remote_control::turn_creds::RelayRegionSpec`):
/// `[{"id":"us-east","turn_url":"turn:coturn-us-east.roomler.ai:3478",
///    "derp_url":"wss://derp-us-east.roomler.ai/derp",
///    "caps":{"tls_443_tcp":false}}, …]`
/// With `regions_enabled=false` (default) every issuance path uses the
/// legacy `turn.*` single-region config — provably unchanged behaviour.
#[derive(Debug, Clone, Deserialize)]
pub struct RelaySettings {
    /// Master gate for region-aware TURN/DERP issuance.
    /// Env: `ROOMLER__RELAY__REGIONS_ENABLED`.
    pub regions_enabled: bool,
    /// JSON array of relay region specs. Env: `ROOMLER__RELAY__REGIONS`.
    pub regions: Option<String>,
    /// Ed25519 private key (base64 PKCS#8 DER) minting regional-DERP
    /// admission tickets; PoP relays hold only the derived PUBLIC key.
    /// Generate: `openssl genpkey -algorithm ed25519 -outform DER | base64 -w0`.
    /// Env: `ROOMLER__RELAY__DERP_TICKET_PRIVATE_KEY`.
    pub derp_ticket_private_key: Option<String>,
    /// PoP `/stats` poll cadence in seconds; 0 disables the poller (regions
    /// then never mark busy). Env: `ROOMLER__RELAY__STATS_POLL_SECS`.
    pub stats_poll_secs: u64,
    /// Busy when a PoP's `load5 / cpus` exceeds this.
    /// Env: `ROOMLER__RELAY__BUSY_LOAD`.
    pub busy_load: f64,
    /// Busy when a PoP's sustained egress exceeds this many Mbps (sized for
    /// the 500 Mbps-capped OVH PoPs). Env: `ROOMLER__RELAY__BUSY_TX_MBPS`.
    pub busy_tx_mbps: f64,
}

impl Default for RelaySettings {
    fn default() -> Self {
        Self {
            regions_enabled: false,
            regions: None,
            derp_ticket_private_key: None,
            stats_poll_secs: 30,
            busy_load: 1.5,
            busy_tx_mbps: 400.0,
        }
    }
}

/// Observability / analytics (stats collectors, rollups, platform admin).
///
/// Collectors are additive writers (relay-PoP samples, per-agent heartbeat
/// buckets, presence transition events, call sessions) into `stats_*`
/// collections with deterministic `_id`s — every writer is an idempotent
/// upsert, which is what makes the 2-pod deployment safe without leases.
/// `enabled=false` is a kill switch that stops all stats writes and the
/// rollup task; read endpoints then serve `{enabled:false}`.
#[derive(Debug, Clone, Deserialize)]
pub struct StatsSettings {
    /// Master gate for stats collection + rollups.
    /// Env: `ROOMLER__STATS__ENABLED`.
    pub enabled: bool,
    /// Comma-separated **user ObjectIds** (24-hex) granted the platform
    /// observability dashboards. Deliberately ids, not emails: OAuth
    /// linking matches accounts by bare email, so an email allowlist
    /// would turn a provider-asserted address into platform-root.
    /// Env: `ROOMLER__STATS__PLATFORM_ADMINS`.
    pub platform_admins: Option<String>,
    /// Path to a MaxMind-format country database (DB-IP / GeoLite2) for
    /// the platform user analytics. Unset or empty ⇒ every session records
    /// `unknown` — an honest gap, never a guessed country. Nothing is
    /// vendored into the repo; the server IMAGE sets this to the DB-IP
    /// "IP to Country Lite" database it carries (CC BY 4.0, #1896,
    /// `files/geoip/README.md`), and an env value overrides it, or turns it
    /// off when empty. Env: `ROOMLER__STATS__GEOIP_MMDB`.
    pub geoip_mmdb: Option<String>,
}

impl Default for StatsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            platform_admins: None,
            geoip_mmdb: None,
        }
    }
}

/// FR-102 — `[growth]`, env `ROOMLER__GROWTH__*`: the growth-observability
/// surface under `/api/admin/growth/*` (platform admins only, like
/// `/admin/stats`), and the daily digest job (`docs/growth-observability.md`).
#[derive(Debug, Deserialize, Clone)]
pub struct GrowthSettings {
    /// Gate for the `/api/admin/growth/*` routes. Default **on**: it gates
    /// only platform-admin views and a read is cheap. `false` answers 404
    /// on every one of them — the P2 kill switch.
    /// Env: `ROOMLER__GROWTH__ENABLED`.
    #[serde(default = "growth_default_on")]
    pub enabled: bool,
    /// The daily digest job (P1d). Default **off**, so a self-hosted server
    /// never starts mailing its admins a report they did not ask for; the
    /// hosted configuration turns it on. Env: `ROOMLER__GROWTH__DIGEST_ENABLED`.
    #[serde(default)]
    pub digest_enabled: bool,
    /// The UTC hour (0–23) after which the PREVIOUS UTC day's digest is
    /// computed and sent. 6 by default: purestat closes a session 30 min
    /// after its last event, so by 06:00 the day is complete on both planes.
    /// A value past 23 reads as 6. Env: `ROOMLER__GROWTH__DIGEST_HOUR_UTC`.
    #[serde(default = "growth_default_digest_hour")]
    pub digest_hour_utc: u8,
    /// Comma-separated recipient addresses. Empty — the default — mails the
    /// platform admins at their proven `users.email`.
    /// Env: `ROOMLER__GROWTH__DIGEST_TO`.
    ///
    /// ⚠️ `String`, not `Vec<String>`, for the reason on
    /// [`JwtSettings::previous_secrets`]: an env var cannot become a sequence.
    #[serde(default)]
    pub digest_to: String,
    /// purestat's base URL, for the web sections of the digest (the v1 query
    /// at `{purestat_url}/api/v1/query`). Env: `ROOMLER__GROWTH__PURESTAT_URL`.
    #[serde(default = "growth_default_purestat_url")]
    pub purestat_url: String,
    /// A purestat API key scoped to the site (`X-API-Key`). Empty — the
    /// default — leaves the website, blog and campaign sections "not
    /// measured", never 0. Never logged. Env: `ROOMLER__GROWTH__PURESTAT_API_KEY`.
    #[serde(default)]
    pub purestat_api_key: String,
    /// P3 — count installer, latest-release and install-script fetches by
    /// client class into `growth_daily` (`docs/growth-observability.md`, the
    /// install trace). Default **on**: the counters are this server's own
    /// (a self-hosted server keeps them and sends them nowhere), carry no
    /// User-Agent and no IP, and never count the updater. `false` is the
    /// kill switch. Env: `ROOMLER__GROWTH__INSTALL_COUNTERS`.
    #[serde(default = "growth_default_on")]
    pub install_counters: bool,
    /// P3c — the operator's internal source networks: comma-separated CIDRs
    /// (`203.0.113.0/24, 2001:db8::/32`) or bare addresses. A counted fetch
    /// whose client address — derived exactly as the per-IP limiter derives
    /// it — falls inside is counted under the client class `internal`
    /// instead of its own, so the lab's and the operator's own installs stop
    /// inflating the install section, and the digest says how many were left
    /// out. The address is compared in memory and dropped; nothing stores
    /// it. Empty — the default — changes nothing, and the digest's internal
    /// count reads "not measured". An entry that does not parse is warned
    /// about once at boot and skipped. Env: `ROOMLER__GROWTH__INTERNAL_NETWORKS`.
    ///
    /// ⚠️ `String`, not `Vec<String>`, for `digest_to`'s reason.
    #[serde(default)]
    pub internal_networks: String,
    /// P3b — accept the setup wizard's opt-in diagnostics at
    /// `POST /api/setup/diagnostics` (`docs/growth-observability.md`, the
    /// install trace). Default **on**, for `install_counters`'s reason: the
    /// rows are this server's own — a self-hosted server receives its own
    /// wizards' and sends them nowhere — they exist only when the person
    /// ticked the box in the wizard, and they carry a random run id and
    /// codes, never an address, a User-Agent, a name or a path. The three
    /// jobs that default OFF (`digest_enabled`, `weekly_enabled`, `alerts`)
    /// are off because they MAIL people; this writes a row the admin asked
    /// the wizard to send. `false` is the kill switch: the route answers
    /// the empty 404 of a path that does not exist, and the wizard treats
    /// that like any other failure — silently. Env:
    /// `ROOMLER__GROWTH__SETUP_DIAGNOSTICS`.
    #[serde(default = "growth_default_on")]
    pub setup_diagnostics: bool,
    /// P10 — the weekly roll-up job: once the clock passes Monday
    /// `digest_hour_utc`, the past ISO week (Mon–Sun, UTC) is computed,
    /// stored in `growth_weekly` and mailed once to the digest's recipients.
    /// Default **off**, for the digest's reason. Env:
    /// `ROOMLER__GROWTH__WEEKLY_ENABLED`.
    #[serde(default)]
    pub weekly_enabled: bool,
    /// P9b — the post-session rating (spec §3f, D10): after a remote session
    /// of 30 s or more the viewer offers a thumbs up or down with optional
    /// reason chips, at most once a day per person, dismissible, never
    /// blocking. Stored in `session_feedback` on THIS server and sent
    /// nowhere (a self-hosted server keeps its own). Default **on**, for
    /// `install_counters`'s reason: no mail, no outside party, and a person
    /// chooses to answer. `false` is the kill switch: the viewer never
    /// offers the prompt (`/api/capabilities` says so) and the route answers
    /// the empty 404 of a path that does not exist. Env:
    /// `ROOMLER__GROWTH__FEEDBACK`.
    #[serde(default = "growth_default_on")]
    pub feedback: bool,
    /// P10 — the alert rules (`docs/growth-observability.md`, alerts): an
    /// hourly host job that opens a `growth_alerts` row when a rule fires,
    /// mails the digest's recipients at most once per rule per day, and
    /// clears the row when the condition goes away. Default **off**: the
    /// rules read this server's own numbers, but a self-hosted server never
    /// starts mailing its admins unasked. Env: `ROOMLER__GROWTH__ALERTS`.
    #[serde(default)]
    pub alerts: bool,
    /// P7 — the GitHub repository (`owner/name`) whose public counters the
    /// `saas` puller reads once a day: stars, forks, watchers and every
    /// release asset's download count, stored as cumulative snapshots and
    /// differenced into daily deltas. They need no credential (a handful of
    /// the 60 unauthenticated requests an hour). Empty switches the puller
    /// off. `saas` is hosted-only, so no self-hosted server ever asks.
    /// Env: `ROOMLER__GROWTH__GITHUB_REPO`.
    #[serde(default = "growth_default_github_repo")]
    pub github_repo: String,
    /// P7 — GitHub's REST API base. Only a test changes it.
    /// Env: `ROOMLER__GROWTH__GITHUB_API_URL`.
    #[serde(default = "growth_default_github_api_url")]
    pub github_api_url: String,
    /// P7 — an optional read-only token for the repository's traffic
    /// (views, clones and referrers; GitHub keeps 14 days of it, so it is
    /// pulled daily). A fine-grained token scoped to this one repository
    /// with the "Administration: read" permission is enough. Empty — the
    /// default — leaves traffic "not measured"; the public counters never
    /// need it. Never logged. Env: `ROOMLER__GROWTH__GITHUB_TOKEN`.
    #[serde(default)]
    pub github_token: String,
    /// P7 — the Search Console property the `saas` puller reads, as Search
    /// Console names it (`sc-domain:roomler.ai`, or a URL-prefix property's
    /// `https://…/`). Env: `ROOMLER__GROWTH__SEARCH_CONSOLE_SITE`.
    #[serde(default = "growth_default_search_console_site")]
    pub search_console_site: String,
    /// P7 — a service account's JSON key (the file Google Cloud hands out),
    /// whose `client_email` is a user of the property. Empty — the default
    /// — pulls nothing and leaves every search cell "not measured". Never
    /// logged, never echoed in an error. Env:
    /// `ROOMLER__GROWTH__SEARCH_CONSOLE_KEY`.
    #[serde(default)]
    pub search_console_key: String,
    /// P7 — the Search Console API base. Only a test changes it.
    /// Env: `ROOMLER__GROWTH__SEARCH_CONSOLE_API_URL`.
    #[serde(default = "growth_default_search_console_api_url")]
    pub search_console_api_url: String,
    /// P7 — the site as verified in Bing Webmaster Tools (`https://…/`).
    /// Env: `ROOMLER__GROWTH__BING_SITE_URL`.
    #[serde(default = "growth_default_bing_site_url")]
    pub bing_site_url: String,
    /// P7 — a Bing Webmaster API key. Empty — the default — pulls nothing
    /// and leaves the Bing cells "not measured". Never logged.
    /// Env: `ROOMLER__GROWTH__BING_API_KEY`.
    #[serde(default)]
    pub bing_api_key: String,
    /// P7 — the Bing Webmaster JSON API base. Only a test changes it.
    /// Env: `ROOMLER__GROWTH__BING_API_URL`.
    #[serde(default = "growth_default_bing_api_url")]
    pub bing_api_url: String,
    /// P7 — the blog's Atom feed, the list of posts the Content table and
    /// URL Inspection read. Empty — the default — is
    /// `{app.frontend_url}/blog/feed.xml`. Env: `ROOMLER__GROWTH__BLOG_FEED_URL`.
    #[serde(default)]
    pub blog_feed_url: String,
}

fn growth_default_on() -> bool {
    true
}

fn growth_default_search_console_site() -> String {
    "sc-domain:roomler.ai".to_string()
}

fn growth_default_search_console_api_url() -> String {
    "https://searchconsole.googleapis.com".to_string()
}

fn growth_default_bing_site_url() -> String {
    "https://roomler.ai/".to_string()
}

fn growth_default_bing_api_url() -> String {
    "https://ssl.bing.com/webmaster/api.svc/json".to_string()
}

fn growth_default_github_repo() -> String {
    "gjovanov/roomler-ai".to_string()
}

fn growth_default_github_api_url() -> String {
    "https://api.github.com".to_string()
}

fn growth_default_digest_hour() -> u8 {
    6
}

fn growth_default_purestat_url() -> String {
    "https://purestat.ai".to_string()
}

impl Default for GrowthSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            digest_enabled: false,
            digest_hour_utc: growth_default_digest_hour(),
            digest_to: String::new(),
            purestat_url: growth_default_purestat_url(),
            purestat_api_key: String::new(),
            install_counters: true,
            internal_networks: String::new(),
            setup_diagnostics: true,
            weekly_enabled: false,
            alerts: false,
            feedback: true,
            github_repo: growth_default_github_repo(),
            github_api_url: growth_default_github_api_url(),
            github_token: String::new(),
            search_console_site: growth_default_search_console_site(),
            search_console_key: String::new(),
            search_console_api_url: growth_default_search_console_api_url(),
            bing_site_url: growth_default_bing_site_url(),
            bing_api_key: String::new(),
            bing_api_url: growth_default_bing_api_url(),
            blog_feed_url: String::new(),
        }
    }
}

impl GrowthSettings {
    /// `digest_to` as a list: split on commas, trimmed, empties dropped.
    pub fn digest_recipients(&self) -> Vec<String> {
        self.digest_to
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// `digest_hour_utc` clamped to a real hour — a misconfigured 25 must
    /// not become "never".
    pub fn digest_hour(&self) -> u8 {
        if self.digest_hour_utc <= 23 {
            self.digest_hour_utc
        } else {
            growth_default_digest_hour()
        }
    }

    /// Whether the web sections can be measured at all.
    pub fn purestat_configured(&self) -> bool {
        !self.purestat_api_key.trim().is_empty()
    }

    /// P7 — the repository the GitHub puller reads, when it is a plausible
    /// `owner/name` (one slash, both halves non-empty, GitHub's characters
    /// only); `None` switches the puller off rather than asking GitHub for
    /// a path a typo built.
    pub fn github_repo(&self) -> Option<&str> {
        let repo = self.github_repo.trim();
        let (owner, name) = repo.split_once('/')?;
        let ok = |s: &str| {
            !s.is_empty()
                && s.len() <= 100
                && !s.chars().all(|c| c == '.')
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        (ok(owner) && ok(name)).then_some(repo)
    }

    /// P7 — whether repository traffic can be read at all.
    pub fn github_traffic_configured(&self) -> bool {
        !self.github_token.trim().is_empty()
    }

    /// P7 — whether a Search Console key is set (whether it PARSES is the
    /// puller's to say, once, at boot).
    pub fn search_console_configured(&self) -> bool {
        !self.search_console_key.trim().is_empty() && !self.search_console_site.trim().is_empty()
    }

    /// P7 — whether a Bing Webmaster key is set.
    pub fn bing_configured(&self) -> bool {
        !self.bing_api_key.trim().is_empty() && !self.bing_site_url.trim().is_empty()
    }
}

/// GitHub-releases proxy cache (`routes::releases`, consumed by the
/// `/api/{agent,tunnel,setup}/latest-release` + installer handlers).
///
/// The cache is per-pod and in-process, so with N pods a freshly published
/// release stays invisible for up to one TTL on each of them independently.
/// `refresh_token` gates `POST /api/releases/refresh`, which the release
/// workflows call right after publishing to bust every pod's copy at once;
/// `cache_ttl_secs` is the backstop that heals a missed refresh.
#[derive(Debug, Clone, Deserialize)]
pub struct ReleasesSettings {
    /// Shared secret for `POST /api/releases/refresh` (`Authorization:
    /// Bearer <token>`). **Unset ⇒ the endpoint is disabled (503)** — there
    /// is deliberately no permissive default, since an open refresh endpoint
    /// would let anyone burn GitHub's 60-req/h unauthenticated quota.
    /// Env: `ROOMLER__RELEASES__REFRESH_TOKEN`.
    pub refresh_token: Option<String>,
    /// TTL of the cached releases list. 15 min: one consolidated cache means
    /// N pods × 4 fetches/h, comfortably under GitHub's 60/h unauthenticated
    /// cap, while bounding worst-case staleness when the refresh call never
    /// lands. Env: `ROOMLER__RELEASES__CACHE_TTL_SECS`.
    pub cache_ttl_secs: u64,
}

impl Default for ReleasesSettings {
    fn default() -> Self {
        Self {
            refresh_token: None,
            cache_ttl_secs: 900,
        }
    }
}

/// Remote-control WS liveness (Phase A-1). Settings (not consts) so the
/// two-pod integration tests can run 2-3 s deadlines instead of 90 s
/// waits. Env: `ROOMLER__RC__WS_RX_DEADLINE_SECS` etc.
#[derive(Debug, Clone, Deserialize)]
pub struct RcSettings {
    /// Reap an agent WS after this many seconds without ANY inbound frame
    /// (the agent pings every 25 s and heartbeats every 30 s, so a healthy
    /// leg is never silent this long). A tunnel client's socket has its own
    /// deadline, below.
    pub ws_rx_deadline_secs: u64,
    /// How often the read loop checks the deadline.
    pub ws_liveness_tick_secs: u64,
    /// #4571 — a test's period for the server's keepalive Ping on a tunnel
    /// client's socket, which then ends after three periods with no frame
    /// from the client. `None` everywhere else: a deployment runs the
    /// network module's own 30 s, so 90 s (`TUNNEL_PING_EVERY`,
    /// `crates/modules/network/src/tunnel.rs`), and `serde(skip)` keeps this
    /// out of the environment and every config file, so no deployment can
    /// set it. The two-pod integration tests set it short.
    #[serde(skip)]
    pub tunnel_ping_every: Option<std::time::Duration>,
    /// P4 — per-tenant coalescing window for `device:presence` fan-out.
    /// A pod roll reconnects a whole fleet within seconds; batching turns
    /// that into one WS event per tenant instead of one per agent.
    /// Env: `ROOMLER__RC__PRESENCE_BATCH_MS`.
    pub presence_batch_ms: u64,
    /// P4 — interval of the cluster-singleton presence staleness sweep
    /// (stale/offline transitions have no socket-teardown moment to hook).
    /// Env: `ROOMLER__RC__PRESENCE_SWEEP_SECS`.
    pub presence_sweep_secs: u64,
    /// PR-1 rehome — direction guard band. On a cross-pod rc/tunnel miss
    /// the agent is judged PARKED (and nudged) only when the requesting
    /// conn is at least this much newer than the agent's presence record;
    /// anything closer is ambiguous (an LB map flip between two dials)
    /// and resolves to the free move: the controller re-dials. Ambiguity
    /// self-heals toward nudging — the record's since_ms is frozen while
    /// every controller retry re-establishes the conn, so the delta grows.
    /// Env: `ROOMLER__RC__REHOME_DIRECTION_GUARD_MS`.
    pub rehome_direction_guard_ms: i64,
    /// PR-1 rehome — owner-side pacing: minimum seconds between agent-WS
    /// nudge cycles per agent. A cycle tears the agent's rc/tunnel/overlay
    /// planes for seconds, so it must never flap.
    /// Env: `ROOMLER__RC__NUDGE_COOLDOWN_SECS`.
    pub nudge_cooldown_secs: u64,
    /// PR-1 rehome — nudge attempts inside the reset window before the
    /// agent is declared stuck (split evidence) and further nudges pause.
    /// Env: `ROOMLER__RC__NUDGE_MAX_ATTEMPTS`.
    pub nudge_max_attempts: u32,
    /// PR-1 rehome — quiet period after which the attempt counter resets.
    /// Env: `ROOMLER__RC__NUDGE_ATTEMPTS_RESET_SECS`.
    pub nudge_attempts_reset_secs: u64,
    /// PR-1 rehome — requester-side throttle: minimum ms between
    /// `rc.agent_nudge` RPCs per agent from this pod (a click storm sent
    /// 11 RPCs in 15 s at one refusing owner in the 2026-08-04 incident).
    /// Env: `ROOMLER__RC__NUDGE_REQUESTER_THROTTLE_MS`.
    pub nudge_requester_throttle_ms: u64,
    /// R3 — grace before a tunnel session is terminated when its TARGET
    /// agent's control WS drops. `0` (default) = terminate immediately
    /// (pre-R3 behaviour). `>0` = wait this many seconds, then terminate
    /// ONLY if the agent is still offline everywhere (same-pod hub +
    /// cross-pod Redis presence) — pairs with the agent's
    /// `tunnel_peers_survive_reattach` so an established QUIC/derp session
    /// rides out a corp-VPN control-WS blip instead of being re-opened.
    /// Env: `ROOMLER__RC__TUNNEL_GRACE_SECS`.
    pub tunnel_grace_secs: u64,
    /// FR-51 — master switch for the ephemeral-node reaper. Default **false**:
    /// zero queries, zero deletes, byte-for-byte pre-FR-51 behaviour. Flipping
    /// it on only ever affects rows that were enrolled `ephemeral: true` —
    /// every pre-FR-51 row deserialises permanent and the reap predicate
    /// cannot match it. Env: `ROOMLER__RC__EPHEMERAL_REAPER_ENABLED`.
    pub ephemeral_reaper_enabled: bool,
    /// FR-51 — reap cycle interval. Like the presence sweep, the cycle is a
    /// cluster singleton (DB-name-scoped Redis NX claim), so this is the
    /// deployment's cadence, not a per-pod one.
    /// Env: `ROOMLER__RC__EPHEMERAL_REAP_INTERVAL_SECS`.
    pub ephemeral_reap_interval_secs: u64,
    /// FR-51 — inactivity deadline for an ephemeral device whose enrollment
    /// key set no per-device override. 900 s (15 min): long enough that a
    /// network blip or a pod roll is not a deleted device, short enough that
    /// a finished CI runner does not linger as quota. The reaper clamps every
    /// effective TTL (this one included) to a 60 s floor at read time.
    /// Env: `ROOMLER__RC__EPHEMERAL_DEFAULT_TTL_SECS`.
    pub ephemeral_default_ttl_secs: u64,
    /// FR-94 — route Fleet RPC through a Windows device's SYSTEM service
    /// (the doorbell → claim → result path) when the device advertises
    /// `exec-system`. Default **true**: only a device that was anchored by an
    /// administrator ever advertises that word, so this changes nothing for
    /// any other device. `false` is the server's kill switch. Every command
    /// then takes the worker path as before FR-94, and the org setting
    /// `exec_require_system` refuses Windows commands instead of running
    /// them as the worker. Env: `ROOMLER__RC__EXEC_VIA_SERVICE`.
    #[serde(default = "default_true")]
    pub exec_via_service: bool,
    /// FR-105 — route roomler SSH grants through a Windows device's SYSTEM
    /// service (port 2223, the service's host key, the claim) when the device
    /// advertises `ssh-system` and its service published an endpoint under its
    /// current anchor. Default **true**: nothing advertises that word unless
    /// an administrator raised the anchor's `ssh` ceiling on the device, so
    /// this changes nothing for any other device. `false` is the server's kill
    /// switch: every grant goes to the worker as before FR-105.
    /// Env: `ROOMLER__RC__SSH_VIA_SERVICE`.
    #[serde(default = "default_true")]
    pub ssh_via_service: bool,
    /// FR-103 — serve `POST /api/agent/self/renew` and
    /// `POST /api/tunnel-client/renew`. Default **true**. `false` is the
    /// kill switch: both answer 404, and a device keeps the token it has,
    /// exactly as before FR-103. Env: `ROOMLER__RC__TOKEN_RENEWAL`.
    #[serde(default = "default_true")]
    pub token_renewal: bool,
    /// FR-103 — refuse an agent or tunnel-client token whose `gen` claim is
    /// not the row's `token_gen`, i.e. one minted before the device was
    /// removed. Default **true**. Every row never removed is at 0, as is every
    /// pre-FR-103 token, so this refuses nothing else. `false` is the kill
    /// switch if it ever does. Env: `ROOMLER__RC__TOKEN_GENERATION_CHECK`.
    #[serde(default = "default_true")]
    pub token_generation_check: bool,
    /// FR-155 — the token rotation, on by default since P1f. A device trades
    /// its agent token for one of the next generation at
    /// `POST /api/agent/self/rotate`, and its control socket, its relay and
    /// its relay tickets admit only the generation its row holds. It runs
    /// only while `token_generation_check` is on too. The kill switch is
    /// `false`: a first call is answered 404 again and those checks stop; a
    /// call asking again for a rotation the server has made is answered
    /// either way. Env: `ROOMLER__RC__AGENT_TOKEN_ROTATION`.
    #[serde(default = "default_true")]
    pub agent_token_rotation: bool,
    /// FR-103 — the lifetime of a freshly minted agent or tunnel-client
    /// token, in seconds. Default one year. A test knob: the integration lane
    /// and a throwaway stack shorten it to prove expiry and the renewal grace.
    /// Never shortened on prod. Env: `ROOMLER__RC__AGENT_TOKEN_TTL_SECS`.
    #[serde(default = "default_agent_token_ttl_secs")]
    pub agent_token_ttl_secs: u64,
    /// #2267 — a removal tells a CONNECTED device at once: the kick queues
    /// `rc:goodbye AgentDeleted` on its socket, and its daemon stops as it
    /// would at its next connection. Default **true**. `false` is the kill
    /// switch: the device is not told. Either way the server ends the
    /// device's control socket within 5 s of the kick (#4670).
    /// Env: `ROOMLER__RC__REMOVAL_GOODBYE`.
    #[serde(default = "default_true")]
    pub removal_goodbye: bool,
    /// FR-115 P3 — refuse a NEW remote session once the device's org runs as
    /// many at once as its plan allows (Free: one, Pro: one per seat).
    /// Default **true**. `false` is the kill switch: no cap, as before
    /// FR-115. A live session is never ended either way.
    /// Env: `ROOMLER__RC__ORG_SESSION_CAP`.
    #[serde(default = "default_true")]
    pub org_session_cap: bool,
    /// FR-115 P3b — count concurrent remote sessions cluster-wide, in Redis
    /// (`roomler_core::cluster::session_slots`): an org's sessions to its own
    /// devices and the external (FR-52) sessions run for it share its slots,
    /// and an account in no org gets Free's one. Default **false** (shipped
    /// dark): P3's count on the hub that owns the device, with external
    /// sessions uncapped, as before. Needs `org_session_cap` on too.
    /// Env: `ROOMLER__RC__SESSION_SLOTS`.
    #[serde(default)]
    pub session_slots: bool,
    /// #3357 (FR-128 D2) — a device row created from now on starts on
    /// `rc_overlay = auto`. Default **true**. `false` is the kill switch: new
    /// rows start as never chosen, which reads `off`, as before. It only
    /// decides what a NEW row is written with: no row that exists moves.
    /// Env: `ROOMLER__RC__NEW_DEVICE_RC_OVERLAY_AUTO`.
    #[serde(default = "default_true")]
    pub new_device_rc_overlay_auto: bool,
    /// FR-138 — how long a live remote session may outlive its device's
    /// control socket, in seconds: the window the hub announces to a device
    /// that advertises `rc-resume` and is in the resume scope (the platform
    /// admin's list, `/api/admin/rc-resume-scope`). Default **0**: off. No
    /// window is announced, a socket loss ends the session as it always has,
    /// and the scope is not read. The setting is the ceiling and the
    /// fleet-wide off; the scope says which devices get it; the device caps
    /// it at 120 s. Env: `ROOMLER__RC__SESSION_RESUME_SECS`.
    #[serde(default)]
    pub session_resume_secs: u64,
    /// FR-158 P2: how long a live quic-v1 tunnel session may outlive the
    /// control socket of either of its two devices, in seconds: the window
    /// the hub announces to a device that advertises `tunnel-resume` and is
    /// in the resume scope (the platform admin's list,
    /// `/api/admin/rc-resume-scope`). Default 0: off. No window is announced,
    /// a socket loss ends the session as it always has, and a claim is
    /// answered `rc:tunnel.terminate`. The device caps it at 120 s. Env:
    /// `ROOMLER__RC__TUNNEL_RESUME_SECS`.
    #[serde(default)]
    pub tunnel_resume_secs: u64,
    /// FR-157 P2 — read a Mac's screen-worker word (`capabilities.gui_worker`):
    /// the `gui_workers` counts in the org and platform overviews, the device
    /// list's `?gui_worker=` filter, and the word in the device list's rows.
    /// Default **false**: the overviews carry no `gui_workers`, the rows leave
    /// the word out and the filter is refused with this switch's name, so
    /// nothing a response says changes. The word is stored with the caps
    /// either way. P4 turns it on once its field cells read green.
    /// Env: `ROOMLER__RC__GUI_WORKER_READ`.
    #[serde(default)]
    pub gui_worker_read: bool,
    /// FR-159 P1 — a tunnel-client enrollment that carries the client's own
    /// `instance_id` is keyed by it: the row that holds it is revived, else an
    /// unclaimed row with the request's `machine_id` is claimed once, else the
    /// client gets a row of its own. Default **true**: a request without the
    /// field is answered as before, and no client sends it before P2. `false`
    /// is the kill switch for a P1 fault, not a setting to leave off: every
    /// request is looked up by `machine_id` alone, no `instance_id` is written,
    /// and a request that carried one is answered `keyed_by: machine_id`.
    /// Env: `ROOMLER__RC__TUNNEL_INSTANCE_ID`.
    #[serde(default = "default_true")]
    pub tunnel_instance_id: bool,
    /// FR-22 Part 5 — how far this server accepts a control socket's
    /// hand-over: `off`, `shadow` or `act`. It is told after the hello to a
    /// device that advertises `ws-handover` (`rc:agent.handover`), and the
    /// device then does the lower of this level and its own
    /// `control_ws_handover` key. Default **shadow**: such a device opens a
    /// second control socket at a network change, times it and closes it
    /// unused. `off` is the fleet-wide switch: nothing is announced, and from
    /// its next connection no device opens a second socket. A word that names
    /// no level is read as `off`. Env: `ROOMLER__RC__CONTROL_WS_HANDOVER`.
    #[serde(default = "default_control_ws_handover")]
    pub control_ws_handover: String,
    /// #4649 — a test's base send deadline for a tunnel client's socket: one
    /// write to it may take this long plus its bytes' time at the floor rate
    /// (#4680) before the socket ends as a lost link. `None` everywhere else:
    /// a deployment runs the network module's 30 s (`TUNNEL_SEND_DEADLINE`, in
    /// `crates/modules/network/src/tunnel.rs`), and `serde(skip)` keeps this out
    /// of the environment and every config file. The tests set the base short.
    #[serde(skip)]
    pub tunnel_send_deadline: Option<std::time::Duration>,
    /// #4600 — a test's period for the server's Ping on a user socket (`/ws`
    /// with no `role`), which then ends after three periods with no frame from
    /// the client. `None` everywhere else: a deployment runs core's own 30 s, so
    /// 90 s (`USER_SOCKET_PING_EVERY`, `crates/core/src/ws/writer.rs`), and, as
    /// for `tunnel_ping_every`, `serde(skip)` keeps this out of the environment
    /// and every config file. The integration tests set it short.
    #[serde(skip)]
    pub user_socket_ping_every: Option<std::time::Duration>,
    /// #4657 — a test's send deadline for a user socket: how long one write to
    /// it may take before the connection ends as a lost link. `None` everywhere
    /// else: a deployment runs core's own 30 s (`USER_SOCKET_SEND_DEADLINE`,
    /// `crates/core/src/ws/writer.rs`), and `serde(skip)` keeps this out of the
    /// environment and every config file. The integration tests set it short.
    #[serde(skip)]
    pub user_socket_send_deadline: Option<std::time::Duration>,
    /// #4675 — a test's base send deadline for a device's control socket (the
    /// agent socket): one write to it may take this long plus the time its
    /// bytes take at the floor rate, before the socket ends as a lost link.
    /// `None` everywhere else: a deployment runs the fleet module's own 30 s
    /// (`AGENT_SOCKET_SEND_DEADLINE`, `crates/modules/fleet/src/socket.rs`),
    /// and `serde(skip)` keeps this out of the environment and every config
    /// file. It sets the base only; the floor rate stays. The integration tests
    /// set it short.
    #[serde(skip)]
    pub agent_socket_send_deadline: Option<std::time::Duration>,
    /// #4685 — a test's pause in a device's control-socket registration: right
    /// after the Hub admits the connection, and before the registration reads
    /// the device's row on the primary. `None` everywhere else: a deployment
    /// never pauses there, and, as for `tunnel_ping_every`, `serde(skip)`
    /// keeps this out of the environment and every config file. The
    /// integration tests set it to change the row during the pause.
    #[serde(skip)]
    pub registration_row_check_pause: Option<std::time::Duration>,
    /// FR-162 P1 — a test's pause in the upgrade of a device's control
    /// socket: in front of the write of the credential's expiry, which the
    /// upgrade waits for unless the socket budget ended the socket. `None`
    /// everywhere else: a deployment never pauses there, and `serde(skip)`
    /// keeps this out of the environment and every config file. The
    /// integration tests set it to end a socket during the pause.
    #[serde(skip)]
    pub token_exp_stamp_pause: Option<std::time::Duration>,
    /// #4704 — each pod's round, once a period of `presence_sweep_secs`,
    /// reads the rows of the device control sockets it holds, whatever the
    /// token rotation says, and ends a socket whose row is removed or
    /// quarantined, or that two rounds in a row do not read. Default
    /// **true**. `false` is the kill switch: the round is the token
    /// rotation's alone, runs only while the rotation is on, and reads only
    /// live rows. Env: `ROOMLER__RC__ROW_LIVENESS_CHECK`.
    #[serde(default = "default_true")]
    pub row_liveness_check: bool,
    /// FR-156 P2a — an operator's update push carries a deadline: the device
    /// may wait that long for its live work to end before it installs (900 s
    /// unless the push names one, at most 7 h), and the dashboard offers the
    /// choice. Default **true**. `false` is the kill switch: every push goes
    /// out with `deadline_secs: 0`, so a device that waits installs at once
    /// over work a restart would cut (it still waits out a network move), and
    /// the dashboard offers no deadline (`/api/capabilities`
    /// `features.update_wait`). Env: `ROOMLER__RC__UPDATE_WAIT`.
    #[serde(default = "default_true")]
    pub update_wait: bool,
    /// #4600 — a test's period for the server's keepalive Ping on a DERP
    /// socket (`/derp`), which then ends after three periods with no frame
    /// from the node. `None` everywhere else: a deployment runs the network
    /// module's own 30 s, so 90 s (`DERP_KEEPALIVE`,
    /// `crates/modules/network/src/derp.rs`), and, as for
    /// `tunnel_ping_every`, `serde(skip)` keeps this out of the environment
    /// and every config file. The integration tests set it short.
    #[serde(skip)]
    pub derp_ping_every: Option<std::time::Duration>,
    /// FR-163 — end a live remote session whose controller's membership of
    /// the device's org, or right to control the device, does not admit
    /// them: at a removal from the org; at a change of roles, of a role's
    /// permissions, or of the device's allow-list or owner; on the pod that
    /// holds the session; and at that pod's re-check every
    /// `access_recheck_secs`. Default **true**. `false` is the kill switch:
    /// none of these ends a session. Who a new session, a resume, an overlay
    /// rule, a tunnel grant, a tunnel client or an owner's consent admits
    /// does not depend on it. Env: `ROOMLER__RC__ACCESS_ENDS`.
    #[serde(default = "default_true")]
    pub access_ends: bool,
    /// FR-163 — how often each pod re-checks its live remote sessions, its
    /// Fleet RPC calls in flight, its devices' SSH grants and its tunnel
    /// forwards' live flows against the memberships, rights and policies in
    /// the database, in seconds (D2). Default
    /// **60**. Read while `access_ends` or `device_access_ends` is on.
    /// Env: `ROOMLER__RC__ACCESS_RECHECK_SECS`.
    #[serde(default = "default_access_recheck_secs")]
    pub access_recheck_secs: u64,
    /// FR-163 — a test's: this pod drops the message another pod sends it
    /// at a change, so only its own re-check can end the session.
    /// `serde(skip)`, as for `derp_ping_every`: never in the environment or
    /// a config file.
    #[serde(skip)]
    pub access_bus_drop: bool,
    /// FR-163 P2 — end a Fleet RPC call in flight, or a roomler SSH grant's
    /// sessions, once the person's membership of the device's org, right
    /// there (`EXEC_DEVICE`, `SSH_DEVICE`) or place on its allow-list does
    /// not admit them: at a removal, at a change of roles, rights or the
    /// allow-list, on the pod that holds the device, and at its re-check
    /// every `access_recheck_secs`. A call is answered and its command
    /// cancelled; an SSH grant's device is told `rc:ssh.revoke`. A tunnel
    /// forward's live flow ends the same way once the forward gate does not
    /// admit it: its exit, and a device that originated it, are sent
    /// `rc:tunnel.tcp.end` / `rc:tunnel.udp.end`. Default **true**. `false` is
    /// the kill switch: none of these ends anything, and no flow is recorded.
    /// Who a new call, session or forward admits does not depend on it.
    /// Env: `ROOMLER__RC__DEVICE_ACCESS_ENDS`.
    #[serde(default = "default_true")]
    pub device_access_ends: bool,
}

fn default_agent_token_ttl_secs() -> u64 {
    365 * 24 * 60 * 60
}

fn default_access_recheck_secs() -> u64 {
    60
}

fn default_control_ws_handover() -> String {
    "shadow".to_string()
}

impl Default for RcSettings {
    fn default() -> Self {
        Self {
            ws_rx_deadline_secs: 90,
            ws_liveness_tick_secs: 30,
            tunnel_ping_every: None,
            presence_batch_ms: 2000,
            presence_sweep_secs: 30,
            rehome_direction_guard_ms: 5000,
            nudge_cooldown_secs: 60,
            nudge_max_attempts: 3,
            nudge_attempts_reset_secs: 600,
            nudge_requester_throttle_ms: 5000,
            tunnel_grace_secs: 0,
            ephemeral_reaper_enabled: false,
            ephemeral_reap_interval_secs: 60,
            ephemeral_default_ttl_secs: 900,
            exec_via_service: true,
            ssh_via_service: true,
            token_renewal: true,
            token_generation_check: true,
            agent_token_rotation: true,
            agent_token_ttl_secs: default_agent_token_ttl_secs(),
            removal_goodbye: true,
            org_session_cap: true,
            session_slots: false,
            new_device_rc_overlay_auto: true,
            session_resume_secs: 0,
            tunnel_resume_secs: 0,
            gui_worker_read: false,
            tunnel_instance_id: true,
            control_ws_handover: default_control_ws_handover(),
            tunnel_send_deadline: None,
            user_socket_ping_every: None,
            user_socket_send_deadline: None,
            agent_socket_send_deadline: None,
            registration_row_check_pause: None,
            token_exp_stamp_pause: None,
            row_liveness_check: true,
            update_wait: true,
            derp_ping_every: None,
            access_ends: true,
            access_recheck_secs: default_access_recheck_secs(),
            access_bus_drop: false,
            device_access_ends: true,
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct AuthSettings {
    /// When true, `register` sets `is_verified: true` on the new user
    /// directly, bypassing the email activation flow. Default false —
    /// production keeps the email-link activation as the only path.
    /// Used only by the e2e overlay (`ROOMLER__AUTH__AUTO_VERIFY=true`)
    /// so Playwright specs can `register → login` without an SMTP
    /// capture. Phase 4 of the e2e plan replaces this with Mailpit
    /// + a helper that pulls the activation token from the inbox.
    #[serde(default)]
    pub auto_verify: bool,

    /// FR-82 — reconcile every system-managed role to its definition at
    /// startup, so a permission bit added to the code reaches organisations
    /// that already exist. Default **on**: without it a managed role stays
    /// frozen at the mask it was seeded with, which is the defect this
    /// closes (63 of 72 hosted orgs were).
    ///
    /// The kill switch (`ROOMLER__AUTH__RECONCILE_MANAGED_ROLES=false`) is
    /// for two cases and no others: a deployment that has deliberately
    /// hand-edited a managed role DOWN and wants it left alone (the
    /// reconcile is additive, so it would put the bit back on every boot),
    /// and stopping the job without rolling back an image if it ever
    /// misbehaves.
    #[serde(default = "default_true")]
    pub reconcile_managed_roles: bool,
}

/// ⚠️ Hand-written, NOT derived. `AuthSettings` carries a field whose serde
/// default is `true`, and a derived `Default` would answer `false` for it —
/// two "defaults" that disagree, where one of them is reached by config
/// parsing and the other by `AuthSettings::default()` in the test fixture.
/// The reconcile would then be silently off for every test that builds
/// settings that way, which is precisely the seam a bug would hide in.
impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            auto_verify: false,
            reconcile_managed_roles: default_true(),
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, Clone)]
pub struct OAuthSettings {
    pub base_url: String,
    pub google: OAuthProviderSettings,
    pub facebook: OAuthProviderSettings,
    pub github: OAuthProviderSettings,
    pub linkedin: OAuthProviderSettings,
    pub microsoft: OAuthProviderSettings,
}

#[derive(Debug, Deserialize, Clone)]
pub struct OAuthProviderSettings {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct AppSettings {
    pub host: String,
    pub port: u16,
    pub static_dir: Option<String>,
    pub cors_origins: Vec<String>,
    pub frontend_url: String,
    /// Deployment environment label (`"development"` default). Setting it to
    /// `"production"` arms hard-fail guards — currently: refusing to boot
    /// while `jwt.secret` is still the built-in default. Prod sets
    /// `ROOMLER__APP__ENVIRONMENT=production` in the configmap.
    #[serde(default = "default_environment")]
    pub environment: String,
    /// C-1 — explicit stable pod identity override
    /// (`ROOMLER__APP__POD_ID`). Unset (the default) resolves through
    /// `ROOMLER__POD_HOST_IP` (hostNetwork ⇒ ≤1 pod/node, so the node IP
    /// IS the pod identity — the same key the LB upstream list and the
    /// mediasoup announced-ip map use) → hostname → a random dev id.
    /// Tests inject distinct values per in-process TestApp.
    #[serde(default)]
    pub pod_id: Option<String>,
    /// Sustained per-client-IP rate for `/api`, in **requests per second**.
    /// Default 1. The e2e overlay bumps this so a Playwright Job's single
    /// pod IP doesn't trip 429s during the suite.
    ///
    /// Note this is a *rate*, not an interval — see [`Self::rate_limit_period_ms`]
    /// for why that distinction is a trap worth spelling out.
    #[serde(default = "default_rate_limit_per_sec")]
    pub rate_limit_per_sec: u64,
    /// Per-IP burst cap for `/api`. Default 60. This is the real headroom
    /// for a page load: a SPA fans out to many endpoints at once, and every
    /// client behind one NAT shares the bucket.
    #[serde(default = "default_rate_limit_burst")]
    pub rate_limit_burst: u32,
    /// How many reverse proxies *we* control append to `X-Forwarded-For`
    /// before a request reaches axum. Everything further left in that header
    /// is client-supplied and must not be trusted. Prod chain is
    /// docker-nginx (sets the client IP) → pod-nginx (appends its peer), so
    /// exactly 1 hop is ours.
    #[serde(default = "default_rate_limit_trusted_hops")]
    pub rate_limit_trusted_hops: usize,
    /// Sustained auth-endpoint attempts per minute, per (client IP, account).
    /// Deliberately far stricter than the general `/api` limit: this is the
    /// brute-force gate, and it must not depend on starving the whole API.
    #[serde(default = "default_auth_rate_limit_per_min")]
    pub auth_rate_limit_per_min: u32,
    /// Burst cap for the auth limiter, per (client IP, account).
    #[serde(default = "default_auth_rate_limit_burst")]
    pub auth_rate_limit_burst: u32,
}

impl AppSettings {
    /// Replenish interval, in milliseconds, for one `/api` token.
    ///
    /// `tower_governor`'s builder takes the interval that replenishes ONE
    /// cell (`per_second(n)` is `Duration::from_secs(n)`), **not** a rate —
    /// so passing a req/s number straight into `per_second` silently makes
    /// the limit *n* times stricter. Prod hit exactly that on 2026-07-28.
    /// Convert here instead, and clamp: the builder rejects a zero period.
    pub fn rate_limit_period_ms(&self) -> u64 {
        (1000 / self.rate_limit_per_sec.max(1)).max(1)
    }

    /// Replenish interval, in milliseconds, for one auth-endpoint token.
    pub fn auth_rate_limit_period_ms(&self) -> u64 {
        (60_000 / u64::from(self.auth_rate_limit_per_min.max(1))).max(1)
    }
}

fn default_environment() -> String {
    "development".to_string()
}
fn default_rate_limit_per_sec() -> u64 {
    1
}
fn default_rate_limit_burst() -> u32 {
    60
}
fn default_rate_limit_trusted_hops() -> usize {
    1
}
fn default_auth_rate_limit_per_min() -> u32 {
    10
}
fn default_auth_rate_limit_burst() -> u32 {
    20
}

#[derive(Debug, Deserialize, Clone)]
pub struct DatabaseSettings {
    pub url: String,
    pub name: String,
    pub max_pool_size: Option<u32>,
    pub min_pool_size: Option<u32>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct JwtSettings {
    pub secret: String,
    /// Secrets that no longer SIGN anything but whose tokens are still
    /// accepted — comma-separated, most-recent first.
    ///
    /// This is what makes rotating `secret` a rolling change instead of a flag
    /// day. Without it, changing the secret invalidates every live token at
    /// once, including every enrolled agent's **one-year** token — which means
    /// the whole fleet re-enrolls by hand, which means in a real incident the
    /// rotation gets deferred. A control nobody can afford to use is not a
    /// control.
    ///
    /// Rotation: move the current value here, set `secret` to the new one,
    /// deploy. Both verify; only the new one signs. Drop this once the longest
    /// TTL still in flight has expired (an agent token: a year, unless they are
    /// re-issued first).
    ///
    /// ⚠️ `String`, not `Vec<String>`, on purpose: this crate feeds
    /// `Environment` sources straight into serde, and a scalar env var
    /// deserialising into a sequence FAILS (`invalid type: string, expected a
    /// sequence` — the same trap documented on `app.cors_origins` in
    /// `scripts/e2e-k8s/overlay-template/configmap-roomler2-config.yaml`). A
    /// `Vec` here could not be set by `ROOMLER__JWT__PREVIOUS_SECRETS` at all.
    #[serde(default)]
    pub previous_secrets: String,
    pub access_token_ttl_secs: u64,
    pub refresh_token_ttl_secs: u64,
    pub issuer: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RedisSettings {
    pub url: String,
    /// #3840 — a command with no answer fails after this; 0 = no bound, 1-999 = 1000.
    #[serde(default = "redis_bound_ms")]
    pub response_timeout_ms: u64,
    /// #3840 — one connection attempt gives up after this; 0 = no bound, 1-999 = 1000.
    #[serde(default = "redis_bound_ms")]
    pub connection_timeout_ms: u64,
    /// #3952 — how often each subscriber publishes a probe to itself; two
    /// probes in a row unheard and it subscribes again. 0 = off, 1-999 = 1000.
    #[serde(default = "redis_probe_ms")]
    pub subscriber_probe_ms: u64,
}

#[derive(Debug, Deserialize, Clone)]
pub struct S3Settings {
    /// Opt-in switch for the S3/MinIO file backend. The other `s3.*`
    /// fields have always had localhost-MinIO defaults, so their mere
    /// presence can't signal intent — without this flag uploads stay on
    /// the local-disk backend (pod-ephemeral in k8s). Prod sets
    /// `ROOMLER__S3__ENABLED=true`.
    #[serde(default)]
    pub enabled: bool,
    pub endpoint: String,
    pub access_key: String,
    pub secret_key: String,
    pub bucket: String,
    pub region: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct MediasoupSettings {
    pub num_workers: u32,
    pub listen_ip: String,
    pub announced_ip: String,
    /// S6 — per-node announced-IP override for multi-pod hostNetwork
    /// deployments: `"<node_ip>=<public_ip>,<node_ip>=<public_ip>"`.
    /// One Deployment can't template a per-node env value, so the pod
    /// gets its own node IP via the Downward API (`ROOMLER__POD_HOST_IP`,
    /// status.hostIP) and picks its public announced IP from this map.
    /// Absent / no match → `announced_ip` as before.
    #[serde(default)]
    pub announced_ip_map: Option<String>,
    pub rtc_min_port: u16,
    pub rtc_max_port: u16,
}

impl MediasoupSettings {
    /// Resolve the effective announced IP for this pod: exact
    /// `announced_ip_map` match on `pod_host_ip` wins, else the static
    /// `announced_ip` (empty → None, mediasoup announces the listen IP).
    pub fn resolve_announced_ip(&self, pod_host_ip: Option<&str>) -> Option<String> {
        if let (Some(map), Some(host_ip)) = (&self.announced_ip_map, pod_host_ip) {
            for pair in map.split(',') {
                if let Some((node, public)) = pair.split_once('=')
                    && node.trim() == host_ip.trim()
                    && !public.trim().is_empty()
                {
                    return Some(public.trim().to_string());
                }
            }
        }
        if self.announced_ip.is_empty() {
            None
        } else {
            Some(self.announced_ip.clone())
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct TurnSettings {
    pub url: Option<String>,
    /// Same-worker TURN affinity: comma-separated per-worker base URLs, one
    /// per coturn worker (e.g.
    /// "turn:coturn-1.roomler.ai:3478,turn:coturn-2.roomler.ai:3478").
    /// Each is expanded into transport variants like `url`. Unset = no
    /// affinity (single-hostname DNS round-robin behaviour).
    pub worker_urls: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub shared_secret: Option<String>,
    pub force_relay: Option<bool>,
    /// Ephemeral-credential TTL in seconds; 600 (the historical hardcode)
    /// when unset. Env: `ROOMLER__TURN__TTL_SECS`.
    pub ttl_secs: Option<u32>,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct StripeSettings {
    pub secret_key: String,
    pub webhook_secret: String,
    /// The MONTHLY Prices, one unit per seat (FR-115). Each carries a USD
    /// amount and an EUR `currency_options` entry.
    pub price_pro: String,
    pub price_business: String,
    /// FR-115 — the ANNUAL Prices (two months free). Empty = annual is not
    /// offered: `/api/stripe/plans` says so and checkout refuses `year`.
    /// Env: `ROOMLER__STRIPE__PRICE_PRO_ANNUAL`, `…__PRICE_BUSINESS_ANNUAL`.
    #[serde(default)]
    pub price_pro_annual: String,
    #[serde(default)]
    pub price_business_annual: String,
    /// FR-115 — the currencies the paid plans are offered in, comma-separated
    /// (`usd,eur`). Default `usd`: a currency is offered only once every
    /// configured Price carries an amount in it (an EUR `currency_options`
    /// entry), or a European browser, which the billing page starts on EUR,
    /// would be refused at checkout. An unknown code is ignored; nothing
    /// readable means USD. Env: `ROOMLER__STRIPE__CURRENCIES`.
    #[serde(default)]
    pub currencies: String,
    /// FR-115 — the Stripe API's base URL; empty = `https://api.stripe.com`.
    /// Tests point it at a fake. Env: `ROOMLER__STRIPE__API_BASE`.
    #[serde(default)]
    pub api_base: String,
    /// FR-115 P2's kill switch: keep each subscription's quantity equal to
    /// the org's seat count (a reconcile every 15 minutes, with proration).
    /// Off = the quantity is set at checkout and never moved.
    /// Env: `ROOMLER__STRIPE__SEAT_SYNC`.
    #[serde(default)]
    pub seat_sync: bool,
}

#[derive(Debug, Deserialize, Clone)]
pub struct GiphySettings {
    pub api_key: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct EmailSettings {
    pub api_key: String,
    pub from_email: String,
    pub from_name: String,
    pub activation_token_ttl_minutes: u64,
    /// SMTP backend host. When set (and `api_key` is empty), the
    /// EmailService dispatches outbound mail over SMTP instead of
    /// SendGrid HTTP. Used by the e2e overlay to capture mail in
    /// Mailpit; not currently used by production.
    #[serde(default)]
    pub smtp_host: Option<String>,
    /// SMTP backend port. Pairs with `smtp_host`. No default — when
    /// `smtp_host` is set you must also set the port (Mailpit
    /// listens on 1025).
    #[serde(default)]
    pub smtp_port: Option<u16>,
}

/// FR-58 — the newsletter's own From mailbox, separate from the transactional
/// one so campaign reputation is isolated from the From that activation and
/// invite mail depend on. Both optional: unset ⇒ fall back to `email.from_*`,
/// so a self-hosted instance needs no extra configuration.
/// Env: `ROOMLER__NEWSLETTER__FROM_EMAIL` / `ROOMLER__NEWSLETTER__FROM_NAME`.
///
/// FR-102 P5 adds the delivery side (`docs/growth-observability.md`, the
/// newsletter): the key SendGrid's signed Event Webhook is verified with, and
/// the per-issue link tags.
#[derive(Debug, Deserialize, Clone)]
pub struct NewsletterSettings {
    #[serde(default)]
    pub from_email: Option<String>,
    #[serde(default)]
    pub from_name: Option<String>,
    /// FR-102 P5 (D6) — the public key SendGrid signs its Event Webhook
    /// with (Mail Settings → Event Webhook → Signature Verification): the
    /// base64 DER key SendGrid shows, or the same key as PEM. Empty — the
    /// default — and `POST /api/sendgrid/webhook` answers 404 to
    /// everything: with nothing to verify against, nothing is accepted.
    /// Env: `ROOMLER__NEWSLETTER__EVENT_WEBHOOK_PUBLIC_KEY`.
    #[serde(default)]
    pub event_webhook_public_key: String,
    /// FR-102 P5 (D5) — the issue's links to this site carry
    /// `utm_source=newsletter&utm_medium=email&utm_campaign=nl-<slug>`,
    /// identical for every recipient. Default **on**; `false` sends the
    /// links as written (and the issue's visits read "not measured").
    /// Env: `ROOMLER__NEWSLETTER__LINK_TAGS`.
    #[serde(default = "newsletter_default_link_tags")]
    pub link_tags: bool,
}

fn newsletter_default_link_tags() -> bool {
    true
}

impl Default for NewsletterSettings {
    fn default() -> Self {
        Self {
            from_email: None,
            from_name: None,
            event_webhook_public_key: String::new(),
            link_tags: newsletter_default_link_tags(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct PushSettings {
    pub vapid_public_key: String,
    pub vapid_private_key: String,
    pub contact: String,
}

/// FR-20 P5 — what a metered unit costs us, read from `config/relay-costs.toml`
/// (or `ROOMLER__RELAY_COSTS__*`).
///
/// # Every field is `Option` on purpose
///
/// There is no default price anywhere in the code, and there must not be one.
/// An unset cost renders as **"not priced"** on `/observability`; a defaulted
/// one would render as a *number*, and a wrong cost is far worse than a
/// visibly missing one — it also produces a bogus **margin**, which is the
/// figure someone would actually make a pricing decision on. Same discipline
/// as the absent GeoIP database honestly reporting `country: unknown`.
///
/// ⚠ These are COSTS, not prices. What a customer pays lives in
/// `Plan::price_monthly_cents`; margin is the difference between the two.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct RelayCosts {
    /// ISO-4217 code rendered beside every figure. No conversion happens
    /// anywhere, so every cost below must already be in this currency.
    #[serde(default)]
    pub currency: Option<String>,
    /// Cost per GB forwarded by a DERP relay on a tenant's behalf.
    #[serde(default)]
    pub derp_gb: Option<f64>,
    /// Cost per GB relayed by coturn. Priced here for completeness; the
    /// meter behind it is not collected (FR-20 P3 is blocked on coturn
    /// emitting no `user` label), so the surface reports it *unmonitored*.
    #[serde(default)]
    pub turn_gb: Option<f64>,
    /// Cost per SFU participant-hour — conference cost scales with
    /// participants x time, not with call count.
    #[serde(default)]
    pub sfu_participant_hour: Option<f64>,
}

/// FR-162 — `[ws]`, env `ROOMLER__WS__*`: how many sockets one identity holds
/// on a pod (`roomler_core::ws::budget`). The section is optional, and an
/// absent one counts sockets and ends none.
#[derive(Debug, Deserialize, Clone)]
pub struct WsSettings {
    /// How far the socket budget goes: `off`, `shadow` or `act`.
    ///
    /// - `off` takes no permit: the code path of a build without the budget.
    /// - `shadow` counts every socket by its identity, and marks the one
    ///   `act` would have ended.
    /// - `act` ends, for a role that has a number below, an identity's oldest
    ///   socket that carries no work when a newer one is let in over that
    ///   number. A role with no number is counted.
    ///
    /// A word that names no level is read as `off`. Default **shadow**. Env:
    /// `ROOMLER__WS__SOCKET_BUDGET`.
    #[serde(default = "ws_default_socket_budget")]
    pub socket_budget: String,
    /// A device's number: how many control sockets of one device that have
    /// not said hello a pod holds. A number under
    /// [`WS_SOCKET_BUDGET_DEVICE_FLOOR`] is read as the floor. Default **4**.
    /// Env: `ROOMLER__WS__SOCKET_BUDGET_DEVICE`.
    #[serde(default = "ws_default_socket_budget_device")]
    pub socket_budget_device: usize,
    /// A person's number: how many seats one person holds on a pod, one for
    /// each page and one for each socket that names no page (FR-162 P2).
    /// **Unset by default**: a person's seats are counted and none is ended.
    /// A number under [`WS_SOCKET_BUDGET_PERSON_FLOOR`] is read as the floor.
    /// Env: `ROOMLER__WS__SOCKET_BUDGET_PERSON`.
    #[serde(default)]
    pub socket_budget_person: Option<usize>,
    /// A tunnel client's number: how many sockets of one tunnel client that
    /// hold no session and took no overlay join a pod holds (FR-162 P3).
    /// **Unset by default**: a tunnel client's sockets are counted and none is
    /// ended over a number. A number under
    /// [`WS_SOCKET_BUDGET_TUNNEL_CLIENT_FLOOR`] is read as the floor. Env:
    /// `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT`.
    #[serde(default)]
    pub socket_budget_tunnel_client: Option<usize>,
    /// How long a tunnel client's socket waits for its session or its
    /// overlay join, in seconds, before `act` ends it (FR-162 P3). **Unset
    /// by default**: the wait is the server's own and only counts. A number
    /// under [`WS_SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_FLOOR_SECS`] is read as the
    /// floor. Env: `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_SECS`.
    #[serde(default)]
    pub socket_budget_tunnel_client_wait_secs: Option<u64>,
    /// A device's number on the relay: how many relay sockets of one device
    /// that have sent no registration frame a pod holds (FR-162 P3).
    /// **Unset by default**: a device's relay sockets are counted and none is
    /// ended over a number. A number under [`WS_SOCKET_BUDGET_RELAY_FLOOR`]
    /// is read as the floor. Env: `ROOMLER__WS__SOCKET_BUDGET_RELAY`.
    #[serde(default)]
    pub socket_budget_relay: Option<usize>,
    /// How long a device's relay socket waits for its registration frame, in
    /// seconds, before `act` ends it (FR-162 P3). **Unset by default**: the
    /// wait is the server's own and only counts. A number under
    /// [`WS_SOCKET_BUDGET_RELAY_WAIT_FLOOR_SECS`] is read as the floor. Env:
    /// `ROOMLER__WS__SOCKET_BUDGET_RELAY_WAIT_SECS`.
    #[serde(default)]
    pub socket_budget_relay_wait_secs: Option<u64>,
}

/// The least a person's number can be. A person's ordinary use is a few
/// pages in a browser, the companion, a phone and a second machine, and a
/// number that ordinary use reaches would end that person's own pages.
pub const WS_SOCKET_BUDGET_PERSON_FLOOR: usize = 8;

/// The least a device's number can be: one reconnect in flight, the
/// replacement a daemon dials at a network change (FR-22 Part 5), and two
/// attempts the daemon gave up that the server still holds.
pub const WS_SOCKET_BUDGET_DEVICE_FLOOR: usize = 4;

/// The least a tunnel client's number can be. Each `roomler forward` or
/// `roomler socks5` process holds one socket, and a mesh process one for each
/// device it reaches. After a roll all of them dial in the same second, and
/// each waits until its session opens. A number that one client's own
/// processes reach ends that client's own attempts, each of which then dials
/// again by its growing wait.
pub const WS_SOCKET_BUDGET_TUNNEL_CLIENT_FLOOR: usize = 8;

/// The least a tunnel client's wait can be, in seconds: the time a released
/// client gives its own attempt (`TUNNEL_OPEN_TIMEOUT`,
/// `crates/tunnel-core/src/driver.rs`). A shorter wait would end a socket
/// whose client is still waiting on it.
pub const WS_SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_FLOOR_SECS: u64 = 15;

/// The least a device's number on the relay can be. A daemon dials its relay
/// again 1 s to 10 s after a lost one, and gives a dial up after 30 s with no
/// upgrade, so one network change can leave a few of its dials at the pod
/// before one registers. The same as a device's control sockets.
pub const WS_SOCKET_BUDGET_RELAY_FLOOR: usize = 4;

/// The least a relay socket's wait can be, in seconds. A daemon sends its
/// registration as its first frame the moment its upgrade is done, so the
/// wait holds only that frame's way to the pod: on a link that loses it,
/// four retransmissions of a TCP segment (1 + 2 + 4 + 8 s).
pub const WS_SOCKET_BUDGET_RELAY_WAIT_FLOOR_SECS: u64 = 15;

fn ws_default_socket_budget() -> String {
    "shadow".to_string()
}

fn ws_default_socket_budget_device() -> usize {
    WS_SOCKET_BUDGET_DEVICE_FLOOR
}

impl Default for WsSettings {
    fn default() -> Self {
        Self {
            socket_budget: ws_default_socket_budget(),
            socket_budget_device: ws_default_socket_budget_device(),
            socket_budget_person: None,
            socket_budget_tunnel_client: None,
            socket_budget_tunnel_client_wait_secs: None,
            socket_budget_relay: None,
            socket_budget_relay_wait_secs: None,
        }
    }
}

impl WsSettings {
    /// A device's number, never under the floor.
    pub fn device_waiting_at_most(&self) -> usize {
        self.socket_budget_device.max(WS_SOCKET_BUDGET_DEVICE_FLOOR)
    }

    /// A person's number, never under the floor, or `None` where a person's
    /// seats are only counted.
    pub fn person_seats_at_most(&self) -> Option<usize> {
        self.socket_budget_person
            .map(|n| n.max(WS_SOCKET_BUDGET_PERSON_FLOOR))
    }

    /// A tunnel client's number, never under the floor, or `None` where its
    /// sockets are only counted.
    pub fn tunnel_client_waiting_at_most(&self) -> Option<usize> {
        self.socket_budget_tunnel_client
            .map(|n| n.max(WS_SOCKET_BUDGET_TUNNEL_CLIENT_FLOOR))
    }

    /// A tunnel client's wait in seconds, never under the floor, or `None`
    /// where the wait is the server's own and only counts.
    pub fn tunnel_client_wait_secs(&self) -> Option<u64> {
        self.socket_budget_tunnel_client_wait_secs
            .map(|n| n.max(WS_SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_FLOOR_SECS))
    }

    /// A device's number on the relay, never under the floor, or `None`
    /// where its relay sockets are only counted.
    pub fn relay_waiting_at_most(&self) -> Option<usize> {
        self.socket_budget_relay
            .map(|n| n.max(WS_SOCKET_BUDGET_RELAY_FLOOR))
    }

    /// A relay socket's wait in seconds, never under the floor, or `None`
    /// where the wait is the server's own and only counts.
    pub fn relay_wait_secs(&self) -> Option<u64> {
        self.socket_budget_relay_wait_secs
            .map(|n| n.max(WS_SOCKET_BUDGET_RELAY_WAIT_FLOOR_SECS))
    }
}

impl Settings {
    /// [`ModulesSettings::switched_off`] — what boot logs and
    /// `GET /api/capabilities` report, so `modules = compiled − switched_off`
    /// holds.
    ///
    /// FR-137 — a deployment still carrying `ROOMLER__MODULES__HIVE`,
    /// `__VAULT` or `__KNOWHOW` (or their `ROOMLER__HIVE__*`-style lists)
    /// loads cleanly: `ModulesSettings` and `Settings` deny no unknown key, so
    /// the retired switches are ignored.
    pub fn switched_off(&self) -> Vec<&'static str> {
        self.modules.switched_off()
    }

    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(
            Config::builder()
                .add_source(File::with_name("config/default").required(false))
                .add_source(File::with_name("config/local").required(false))
                // FR-20 P5 — unit costs, kept in their own file so a price edit
                // is one line in one place. Optional: absent leaves every cost
                // `None`, which renders as "not priced" rather than as zero.
                .add_source(File::with_name("config/relay-costs").required(false))
                .add_source(Self::environment()),
        )
    }

    /// The deployment's variables: `ROOMLER__RC__AGENT_TOKEN_ROTATION` is
    /// `rc.agent_token_rotation`.
    fn environment() -> Environment {
        Environment::default().separator("__").prefix("ROOMLER")
    }

    /// Every default the loader sets, under `sources`. `load` passes the
    /// files and the environment; a test passes no source, or the
    /// environment read from a map of its own.
    fn load_from(
        sources: config::ConfigBuilder<config::builder::DefaultState>,
    ) -> Result<Self, ConfigError> {
        let config = sources
            .set_default("app.host", "0.0.0.0")?
            .set_default("app.port", 3000)?
            .set_default("app.cors_origins", Vec::<String>::new())?
            .set_default("app.environment", "development")?
            // The Vite dev server listens on 5000 (`ui/vite.config.ts`), not
            // Vite's 5173 scaffold default. This value is the ONLY origin the
            // CORS layer trusts when `cors_origins` is unset, and since #680
            // it is also the only origin allowed to authenticate a `/ws`
            // handshake with the session cookie — so a wrong default is a
            // local-dev outage, not a cosmetic mismatch. Production overrides
            // it via `ROOMLER__APP__FRONTEND_URL` and is unaffected.
            .set_default("app.frontend_url", DEFAULT_FRONTEND_URL)?
            .set_default("app.rate_limit_per_sec", 1)?
            .set_default("app.rate_limit_burst", 60)?
            .set_default("app.rate_limit_trusted_hops", 1)?
            .set_default("app.auth_rate_limit_per_min", 10)?
            .set_default("app.auth_rate_limit_burst", 20)?
            .set_default("database.url", "mongodb://localhost:27019")?
            .set_default("database.name", "roomler-ai")?
            .set_default("jwt.secret", "change-me-in-production")?
            // Access token: 1 week (was 1 hour). The shorter TTL was
            // partnered with a much longer refresh, but operators
            // were getting kicked back to /login mid-session every
            // hour which the auto-refresh flow doesn't always
            // recover from cleanly. 1-week access trades off some
            // exposure on a leaked token for substantially better
            // session continuity. Refresh extended to 30 days so
            // the refresh > access invariant still holds.
            .set_default("jwt.previous_secrets", "")?
            .set_default("jwt.access_token_ttl_secs", 604800)?
            .set_default("jwt.refresh_token_ttl_secs", 2_592_000)?
            .set_default("jwt.issuer", "roomler-ai")?
            .set_default("redis.url", "redis://127.0.0.1:6379")?
            .set_default("rc.ws_rx_deadline_secs", 90)?
            .set_default("rc.ws_liveness_tick_secs", 30)?
            .set_default("rc.presence_batch_ms", 2000)?
            .set_default("rc.presence_sweep_secs", 30)?
            .set_default("rc.rehome_direction_guard_ms", 5000)?
            .set_default("rc.nudge_cooldown_secs", 60)?
            .set_default("rc.nudge_max_attempts", 3)?
            .set_default("rc.nudge_attempts_reset_secs", 600)?
            .set_default("rc.nudge_requester_throttle_ms", 5000)?
            .set_default("rc.tunnel_grace_secs", 0)?
            .set_default("rc.ephemeral_reaper_enabled", false)?
            .set_default("rc.ephemeral_reap_interval_secs", 60)?
            .set_default("rc.ephemeral_default_ttl_secs", 900)?
            .set_default("rc.exec_via_service", true)?
            .set_default("rc.ssh_via_service", true)?
            .set_default("rc.token_renewal", true)?
            .set_default("rc.token_generation_check", true)?
            .set_default("rc.agent_token_rotation", true)?
            .set_default("rc.agent_token_ttl_secs", 365 * 24 * 60 * 60)?
            .set_default("rc.removal_goodbye", true)?
            .set_default("rc.org_session_cap", true)?
            .set_default("rc.session_slots", false)?
            .set_default("rc.new_device_rc_overlay_auto", true)?
            .set_default("rc.session_resume_secs", 0)?
            .set_default("rc.tunnel_resume_secs", 0)?
            .set_default("rc.gui_worker_read", false)?
            .set_default("rc.tunnel_instance_id", true)?
            .set_default("rc.control_ws_handover", "shadow")?
            .set_default("rc.row_liveness_check", true)?
            .set_default("rc.update_wait", true)?
            .set_default("rc.access_ends", true)?
            .set_default("rc.access_recheck_secs", 60)?
            .set_default("rc.device_access_ends", true)?
            .set_default("s3.enabled", false)?
            .set_default("s3.endpoint", "http://localhost:9000")?
            .set_default("s3.access_key", "minioadmin")?
            .set_default("s3.secret_key", "minioadmin")?
            .set_default("s3.bucket", "roomler-ai")?
            .set_default("s3.region", "us-east-1")?
            .set_default("mediasoup.num_workers", 2)?
            .set_default("mediasoup.listen_ip", "0.0.0.0")?
            .set_default("mediasoup.announced_ip", "127.0.0.1")?
            .set_default("mediasoup.rtc_min_port", 40000)?
            .set_default("mediasoup.rtc_max_port", 49999)?
            .set_default("turn.url", None::<String>)?
            .set_default("turn.worker_urls", None::<String>)?
            .set_default("turn.username", None::<String>)?
            .set_default("turn.password", None::<String>)?
            .set_default("turn.force_relay", false)?
            .set_default("turn.ttl_secs", None::<i64>)?
            .set_default("relay.regions_enabled", false)?
            .set_default("relay.regions", None::<String>)?
            .set_default("relay.derp_ticket_private_key", None::<String>)?
            .set_default("relay.stats_poll_secs", 30)?
            .set_default("relay.busy_load", 1.5)?
            .set_default("relay.busy_tx_mbps", 400.0)?
            .set_default("releases.refresh_token", None::<String>)?
            .set_default("releases.cache_ttl_secs", 900)?
            .set_default("stats.enabled", true)?
            .set_default("stats.platform_admins", None::<String>)?
            .set_default("stats.geoip_mmdb", None::<String>)?
            .set_default("overlay.blocks_enabled", true)?
            .set_default("overlay.block_prefix", 22)?
            .set_default("overlay.multi_block_enabled", false)?
            .set_default("overlay.block_version_floor", "0.3.0-rc.301")?
            .set_default("oauth.base_url", "http://localhost:5001")?
            .set_default("oauth.google.client_id", "")?
            .set_default("oauth.google.client_secret", "")?
            .set_default("oauth.facebook.client_id", "")?
            .set_default("oauth.facebook.client_secret", "")?
            .set_default("oauth.github.client_id", "")?
            .set_default("oauth.github.client_secret", "")?
            .set_default("oauth.linkedin.client_id", "")?
            .set_default("oauth.linkedin.client_secret", "")?
            .set_default("oauth.microsoft.client_id", "")?
            .set_default("oauth.microsoft.client_secret", "")?
            .set_default("stripe.secret_key", "")?
            .set_default("stripe.webhook_secret", "")?
            .set_default("stripe.price_pro", "")?
            .set_default("stripe.price_business", "")?
            .set_default("stripe.price_pro_annual", "")?
            .set_default("stripe.price_business_annual", "")?
            .set_default("stripe.currencies", "usd")?
            .set_default("stripe.api_base", "")?
            .set_default("stripe.seat_sync", true)?
            .set_default("giphy.api_key", "")?
            .set_default("email.api_key", "")?
            .set_default("email.from_email", "noreply@roomler.ai")?
            .set_default("email.from_name", "Roomler")?
            .set_default("email.activation_token_ttl_minutes", 5u64)?
            .set_default("email.smtp_host", None::<String>)?
            .set_default("email.smtp_port", None::<u16>)?
            .set_default("push.vapid_public_key", "")?
            .set_default("push.vapid_private_key", "")?
            .set_default("push.contact", "mailto:noreply@roomler.ai")?
            .set_default("auth.auto_verify", false)?
            .build()?;

        config.try_deserialize()
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self::load().expect("Failed to load default settings")
    }
}

#[cfg(test)]
mod rate_limit_tests {
    use super::AppSettings;

    fn app(per_sec: u64, auth_per_min: u32) -> AppSettings {
        AppSettings {
            host: "0.0.0.0".into(),
            port: 3000,
            static_dir: None,
            cors_origins: vec![],
            frontend_url: "http://localhost".into(),
            environment: "development".into(),
            pod_id: None,
            rate_limit_per_sec: per_sec,
            rate_limit_burst: 60,
            rate_limit_trusted_hops: 1,
            auth_rate_limit_per_min: auth_per_min,
            auth_rate_limit_burst: 20,
        }
    }

    /// The whole point of the helper: a req/s number must become a
    /// *shorter* interval, never a longer one. Passing 10 straight into
    /// `per_second` took prod from 1 req/s down to 0.1 req/s on 2026-07-28.
    #[test]
    fn higher_rate_means_shorter_period() {
        assert_eq!(app(1, 10).rate_limit_period_ms(), 1000);
        assert_eq!(app(10, 10).rate_limit_period_ms(), 100);
        assert_eq!(app(100, 10).rate_limit_period_ms(), 10);
        assert!(app(50, 10).rate_limit_period_ms() < app(5, 10).rate_limit_period_ms());
    }

    /// The builder rejects a zero period, so both ends must clamp.
    #[test]
    fn period_never_zero() {
        assert_eq!(app(0, 0).rate_limit_period_ms(), 1000);
        assert_eq!(app(5000, 0).rate_limit_period_ms(), 1);
        assert_eq!(app(1, 0).auth_rate_limit_period_ms(), 60_000);
        assert_eq!(app(1, 120_000).auth_rate_limit_period_ms(), 1);
    }

    #[test]
    fn auth_period_matches_per_minute() {
        assert_eq!(app(1, 10).auth_rate_limit_period_ms(), 6_000);
        assert_eq!(app(1, 60).auth_rate_limit_period_ms(), 1_000);
    }
}

#[cfg(test)]
mod s6_tests {
    use super::MediasoupSettings;

    fn ms(announced: &str, map: Option<&str>) -> MediasoupSettings {
        MediasoupSettings {
            num_workers: 1,
            listen_ip: "0.0.0.0".into(),
            announced_ip: announced.into(),
            announced_ip_map: map.map(|s| s.to_string()),
            rtc_min_port: 40000,
            rtc_max_port: 49999,
        }
    }

    #[test]
    fn announced_ip_map_matches_pod_host() {
        let s = ms(
            "5.9.157.221",
            Some("10.10.30.11=5.9.157.221,10.10.20.11=5.9.157.226"),
        );
        assert_eq!(
            s.resolve_announced_ip(Some("10.10.20.11")).as_deref(),
            Some("5.9.157.226")
        );
        assert_eq!(
            s.resolve_announced_ip(Some("10.10.30.11")).as_deref(),
            Some("5.9.157.221")
        );
    }

    #[test]
    fn announced_ip_map_falls_back_to_static() {
        let s = ms("5.9.157.221", Some("10.10.30.11=5.9.157.221"));
        // Unknown node → static value.
        assert_eq!(
            s.resolve_announced_ip(Some("192.168.1.1")).as_deref(),
            Some("5.9.157.221")
        );
        // No pod host ip (non-k8s run) → static value.
        assert_eq!(s.resolve_announced_ip(None).as_deref(), Some("5.9.157.221"));
        // No map at all → static value.
        let s2 = ms("1.2.3.4", None);
        assert_eq!(
            s2.resolve_announced_ip(Some("10.10.30.11")).as_deref(),
            Some("1.2.3.4")
        );
        // Empty static + no match → None (mediasoup announces listen ip).
        let s3 = ms("", None);
        assert_eq!(s3.resolve_announced_ip(Some("10.10.30.11")), None);
    }

    #[test]
    fn announced_ip_map_tolerates_whitespace_and_junk() {
        let s = ms("", Some(" 10.10.30.11 = 5.9.157.221 ,junk,also=,x"));
        assert_eq!(
            s.resolve_announced_ip(Some("10.10.30.11")).as_deref(),
            Some("5.9.157.221")
        );
        assert_eq!(s.resolve_announced_ip(Some("also")), None);
    }
}

#[cfg(test)]
mod pairing_settings_tests {
    use super::PairingSettings;

    /// FR-129 A1 — pairing ships ON with RFC 8628's order of magnitude
    /// (15 min, 5 s), both where the settings are built whole and where a
    /// file leaves every key out; `enabled = false` is the kill switch.
    #[test]
    fn pairing_is_on_by_default_and_a_file_can_switch_it_off() {
        let d = PairingSettings::default();
        assert!(d.enabled);
        assert_eq!(d.ttl_secs, 900);
        assert_eq!(d.poll_interval_secs, 5);
        assert_eq!(d.start_per_ip_per_hour, 60);
        assert_eq!(d.misses_per_account_per_hour, 10);
        let absent: PairingSettings = toml::from_str("").expect("every key defaults");
        assert!(absent.enabled, "a file without the key");
        assert_eq!(absent.ttl_secs, 900);
        let off: PairingSettings = toml::from_str("enabled = false\nttl_secs = 60").unwrap();
        assert!(!off.enabled);
        assert_eq!(off.ttl_secs, 60);
        assert_eq!(
            off.poll_interval_secs, 5,
            "the other keys keep their defaults"
        );
    }
}

#[cfg(test)]
mod modules_settings_tests {
    use super::ModulesSettings;

    /// FR-137 — production keeps `ROOMLER__MODULES__{HIVE,VAULT,KNOWHOW}` until
    /// P1 is past its rollback window (decision D3), so a config that still
    /// sets a retired switch must load, and must switch nothing.
    #[test]
    fn a_retired_module_switch_loads_and_switches_nothing() {
        let m: ModulesSettings =
            toml::from_str("hive = true\nvault = false\nknowhow = true\nchat = false")
                .expect("retired switches load");
        assert!(!m.chat, "a live switch still reads");
        assert_eq!(m.switched_off(), vec!["chat"]);
        let on: ModulesSettings = toml::from_str("hive = false").unwrap();
        assert!(on.switched_off().is_empty());
    }
}

#[cfg(test)]
mod setup_settings_tests {
    use super::SetupSettings;

    /// FR-129 B1-s — every claim about the released wizard ships OFF, where
    /// the settings are built whole and where a file leaves the keys out;
    /// only a file (or its `ROOMLER__SETUP__*` variable) turns one on, and no
    /// daemon key implies pairing or pairing a daemon key. The default is the
    /// claim: a card or a lead the released wizard cannot honour is the
    /// failure the switches exist to prevent.
    #[test]
    fn the_wizard_claims_are_off_until_turned_on() {
        let d = SetupSettings::default();
        assert!(!d.wizard_linux_daemon && !d.wizard_macos_daemon && !d.wizard_unix_daemon);
        assert!(!d.linux_daemon() && !d.macos_daemon());
        assert!(!d.wizard_pairing);
        let absent: SetupSettings = toml::from_str("").expect("every key defaults");
        assert!(!absent.linux_daemon(), "a file without the keys");
        assert!(!absent.macos_daemon(), "a file without the keys");
        assert!(!absent.wizard_pairing, "a file without the key");
        let daemon: SetupSettings = toml::from_str("wizard_unix_daemon = true").unwrap();
        assert!(!daemon.wizard_pairing, "a daemon key is not pairing");
        let pairing: SetupSettings = toml::from_str("wizard_pairing = true").unwrap();
        assert!(pairing.wizard_pairing);
        assert!(
            !pairing.linux_daemon() && !pairing.macos_daemon(),
            "pairing is not a daemon key"
        );
    }

    /// FR-129 B1-s2 — one daemon switch per OS, so Linux goes live without
    /// macOS: each OS's key turns that OS on alone, and the legacy
    /// `wizard_unix_daemon`, which a deployment set before the split, still
    /// turns both on.
    #[test]
    fn each_os_has_its_own_switch_and_the_legacy_key_turns_both_on() {
        let linux: SetupSettings = toml::from_str("wizard_linux_daemon = true").unwrap();
        assert!(linux.linux_daemon(), "Linux on its own key");
        assert!(!linux.macos_daemon(), "Linux alone leaves macOS off");
        let macos: SetupSettings = toml::from_str("wizard_macos_daemon = true").unwrap();
        assert!(macos.macos_daemon(), "macOS on its own key");
        assert!(!macos.linux_daemon(), "macOS alone leaves Linux off");
        let both: SetupSettings =
            toml::from_str("wizard_linux_daemon = true\nwizard_macos_daemon = true").unwrap();
        assert!(both.linux_daemon() && both.macos_daemon());
        let legacy: SetupSettings = toml::from_str("wizard_unix_daemon = true").unwrap();
        assert!(legacy.linux_daemon(), "the legacy key turns Linux on");
        assert!(legacy.macos_daemon(), "the legacy key turns macOS on");
        // Explicitly off per OS does not override the legacy key: it meant
        // both, and a deployment that set it keeps both.
        let legacy_and_off: SetupSettings =
            toml::from_str("wizard_unix_daemon = true\nwizard_macos_daemon = false").unwrap();
        assert!(legacy_and_off.macos_daemon());
    }

    /// FR-141 P3 — the one-row guard's kill switch ships ON, built whole and
    /// from a file without the key; only an explicit `false` turns it off,
    /// and it is no claim about the daemon cards.
    #[test]
    fn the_reinstall_guard_is_on_until_turned_off() {
        assert!(SetupSettings::default().wizard_reinstall_guard);
        let absent: SetupSettings = toml::from_str("").expect("every key defaults");
        assert!(absent.wizard_reinstall_guard, "a file without the key");
        let off: SetupSettings = toml::from_str("wizard_reinstall_guard = false").unwrap();
        assert!(!off.wizard_reinstall_guard);
        assert!(!off.linux_daemon() && !off.macos_daemon() && !off.wizard_pairing);
    }

    /// FR-141 P2 — the one-row form is a claim about a released wizard: OFF
    /// built whole and from a file without the key, on only when set, and
    /// neither way does it touch the guard or the daemon cards.
    #[test]
    fn the_macos_one_row_form_is_off_until_turned_on() {
        assert!(!SetupSettings::default().wizard_macos_one_row);
        let absent: SetupSettings = toml::from_str("").expect("every key defaults");
        assert!(!absent.wizard_macos_one_row, "a file without the key");
        let on: SetupSettings = toml::from_str("wizard_macos_one_row = true").unwrap();
        assert!(on.wizard_macos_one_row);
        assert!(on.wizard_reinstall_guard, "the guard stays on");
        assert!(!on.macos_daemon(), "no claim about the macOS daemon card");
    }
}

#[cfg(test)]
mod growth_settings_tests {
    use super::GrowthSettings;

    /// FR-102 — the digest ships OFF, both where the settings are built whole
    /// and where a file leaves every key out; the routes ship ON; the
    /// recipient list and the hour read the way the hosted config writes them.
    #[test]
    fn the_digest_is_off_and_the_routes_are_on_by_default() {
        let d = GrowthSettings::default();
        assert!(d.enabled);
        assert!(!d.digest_enabled);
        assert_eq!(d.digest_hour(), 6);
        assert!(d.digest_recipients().is_empty());
        assert!(!d.purestat_configured());
        assert_eq!(d.purestat_url, "https://purestat.ai");
        let absent: GrowthSettings = toml::from_str("").expect("every key defaults");
        assert!(!absent.digest_enabled);
        assert!(absent.enabled);
        // P10 — the weekly roll-up and the alerts ship OFF too, and read
        // from a file as they do from the env.
        assert!(!d.weekly_enabled && !d.alerts);
        assert!(!absent.weekly_enabled && !absent.alerts);
        let p10: GrowthSettings = toml::from_str("weekly_enabled = true\nalerts = true").unwrap();
        assert!(p10.weekly_enabled && p10.alerts);
        // P3 — the fetch counters are on unless switched off; the switch
        // reads from a file as it does from the env.
        assert!(d.install_counters && absent.install_counters);
        let off: GrowthSettings = toml::from_str("install_counters = false").unwrap();
        assert!(!off.install_counters);
        // P3c — no internal network unless the operator names one; the
        // list is one string, as it arrives from the env.
        assert!(d.internal_networks.is_empty() && absent.internal_networks.is_empty());
        let lab: GrowthSettings =
            toml::from_str("internal_networks = \"203.0.113.0/24, 2001:db8::/32\"").unwrap();
        assert_eq!(lab.internal_networks, "203.0.113.0/24, 2001:db8::/32");
        // P7 — the GitHub puller reads the hosted repo by default and needs
        // no token for its counters; traffic needs one. A repo that is not
        // `owner/name` switches the puller off rather than build a path.
        assert_eq!(d.github_repo(), Some("gjovanov/roomler-ai"));
        assert_eq!(absent.github_repo(), Some("gjovanov/roomler-ai"));
        assert_eq!(d.github_api_url, "https://api.github.com");
        assert!(!d.github_traffic_configured());
        for bad in [
            "",
            "  ",
            "roomler-ai",
            "/x",
            "x/",
            "a/b/c",
            "a b/c",
            "a/../b",
            "a/..",
            "./b",
        ] {
            let s: GrowthSettings = toml::from_str(&format!("github_repo = {bad:?}")).unwrap();
            assert_eq!(s.github_repo(), None, "{bad:?}");
        }
        let gh: GrowthSettings =
            toml::from_str("github_repo = \" acme/site.io \"\ngithub_token = \"t\"").unwrap();
        assert_eq!(gh.github_repo(), Some("acme/site.io"));
        assert!(gh.github_traffic_configured());
        // P7 — the search pullers: the hosted property and site by default,
        // and nothing configured until a key is set.
        assert_eq!(d.search_console_site, "sc-domain:roomler.ai");
        assert_eq!(d.bing_site_url, "https://roomler.ai/");
        assert!(!d.search_console_configured() && !d.bing_configured());
        assert!(!absent.search_console_configured() && !absent.bing_configured());
        assert!(d.blog_feed_url.is_empty());
        let keyed: GrowthSettings =
            toml::from_str("search_console_key = \"{}\"\nbing_api_key = \"k\"").unwrap();
        assert!(keyed.search_console_configured() && keyed.bing_configured());
        // P3b — the wizard's opt-in diagnostics are accepted unless switched
        // off (the same reason as the counters: the rows are the server's
        // own, opt-in at the source, and name nobody).
        assert!(d.setup_diagnostics && absent.setup_diagnostics);
        let off: GrowthSettings = toml::from_str("setup_diagnostics = false").unwrap();
        assert!(!off.setup_diagnostics);
        let set: GrowthSettings = toml::from_str(
            "digest_enabled = true\ndigest_hour_utc = 7\ndigest_to = \" a@x.test, ,b@x.test \"\npurestat_api_key = \"k\"",
        )
        .unwrap();
        assert!(set.digest_enabled);
        assert_eq!(set.digest_hour(), 7);
        assert_eq!(set.digest_recipients(), vec!["a@x.test", "b@x.test"]);
        assert!(set.purestat_configured());
        let late: GrowthSettings = toml::from_str("digest_hour_utc = 25").unwrap();
        assert_eq!(late.digest_hour(), 6, "out of range reads as the default");
    }
}

#[cfg(test)]
mod relay_cost_file_tests {
    use super::RelayCosts;

    /// The shipped `config/relay-costs.toml` must actually parse into the
    /// struct, with every field populated.
    ///
    /// This exists because a mistyped key there fails *silently and safely*:
    /// serde leaves the field `None`, the surface renders "not priced", and
    /// nothing errors — so the deployment looks configured while quietly
    /// pricing nothing. That is the failure mode most likely to survive
    /// review, since the file reads correctly to a human.
    #[test]
    fn the_shipped_cost_file_parses_with_every_field_set() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/relay-costs.toml");
        let raw = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("{path}: {e} — the file is the single source of prices"));

        #[derive(serde::Deserialize)]
        struct Wrapper {
            relay_costs: RelayCosts,
        }
        let w: Wrapper = toml::from_str(&raw).expect("relay-costs.toml must be valid TOML");
        let c = w.relay_costs;

        assert!(
            c.currency.is_some(),
            "currency unset — figures would render bare"
        );
        assert!(
            c.derp_gb.is_some(),
            "derp_gb unset — the one meter we actually collect"
        );
        assert!(c.turn_gb.is_some(), "turn_gb unset");
        assert!(
            c.sfu_participant_hour.is_some(),
            "sfu_participant_hour unset"
        );
        // A zero cost is indistinguishable on screen from "free to serve", and
        // it is never what an operator means by filling this file in.
        assert!(c.derp_gb.unwrap() > 0.0);
        assert!(c.sfu_participant_hour.unwrap() > 0.0);
    }
}

/// #3840 — the default of `ROOMLER__REDIS__RESPONSE_TIMEOUT_MS` and
/// `ROOMLER__REDIS__CONNECTION_TIMEOUT_MS`: 3 s. The reasoning is in
/// `crates/core/src/ws/redis_conn.rs` and `docs/multi-pod-scale-out.md`.
fn redis_bound_ms() -> u64 {
    3000
}

/// #3952 — the default of `ROOMLER__REDIS__SUBSCRIBER_PROBE_MS`: 15 s. The
/// reasoning is in `crates/core/src/ws/sub_probe.rs` and
/// `docs/multi-pod-scale-out.md`.
fn redis_probe_ms() -> u64 {
    15_000
}

#[cfg(test)]
mod redis_bound_tests {
    use super::RedisSettings;

    /// A config that names only the URL (every deployment before #3840)
    /// gets both bounds at 3 s; 0 is accepted and means no bound.
    #[test]
    fn the_redis_bounds_default_to_3_s_and_take_0() {
        let s: RedisSettings =
            serde_json::from_value(serde_json::json!({ "url": "redis://r:6379" })).unwrap();
        assert_eq!(
            (s.response_timeout_ms, s.connection_timeout_ms),
            (3000, 3000)
        );
        let s: RedisSettings = serde_json::from_value(serde_json::json!({
            "url": "redis://r:6379", "response_timeout_ms": 0, "connection_timeout_ms": 0
        }))
        .unwrap();
        assert_eq!((s.response_timeout_ms, s.connection_timeout_ms), (0, 0));
    }

    /// #3952 — a config that names only the URL (every deployment before
    /// #3952) probes its subscribers every 15 s; 0 (off) and a value under the
    /// 1 s floor are taken as given here, and the floor is applied where the
    /// setting is used (`roomler_core::ws::sub_probe`).
    #[test]
    fn the_subscriber_probe_defaults_to_15_s_and_takes_0() {
        let s: RedisSettings =
            serde_json::from_value(serde_json::json!({ "url": "redis://r:6379" })).unwrap();
        assert_eq!(s.subscriber_probe_ms, 15_000);
        for given in [0u64, 500, 1000, 60_000] {
            let s: RedisSettings = serde_json::from_value(serde_json::json!({
                "url": "redis://r:6379", "subscriber_probe_ms": given
            }))
            .unwrap();
            assert_eq!(s.subscriber_probe_ms, given);
            assert_eq!(
                (s.response_timeout_ms, s.connection_timeout_ms),
                (3000, 3000),
                "the probe leaves #3840's bounds alone"
            );
        }
    }
}

#[cfg(test)]
mod tunnel_resume_tests {
    use super::RcSettings;

    /// FR-158 P2: the tunnel window is off unless a deployment names one.
    /// A guard: it holds before P2a's code and after it.
    #[test]
    fn the_tunnel_window_defaults_to_off() {
        assert_eq!(RcSettings::default().tunnel_resume_secs, 0);
        assert!(
            include_str!("settings.rs").contains(".set_default(\"rc.tunnel_resume_secs\", 0)"),
            "the loader names the default too"
        );
    }
}

#[cfg(test)]
mod update_wait_tests {
    use super::RcSettings;

    /// FR-156 P2a: a push carries its deadline unless a deployment turns the
    /// switch off, and the loader names the default too.
    #[test]
    fn the_push_deadline_is_on_by_default() {
        assert!(RcSettings::default().update_wait);
        assert!(
            include_str!("settings.rs").contains(".set_default(\"rc.update_wait\", true)"),
            "the loader names the default too"
        );
    }
}

#[cfg(test)]
mod ws_socket_budget_tests {
    use super::{
        WS_SOCKET_BUDGET_DEVICE_FLOOR, WS_SOCKET_BUDGET_PERSON_FLOOR, WS_SOCKET_BUDGET_RELAY_FLOOR,
        WS_SOCKET_BUDGET_RELAY_WAIT_FLOOR_SECS, WS_SOCKET_BUDGET_TUNNEL_CLIENT_FLOOR,
        WS_SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_FLOOR_SECS, WsSettings,
    };

    /// FR-162 P3: a device's number and wait on the relay are unset by
    /// default, so its relay sockets are counted and its wait ends none, and
    /// each value given is never under its floor.
    #[test]
    fn a_relays_number_and_wait_are_unset_by_default_and_keep_their_floors() {
        let read = |s: &WsSettings| (s.relay_waiting_at_most(), s.relay_wait_secs());
        assert_eq!(read(&WsSettings::default()), (None, None));
        let level_only: WsSettings =
            serde_json::from_value(serde_json::json!({ "socket_budget": "act" })).unwrap();
        assert_eq!(read(&level_only), (None, None));
        assert_eq!(WS_SOCKET_BUDGET_RELAY_FLOOR, 4);
        assert_eq!(WS_SOCKET_BUDGET_RELAY_WAIT_FLOOR_SECS, 15);
        for (given, read_as) in [(0usize, 4usize), (3, 4), (4, 4), (5, 5)] {
            let s: WsSettings =
                serde_json::from_value(serde_json::json!({ "socket_budget_relay": given }))
                    .unwrap();
            assert_eq!(read(&s), (Some(read_as), None), "given {given}");
        }
        for (given, read_as) in [(0u64, 15u64), (14, 15), (15, 15), (40, 40)] {
            let s: WsSettings = serde_json::from_value(
                serde_json::json!({ "socket_budget_relay_wait_secs": given }),
            )
            .unwrap();
            assert_eq!(read(&s), (None, Some(read_as)), "given {given}");
        }
    }

    /// FR-162 P3: a tunnel client's number and wait are unset by default, so
    /// its sockets are counted and its wait ends none, and each value given
    /// is never under its floor.
    #[test]
    fn a_tunnel_clients_number_and_wait_are_unset_by_default_and_keep_their_floors() {
        let unset = |s: &WsSettings| {
            (
                s.tunnel_client_waiting_at_most(),
                s.tunnel_client_wait_secs(),
            )
        };
        assert_eq!(unset(&WsSettings::default()), (None, None));
        let level_only: WsSettings =
            serde_json::from_value(serde_json::json!({ "socket_budget": "act" })).unwrap();
        assert_eq!(unset(&level_only), (None, None));
        assert_eq!(WS_SOCKET_BUDGET_TUNNEL_CLIENT_FLOOR, 8);
        assert_eq!(WS_SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_FLOOR_SECS, 15);
        for (given, read_as) in [(0u64, 8u64), (1, 8), (8, 8), (9, 9), (64, 64)] {
            let s: WsSettings =
                serde_json::from_value(serde_json::json!({ "socket_budget_tunnel_client": given }))
                    .unwrap();
            let n = usize::try_from(read_as).unwrap();
            assert_eq!(unset(&s), (Some(n), None), "given {given}");
        }
        for (given, read_as) in [(0u64, 15u64), (14, 15), (15, 15), (30, 30), (600, 600)] {
            let s: WsSettings = serde_json::from_value(
                serde_json::json!({ "socket_budget_tunnel_client_wait_secs": given }),
            )
            .unwrap();
            assert_eq!(unset(&s), (None, Some(read_as)), "given {given}");
        }
    }

    /// FR-162 P2: with no number a person's seats are only counted, and a
    /// number is never under its floor.
    #[test]
    fn a_persons_number_is_unset_by_default_and_keeps_its_floor() {
        assert_eq!(WsSettings::default().person_seats_at_most(), None);
        assert_eq!(WS_SOCKET_BUDGET_PERSON_FLOOR, 8);
        let level_only: WsSettings =
            serde_json::from_value(serde_json::json!({ "socket_budget": "act" })).unwrap();
        assert_eq!(level_only.person_seats_at_most(), None);
        let null: WsSettings =
            serde_json::from_value(serde_json::json!({ "socket_budget_person": null })).unwrap();
        assert_eq!(null.person_seats_at_most(), None);
        for (given, read_as) in [(0usize, 8usize), (1, 8), (8, 8), (9, 9), (64, 64)] {
            let s: WsSettings =
                serde_json::from_value(serde_json::json!({ "socket_budget_person": given }))
                    .unwrap();
            assert_eq!(s.person_seats_at_most(), Some(read_as), "given {given}");
            assert_eq!(s.device_waiting_at_most(), 4);
        }
    }

    /// FR-162: a deployment that names nothing counts sockets and ends none,
    /// and a device's number is never under its floor.
    #[test]
    fn an_absent_section_counts_and_a_devices_number_keeps_its_floor() {
        let absent = WsSettings::default();
        assert_eq!(absent.socket_budget, "shadow");
        assert_eq!(absent.device_waiting_at_most(), 4);
        assert_eq!(WS_SOCKET_BUDGET_DEVICE_FLOOR, 4);

        // A section that names one key keeps the other's default.
        let level_only: WsSettings =
            serde_json::from_value(serde_json::json!({ "socket_budget": "off" })).unwrap();
        assert_eq!(level_only.socket_budget, "off");
        assert_eq!(level_only.device_waiting_at_most(), 4);

        for (given, read_as) in [(0usize, 4usize), (1, 4), (4, 4), (5, 5), (64, 64)] {
            let s: WsSettings =
                serde_json::from_value(serde_json::json!({ "socket_budget_device": given }))
                    .unwrap();
            assert_eq!(s.device_waiting_at_most(), read_as, "given {given}");
            assert_eq!(s.socket_budget, "shadow");
        }
    }
}

#[cfg(test)]
mod agent_token_rotation_tests {
    use super::{RcSettings, Settings};
    use config::{Config, Map};

    /// FR-155 P1f: the token rotation is on wherever a default is written,
    /// with the generation check it needs (the fleet turns the rotation on
    /// only while both are). The struct's own default first.
    #[test]
    fn the_rotation_is_on_in_the_struct_default() {
        let rc = RcSettings::default();
        assert_eq!(
            (rc.agent_token_rotation, rc.token_generation_check),
            (true, true)
        );
    }

    /// The loader with no file and no variable: its own default.
    #[test]
    fn the_loader_with_no_source_turns_the_rotation_on() {
        let s = Settings::load_from(Config::builder()).expect("the defaults alone load");
        assert_eq!(
            (s.rc.agent_token_rotation, s.rc.token_generation_check),
            (true, true)
        );
    }

    /// An `[rc]` section that names only the keys with no serde default, and
    /// so omits the switch: the field's own default.
    #[test]
    fn a_section_that_omits_the_rotation_turns_it_on() {
        let rc: RcSettings = serde_json::from_value(serde_json::json!({
            "ws_rx_deadline_secs": 90,
            "ws_liveness_tick_secs": 30,
            "presence_batch_ms": 2000,
            "presence_sweep_secs": 30,
            "rehome_direction_guard_ms": 5000,
            "nudge_cooldown_secs": 60,
            "nudge_max_attempts": 3,
            "nudge_attempts_reset_secs": 600,
            "nudge_requester_throttle_ms": 5000,
            "tunnel_grace_secs": 0,
            "ephemeral_reaper_enabled": false,
            "ephemeral_reap_interval_secs": 60,
            "ephemeral_default_ttl_secs": 900
        }))
        .expect("the section loads");
        assert_eq!(
            (rc.agent_token_rotation, rc.token_generation_check),
            (true, true)
        );
    }

    /// The control, and the kill switch: the deployment's variable set to
    /// `false` turns the rotation off, and leaves the generation check on.
    #[test]
    fn the_variable_set_to_false_turns_the_rotation_off() {
        let vars = Map::from([(
            "ROOMLER__RC__AGENT_TOKEN_ROTATION".to_string(),
            "false".to_string(),
        )]);
        let s = Settings::load_from(
            Config::builder().add_source(Settings::environment().source(Some(vars))),
        )
        .expect("the defaults and the variable load");
        assert_eq!(
            (s.rc.agent_token_rotation, s.rc.token_generation_check),
            (false, true)
        );
    }
}

#[cfg(test)]
mod access_ends_tests {
    use super::{RcSettings, Settings};
    use config::{Config, File, FileFormat, Map};

    fn read(rc: &RcSettings) -> (bool, u64, bool) {
        (rc.access_ends, rc.access_recheck_secs, rc.access_bus_drop)
    }

    /// FR-163 — the ends are on, the re-check runs every 60 s, and the test
    /// seam is off, in the struct's default and in the loader's.
    #[test]
    fn the_ends_are_on_and_the_seam_is_off_by_default() {
        assert_eq!(read(&RcSettings::default()), (true, 60, false));
        let s = Settings::load_from(Config::builder()).expect("the defaults alone load");
        assert_eq!(read(&s.rc), (true, 60, false));
    }

    /// A deployment's variables and files set the kill switch and the
    /// period, and never the test seam: `access_bus_drop` is read from
    /// neither, and a source that names it still loads.
    #[test]
    fn a_deployment_sets_the_switch_and_the_period_and_never_the_seam() {
        let vars = Map::from([
            ("ROOMLER__RC__ACCESS_ENDS".to_string(), "false".to_string()),
            (
                "ROOMLER__RC__ACCESS_RECHECK_SECS".to_string(),
                "5".to_string(),
            ),
            (
                "ROOMLER__RC__ACCESS_BUS_DROP".to_string(),
                "true".to_string(),
            ),
        ]);
        let s = Settings::load_from(
            Config::builder().add_source(Settings::environment().source(Some(vars))),
        )
        .expect("the defaults and the variables load");
        assert_eq!(read(&s.rc), (false, 5, false));

        let file = "[rc]\naccess_ends = false\naccess_recheck_secs = 7\naccess_bus_drop = true\n";
        let s = Settings::load_from(
            Config::builder().add_source(File::from_str(file, FileFormat::Toml)),
        )
        .expect("the defaults and the file load");
        assert_eq!(read(&s.rc), (false, 7, false));
    }

    /// FR-163 P2 — the ends of Fleet RPC calls are on in the struct's default
    /// and in the loader's, and a deployment's variable or file turns them
    /// off without touching the switch of the session ends.
    #[test]
    fn the_device_ends_are_on_by_default_and_a_deployment_turns_them_off() {
        assert!(RcSettings::default().device_access_ends);
        let s = Settings::load_from(Config::builder()).expect("the defaults alone load");
        assert!(s.rc.device_access_ends);

        let vars = Map::from([(
            "ROOMLER__RC__DEVICE_ACCESS_ENDS".to_string(),
            "false".to_string(),
        )]);
        let s = Settings::load_from(
            Config::builder().add_source(Settings::environment().source(Some(vars))),
        )
        .expect("the defaults and the variable load");
        assert!(!s.rc.device_access_ends);
        assert!(s.rc.access_ends, "the session ends keep their own switch");

        let file = "[rc]\ndevice_access_ends = false\n";
        let s = Settings::load_from(
            Config::builder().add_source(File::from_str(file, FileFormat::Toml)),
        )
        .expect("the defaults and the file load");
        assert!(!s.rc.device_access_ends);
        assert!(s.rc.access_ends);
    }
}
