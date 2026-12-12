// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Roomler **LocalAPI** — the local control surface (P1: read-only).
//!
//! The unified daemon (`roomlerd`) will expose this over a local-only channel
//! (named pipe on Windows / unix socket elsewhere; ACL-authenticated — wired in
//! P1-cont) so thin clients — the CLI (`roomler`) and the desktop app (Roomler)
//! — can read live
//! node / peer / flow state without reaching into the daemon's internals. This
//! module is the **transport-agnostic protocol**: the request/response wire
//! types plus a pure [`handle`] dispatch over a [`LocalApiState`] snapshot. The
//! pipe listener + the daemon's `LocalApiState` impl (gathering real overlay /
//! tunnel / forward state) land in P1-cont; keeping the protocol pure here makes
//! it unit-testable with a mock and reusable by both the daemon and clients.
//!
//! Wire shape: newline-delimited JSON, adjacently tagged (`{"t":<verb>}` /
//! `{"t":<verb>,"d":<payload>}`) so a payload may be a struct OR a sequence.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::watch;

// FR-84 D5b — the device's own view of its org (the Devices page's grid and
// mesh), in its own file so the verbs' types don't sprawl through this one.
mod devices;
pub use devices::{
    DeviceRowLite, DevicesPage, DevicesQuery, DirectoryError, MeshAgentLite, MeshCenter,
    MeshEdgeEndLite, MeshEdgeLite, MeshNodeLite, MeshView,
};

// #1363 — MagicDNS's measured outcome and the words every client prints for
// it, in one place so the CLI and the companion cannot disagree.
mod dns_health;
pub use dns_health::{
    DNS_PROBE_EVERY_MAX_MS, DNS_PROBE_EVERY_MS, DNS_PROBE_LATE_MS, DnsHealth, DnsProbeOutcome,
    DnsProbeStatus, DnsUnreachedReason, LegacyDns,
};

/// How this node currently reaches a peer — the Tailscale-style connection
/// type shown per device in the UI. `Tunnel` is the userspace SOCKS/forward
/// path (used when a corp full-tunnel VPN captures the overlay's routes);
/// `Blocked` = a peer with no working carrier; `Offline` = not currently up.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionType {
    Direct,
    Relay,
    Tunnel,
    Blocked,
    Offline,
}

/// What kind of node the daemon is. It says nothing about the account the
/// process runs as: a per-user `roomlerd` is a full node and reports
/// `Service`. That account is [`NodeStatus::privileged`].
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DaemonMode {
    /// SYSTEM service — full node (can *be accessed* + *reach others*).
    Service,
    /// Unprivileged user session — *reach others* only, no admin.
    User,
}

/// P5 exit-node — this node's default-route-egress status (Tailscale "use exit
/// node"). Published by the overlay runtime so `roomler status` / the desktop can
/// show whether this node is routing its internet egress through a mesh peer and,
/// crucially, WHY it isn't when it's configured but not active — the split-tunnel
/// signal (S4): the client withholds default routing rather than self-wedge when
/// the exit peer is absent / uncarriered / unapproved, or a carrier-endpoint
/// exemption can't be pinned.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ExitNodeStatus {
    /// The configured exit-node selector (a peer name or node-id hex).
    pub selector: String,
    /// `true` when the split-default is installed — this node's internet egress
    /// currently routes through the exit peer.
    pub active: bool,
    /// Human-readable reason routing is NOT active while `active == false`
    /// (e.g. "exit node not visible in the mesh yet", "not an approved exit
    /// node", "carrier-endpoint exemption unavailable"). `None` when `active`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withheld_reason: Option<String>,
    /// P5/S3b — `true` when GLOBAL IPv6 egress ALSO routes through the exit. When
    /// `active` but this is `false`, v6 is fail-closed (blackholed, never leaked)
    /// — the exit is v6-incapable (e.g. Windows: WinNAT has no v6) or this host
    /// has no v6 uplink to exempt the coordination server. Defaults false for
    /// back-compat with a daemon/CLI that predates v6 egress.
    #[serde(default)]
    pub v6_active: bool,
    /// #3562 — why IPv6 is fail-closed while `active`: "the exit serves IPv4
    /// only" (the exit's own statement) or "no v6 uplink to exempt the
    /// coordination server" (this host's). `None` while `v6_active`, while not
    /// `active`, on a netstack node, and from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v6_withheld_reason: Option<String>,
    /// P5/S4b — `true` when the DEFAULT ("." catch-all) DNS namespace is steered
    /// through the exit, so every non-overlay query resolves from the exit's
    /// vantage (no DNS leak to the local ISP resolver). When `active` but this is
    /// `false`, DNS is NOT steered — the local overlay resolver failed to bind, or
    /// `resolvectl`/NRPT is unavailable — and queries may resolve via the local
    /// uplink; surfaced so it's never a SILENT leak. Defaults false for back-compat
    /// with a daemon/CLI that predates DNS steering.
    #[serde(default)]
    pub dns_steered: bool,
    /// FR-97 P0c-3 — `Some(port)` when this node runs the userspace netstack.
    /// It installs no OS routes, so the exit carries only what its SOCKS5
    /// front on `127.0.0.1:<port>` dials: IPv4 destinations, including names
    /// the SOCKS client resolves itself. Nothing else on the host uses the
    /// exit; the front refuses IPv6 destinations and resolves names only to
    /// overlay peers; no DNS is steered. Measured 2026-10-17 (FR-97 §8).
    /// `None` on an OS-TUN node, and from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socks5_port: Option<u16>,
}

/// FR-97 P3i — what the host's own firewall lets a mesh peer reach on this
/// node's overlay address.
///
/// Measured (FR-97 §8): carriers pass a host firewall, because hole-punched
/// and LAN-direct paths both ride conntrack, but the overlay adapter falls
/// under the firewall's default zone or default incoming policy, so a service
/// on the overlay address is refused unless the firewall admits it. The daemon
/// leaves the firewall to the host's owner and reports what governs the
/// adapter, so a refused connection has a stated cause.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct HostFirewallStatus {
    /// `firewalld` or `ufw`.
    pub kind: String,
    /// The overlay adapter this describes (`roomler0`).
    pub interface: String,
    /// firewalld: the zone that governs the adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    /// firewalld: the adapter is in no zone, so the default zone governs it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub zone_is_default: bool,
    /// Every inbound connection on the adapter is accepted: a zone whose
    /// target is `ACCEPT`, ufw allowing incoming by default, or a ufw rule
    /// open to anything on the adapter.
    pub admits_all: bool,
    /// Otherwise what it admits, as the firewall names it: firewalld services,
    /// ports, protocols and a count of rich rules; ufw's incoming ALLOW rules
    /// that apply to the adapter. Empty = nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admits: Vec<String>,
}

/// #2892 — the daemon a status's network fields come from, when they are not
/// its own ([`NodeStatus::network_from`]): a two-half Mac's root half, named so
/// a reader can tell "the machine's address, served by that daemon" from "this
/// daemon's address". Identity only — no address, no token.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct NetworkOrigin {
    /// The lending daemon's node id (hex).
    pub node_id: String,
    /// Its device name, as it reports it.
    pub name: String,
}

/// FR-55 P4 — the power keeper's posture, as `roomler status` shows it. The
/// leaf mirror of the server wire's `PowerBrief` (this crate depends on no
/// wire crate): the same three fields, the same omission rule.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PowerStatus {
    /// `never` · `on-ac` · `always`, as the keeper parsed `power_policy`.
    pub policy: String,
    /// `Some(true)` on mains, `Some(false)` on battery, `None` = cannot tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_ac: Option<bool>,
    /// The keeper holds the machine awake right now (the policy, or a live
    /// session).
    pub held: bool,
}

/// Snapshot of the local node.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct NodeStatus {
    pub node_id: String,
    pub name: String,
    pub version: String,
    pub mode: DaemonMode,
    /// The account the daemon process runs as: `Some(true)` = root or
    /// LocalSystem (a system install), `Some(false)` = the signed-in user (a
    /// per-user install). Before this field, `status` printed "SYSTEM" for
    /// every `Service` daemon, per-user ones included. Additive: `None` from
    /// an older daemon, and an older CLI ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privileged: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_ip: Option<String>,
    /// The node's *derived* overlay IPv6 (`fd72:6f6f:6d6c::<v4>`), published by
    /// the overlay runtime alongside the v4. Absent on a v4-only daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_ip6: Option<String>,
    /// #2892 — the daemon whose NETWORK these fields describe, when it is not
    /// this one. A Mac's per-user half runs no overlay node, so it answers
    /// `overlay_ip`, `overlay_ip6`, `exit_node` and `dns` with the ROOT half's
    /// (FR-97 P2h, `person_socket::with_machine_network`); before this field
    /// nothing on the wire said so, and `roomler status` printed the root
    /// half's address as this half's, above that half's own "overlay OFF"
    /// enrollments. `None` = every field is this daemon's own. Additive: a
    /// daemon that borrows nothing sends no key (its JSON is unchanged), an
    /// older daemon never sends it, an older CLI ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_from: Option<NetworkOrigin>,
    /// Connected to the coordination server.
    pub connected: bool,
    /// FR-55 P4 — this device's power posture: the standing `power_policy`,
    /// the power source, and whether the keeper holds the machine awake.
    /// What tells an operator, before it happens, whether this device will
    /// read "asleep by policy" when it sleeps. `None` from a daemon that
    /// predates the field, or whose keeper has not decided yet; an older CLI
    /// ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<PowerStatus>,
    /// FR-51 P4 — this daemon's PRIMARY enrollment is ephemeral: the server
    /// reaps the device after silence, and the daemon de-enrolls itself on a
    /// clean stop. Additive both ways: an older daemon omits it (⇒ false),
    /// an older CLI ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
    /// P5 exit-node routing status. `None` unless this node is configured as an
    /// exit-node CLIENT (`overlay_exit_node`). Backward-compatible (older CLIs
    /// ignore the extra field; a v4-only / non-exit daemon omits it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_node: Option<ExitNodeStatus>,
    /// FR-97 P0b — why this node offers no `/0` and no subnet route although
    /// it was configured to: the host cannot forward or NAT for the overlay.
    /// `None` = offering as configured (or nothing configured). Additive both
    /// ways: an older daemon omits it, an older CLI ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_offer_withheld: Option<String>,
    /// FR-97 P3i — what the host's own firewall lets a mesh peer reach on this
    /// node's overlay address, copied from [`OverlayView::host_firewall`].
    /// `None` when no firewalld or ufw is active (or the daemon cannot ask),
    /// and from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_firewall: Option<HostFirewallStatus>,
    /// S1b — the config file this daemon actually LOADED. Ends the desktop's
    /// guessing game about which of the per-user / machine-global copies is
    /// live (their resolution ladders disagreed for plain-SCM installs).
    /// Additive; absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    /// #3387 — this daemon is the signed-in person's own worker, which a
    /// machine-wide Windows service with SystemContext on runs as that person
    /// while the machine has no enrollment SYSTEM can open. Until Setup or
    /// `roomlerd enroll --machine-global` writes one, the lock and sign-in
    /// screens cannot be controlled. Additive both ways: a daemon that is not
    /// waiting, or predates the field, omits it (⇒ false); an older CLI
    /// ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting_for_machine_enrollment: bool,
    /// S2 — MagicDNS status, copied verbatim from [`OverlayView::dns`].
    /// `None` when the overlay is off, MagicDNS is off for the tenant, or
    /// the daemon predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns: Option<DnsStatus>,
    /// NAT-traversal — the outcome of this node's srflx (STUN) gather, copied
    /// verbatim from [`OverlayView::srflx`]. `None` from a daemon that predates
    /// the field or one with the overlay off. An **empty `candidates`** list is
    /// the fleet-health signal: this node cannot hole-punch, and every peer
    /// reads it as UDP-blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub srflx: Option<SrflxStatus>,
    /// C4 stage 1 — the standing warm TURN/UDP allocation's state, copied
    /// verbatim from [`OverlayView::warm_relay`]. `None` from a daemon that
    /// predates the feature or has `overlay_warm_relay` off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_relay: Option<WarmRelayStatus>,
    /// FR-33 — LAN prefixes this host owns an address in whose traffic the OS
    /// routes through ANOTHER interface (a corp-VPN split-prefix capture: LAN
    /// handshakes arrive, our replies leave through the VPN and die, and the
    /// LAN tier can never latch while it lasts). `None` from a daemon that
    /// predates the field or has the probe off; `Some(empty)` = probed,
    /// nothing captured — the two must stay distinguishable, or an old daemon
    /// would read as "clear".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_captures: Option<Vec<LanCaptureStatus>>,
    /// FR-33 — whether the capture probe is switched ON on this daemon
    /// (`overlay_lan_capture_probe`, built-in default on). `Some(false)` =
    /// the operator turned it off, so there is NO capture verdict: `why`
    /// cannot say `lan-captured` and the RC pill cannot name a VPN. Field
    /// 2026-09-04: with the probe off the daemon sent `lan_captures:
    /// Some(empty)` and `status` printed `clear` — the same word as a
    /// genuinely clear host, which is exactly the misreading FR-33 exists to
    /// prevent. Now the daemon sends `lan_captures: None` + this flag, so an
    /// old CLI prints nothing (the documented contract) and a new one prints
    /// `probe OFF`. `None` from a daemon that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_capture_probe: Option<bool>,
    /// FR-47 — the last overlay join the server REFUSED, if any. `None` means
    /// no refusal has been seen this daemon lifetime (or the daemon predates
    /// the field). See [`JoinRefusalStatus`] for why it is not cleared once a
    /// later join succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join_refusal: Option<JoinRefusalStatus>,
    /// B4 (overlay v3) — the measured netcheck capability vector + its age
    /// (`roomler netcheck`). `None` from a pre-B4 daemon or before the
    /// first measurement completes (~45 s after start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub netcheck: Option<NetcheckStatus>,
    /// Multi-org P1 — one row per enrollment (the primary first, then each
    /// `[[orgs]]` entry). Empty from a pre-multi-org daemon and omitted by a
    /// single-org one; the top-level scalar fields (`node_id` / `tenant_id`
    /// / `connected`) keep aliasing the PRIMARY enrollment so older tray /
    /// CLI builds render unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orgs: Vec<OrgStatus>,
    /// Multi-org v2 retirement evidence — cumulative compensation-layer
    /// PR-B1 — per-bound-direct-socket receive liveness, copied verbatim from
    /// [`OverlayView::direct_socks`]. A socket whose `rx_pkts` is frozen while
    /// peers punch its advertised endpoint is the 2026-08-10 wedge signature
    /// (bound, reader-less, Recv-Q pegged). Empty from older daemons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_socks: Vec<DirectSockStatus>,
    /// #32 — `(unrouted, backpressure)` inbound `/derp` frames the mux could not
    /// hand to a consumer, cumulative for this process. `None` from older daemons.
    ///
    /// `unrouted > 0` means a peer is relaying to us while we hold it on a
    /// different carrier — the demote-follow's input, and the first thing to read
    /// when a pair is dark after a network transition. `backpressure > 0` means a
    /// LIVE consumer stopped draining.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derp_inbound_drops: Option<(u64, u64)>,
    /// PR-B1 tripwire — direct-socket binds that walked off the stable base
    /// port this run (`tunnel_core::evidence::DIRECT_BIND_WALKS`). Nonzero on a
    /// host with a configured stable port = external squatter OR an
    /// in-process bind collision (bug signal). `None` from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_bind_walks: Option<u64>,
    /// A3 — peer endpoints adopted via WG-style roaming since daemon start
    /// (`tunnel_core::evidence::ROAM_ADOPTIONS`). A few is normal (symmetric-NAT
    /// mapping learned); a steadily climbing count is endpoint thrash. `None`
    /// from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roam_adoptions: Option<u64>,
    /// FR-68 — route-guard evidence, all cumulative since daemon start:
    /// `(evictions, sibling_spares, waves, forced_revalidations)`.
    ///
    /// Grouped because no single one of them means anything alone. The pair
    /// that carries the #1237 signal is evictions vs sibling spares: on a
    /// healthy multi-org host spares climb while evictions stay flat, and with
    /// `OVERLAY_SIBLING_EXEMPT=0` that inverts. ⚠️ There is deliberately no
    /// "sibling evictions" number — after #1246 such a row is spared, so the
    /// count would read zero whether the fix works or was reverted.
    ///
    /// `None` from daemons predating FR-68; on a non-Windows host the route
    /// guard is a no-op, so evictions and spares stay 0 honestly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_guard: Option<(u64, u64, u64, u64)>,
    /// #1282 — which ARM armed each route-defense wave: `(tick, event)`,
    /// cumulative.
    ///
    /// A SEPARATE field rather than two more slots on `route_guard`,
    /// deliberately: that tuple's shape already shipped in 0.4.58, and
    /// widening it would make a 0.4.58 CLI fail to parse a newer daemon's
    /// status — a mixed-version pair is the normal state during a fleet roll.
    /// Additive + `serde(default)` keeps both directions working.
    ///
    /// `route_guard.2 - (tick + event)` should be 0; anything else is a third
    /// caller of `run_defense_wave` that nobody attributed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_wave_arms: Option<(u64, u64)>,
    /// #1328 — times the route guard STOOD DOWN from a prefix it kept losing
    /// (`tunnel_core::evidence::ROUTE_YIELDS`), cumulative.
    ///
    /// Its own scalar for the same compatibility reason as `route_wave_arms`:
    /// both tuples above already shipped, and widening a released tuple breaks
    /// an older CLI's parse against a newer daemon — the normal state mid-roll.
    ///
    /// ⚠️ Read it WITH `route_guard.0`. Yields climbing while evictions go flat
    /// is the stand-down working; BOTH climbing means the backoff is being
    /// out-paced and the cooldown is too short for that competitor. Zero on a
    /// healthy host, and zero on every non-Windows host (the guard is a no-op).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_yields: Option<u64>,
    /// #1282 — TICK-arm waves an EVENT pulled forward
    /// (`tunnel_core::evidence::ROUTE_WAVES_PULLED`), cumulative.
    ///
    /// Its own scalar for the same compatibility reason as `route_wave_arms`.
    /// Read it against `route_wave_arms.0`: `pulled ≈ tick` is a guard whose
    /// own route writes keep re-arming it (the macOS and Windows 3 s loops of
    /// #1856 / #1282). `None` from daemons that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_wave_pulls: Option<u64>,
    /// C1 (disco) — out-of-tunnel carrier echoes this node ANSWERED
    /// (`tunnel_core::evidence::DISCO_ANSWERED`). Nonzero on every node is the C1
    /// field gate: the fleet can answer, so a prober may ship next. `None`
    /// from a daemon predating the responder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disco_answered: Option<u64>,
    /// FR-19 — this node's org-relay probe responder, or `None` when it is not
    /// running (the default: `relay_server_enabled` is opt-in).
    ///
    /// ⚠️ `None` and a running-but-idle responder are **different states** and
    /// must stay distinguishable. "No relay here" and "a relay that has
    /// answered nothing" lead to opposite next actions, and collapsing them is
    /// how FR-18's `dropped_stale` became unevaluable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_relay: Option<OrgRelayStatus>,
    // RETIRED-NAME-ANCHOR: names the retired prefixes this field exists to DETECT.
    // It is live compatibility, not history: delete the legacy arm in `node_env` and
    // this field has nothing left to report, so it goes with it. docs/fr/FR-46
    /// FR-46 (#1051) — full env-var names this daemon has actually READ through
    /// a RETIRED prefix since it started (`ROOMLER_NODE_*`), sorted and deduped.
    /// `None` from a daemon predating the field. Since FR-46 P2b `ROOMLER_AGENT_*`
    /// can never appear here — it is not read at all; see `retired_env_present`.
    ///
    /// This exists because the warning was write-only. `env::note_legacy_use`
    /// logs once per variable near startup, so a `roomler logs` tail on a
    /// long-running daemon cannot find it, and "does any host still depend on a
    /// retired name?" had to be answered by sweeping env vars and registries by
    /// hand — which under-reported twice: once to a `tail -1`, once because
    /// Windows drops EMPTY variables from a process env block while leaving
    /// them in the registry a future start will read.
    ///
    /// ⚠️ **`Some([])` means "nothing retired has been read YET", NOT "this
    /// host sets none."** Knobs are read lazily and some sit on a code path
    /// that has not run. The positive is authoritative; the negative is weak
    /// evidence — the same asymmetry as `ssh_activity`, and it must not be
    /// collapsed into "clean".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_env_uses: Option<Vec<String>>,
    /// FR-46 P2b — retired-prefix variables that are SET on this host and are
    /// NOT read by anything. `None` from a daemon predating the field.
    ///
    /// ⚠️ Distinct from [`Self::legacy_env_uses`], and folding the two together
    /// would lose the distinction that matters: that one is "a non-current
    /// prefix was READ" (rename it, something depends on it), this one is "a
    /// retired prefix EXISTS and was ignored" (the host was configured for a
    /// spelling the daemon no longer honours). Opposite actions.
    ///
    /// This exists because the alternative to reporting is silence: the read
    /// chain simply stops seeing the variable, the daemon starts fine, and the
    /// host quietly runs without a setting its operator believes is applied.
    /// Two fleet sweeps found exactly that shape — systemd drop-ins no package
    /// upgrade rewrites, and machine-wide registry values in no runbook.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_env_present: Option<Vec<String>>,
    /// FR-84 D3 — the process that answered. A client waiting out a restart
    /// ([`Request::RestartDaemon`]) must know the relaunched daemon from the
    /// one that accepted: the old process keeps answering for a moment after
    /// it says yes, and "reachable" alone would read that as "back". `None`
    /// from a daemon that predates the field. See [`DaemonInstance`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// FR-84 D3 — when this daemon process started (unix ms). With `pid` it
    /// names the PROCESS, not just a number: Windows can hand a PID freed a
    /// moment ago to the very next process — which, after a restart, is the
    /// relaunched daemon itself. `None` from a daemon that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    /// FR-84 D4 — where a file dropped onto a remote-control session would
    /// land RIGHT NOW: the configured `files_dir` (validated for this
    /// daemon's identity and the active user, `~` expanded) when it passes,
    /// else the default ladder (the active user's Downloads). `None` from a
    /// daemon that predates the field. The Overview shows it next to
    /// "Change…" / "Use default".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_dir: Option<String>,
    /// #3164 — the two macOS grants as THIS daemon process holds them, for the
    /// menu-bar app's permission card. That card used to ask TCC about its own
    /// process (`ai.roomler.agent-tray`), so it never saw the agent's grants:
    /// it kept asking for both after the person had granted them, and its
    /// Grant button registered the menu-bar app itself in the pane (the
    /// "Roomler" entry that changes nothing). `None` off macOS, from a daemon
    /// with no GUI session (a Mac's root half), and from an older daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macos_grants: Option<MacosGrants>,
    /// FR-67 P3 — what the most recent install attempt came to, as the
    /// post-install watcher left it in `<log_dir>/last-install.json`
    /// ([`LastInstallStatus`]). Read from disk on every answer, so a verdict
    /// written after this daemon started (Windows: the new service starts
    /// while the watcher still waits on msiexec) shows up without a restart.
    ///
    /// ⚠️ Three states must stay apart, and they do by construction: `None`
    /// is a daemon that predates the field and cannot say; `Some` with
    /// [`LastInstallStatus::ABSENT`] is a daemon with no record (its updater
    /// has installed nothing); `Some` with [`LastInstallStatus::IN_PROGRESS`]
    /// is a record whose verdict never came — the bug FR-67 exists for.
    /// Collapsing any two of them recreates that bug one layer up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_install: Option<LastInstallStatus>,
    /// FR-43 P3c — the GUI worker a Mac's root daemon supervises, as the
    /// delegation channel sees it. What `roomlerd one-row` verifies after its
    /// restart. `None` off macOS, from the worker itself, and from an older
    /// daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gui_worker: Option<GuiWorkerStatus>,
    /// #3781 — the desktop companion (tray) beside this Windows daemon is too
    /// old to connect to it. Since #3760 the pipe gives an interactive user
    /// only the exact open a tray from [`CompanionTooOld::minimum`] on makes
    /// (#3742), and a daemon that runs elevated or as SYSTEM owns its pipe, so
    /// the person's tray reaches it through that entry alone.
    ///
    /// From a daemon that has the field, absent means fine or not applicable,
    /// never unknown: the tray connects, there is none, this daemon runs as the
    /// person (the pipe's owner, whose own tray still connects), or this is not
    /// Windows. A tray whose version nobody can vouch for is reported, with
    /// `installed` absent. A daemon that predates the field never sends it, and
    /// an older CLI ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_too_old: Option<CompanionTooOld>,
    /// #4591 — the overlay's v4 blocks this daemon's remote-desktop filters
    /// hold (`tunnel_core::overlay_footprint::v4_cidrs`), as CIDRs
    /// (`100.65.4.0/22`): every block of every org its overlay routes, or what
    /// a daemon that runs no overlay was handed. Always this daemon's OWN, never
    /// lent (`network_from` does not cover it).
    ///
    /// A two-row Mac's per-user half runs no overlay and has no channel from
    /// its root half's daemon, so it asks the root half's person socket for
    /// this status and records these blocks (`person_socket::footprint_feed`);
    /// its sessions with `rc_overlay` off then keep the machine's mesh out.
    ///
    /// Additive: a daemon with no blocks sends no key, and an older reader
    /// skips the key. Empty is "no overlay yet" or "a daemon older than the
    /// field", which a reader cannot tell apart: that half then records the
    /// daemon's `overlay_ip` as a `/32` instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlay_v4_blocks: Vec<String>,
}

/// #3781 — what [`NodeStatus::companion_too_old`] reports.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct CompanionTooOld {
    /// The tray's version, as the marker the daemon writes beside it on every
    /// refresh names it. `None` = no marker, or one that does not read as a
    /// version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed: Option<String>,
    /// The oldest tray this daemon accepts.
    pub minimum: String,
    /// The machine-wide `Roomler` service refreshes the tray, not this
    /// process: its tries are in `roomler logs --source service`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_service: bool,
    /// #3814 — `ROOMLERD_COMPANION_SYNC=0` is set where the refresh runs, so
    /// the tray is replaced only at a start and never retried. `false` is
    /// left out, so a status without the switch reads as before. A daemon
    /// that predates the field never sends it, and an older CLI ignores it:
    /// both print the retry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retry_off: bool,
}

/// FR-43 P3c — what [`NodeStatus::gui_worker`] reports.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct GuiWorkerStatus {
    /// A worker holds the delegation channel.
    pub attached: bool,
    /// The permission words it announced (`screen-capture`, `input`), which
    /// are the ones the device's row advertises (FR-43 P2c). `None` until it
    /// has sent its caps, and again once it detaches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Vec<String>>,
    /// The daemon runs with `macos_one_row`: its worker holds no enrollment.
    #[serde(default)]
    pub one_row: bool,
    /// FR-157 P1 (D5) — the screen worker's state as the device's row says
    /// it (`AgentCaps.gui_worker.state`): `unsupervised` · `attached` ·
    /// `not-attached`. Built by the function that builds the row's word, so
    /// the host and the server never disagree. `None` from a daemon older
    /// than P1, and an older CLI ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// FR-157 P1 (D5) — with `not-attached`, why: `no-console-user` ·
    /// `launchd-owns` · `starting` · `gave-up` · `supervisor-off`. The row's
    /// `reason`, from the same function.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// #3164 — what [`NodeStatus::macos_grants`] reports.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacosGrants {
    /// Screen Recording, as this process can use it. macOS applies a new grant
    /// to a freshly started process only, so this stays `false` after the
    /// person turns it on, until the daemon restarts.
    pub screen_recording: bool,
    /// Accessibility, read live: a grant shows here at once, and input works
    /// from the next event without a restart.
    pub accessibility: bool,
}

/// FR-67 P3 — the post-install watcher's record of the most recent install
/// attempt (`<log_dir>/last-install.json`), as the daemon reads it back.
///
/// The watcher (`roomlerd post-install-watch`, spawned by the updater beside
/// the installer) writes the record; until P3 nothing read it, on any
/// platform. `status` is one of the words below, spelled exactly as the file
/// and the watcher's own `post-install verdict:` log line spell them, so one
/// grep finds all three surfaces:
///
/// | word | meaning |
/// |---|---|
/// | `Absent` | no record: this daemon's updater has installed nothing yet, or the record sits in another process role's log dir — `path` says where this one looked |
/// | `InProgress` | the watcher wrote its opening line and no verdict. Younger than [`Self::STALE_AFTER_SECS`], a watcher still at work (on Windows the new service starts while it still waits on msiexec). Older, an install that never reported: the watcher was killed first |
/// | `SucceededVerified` | the installer exited 0 and the new binary's `--version` answered `expected_version` |
/// | `SucceededUnverified` | the installer exited 0 but the version probe did not confirm it; `note` says what it saw |
/// | `InstallerFailed` | the installer exited non-zero (`installer_exit_code`) |
/// | `Timeout` | the installer did not exit within the watcher's budget (on Windows, not after the kill-and-retry either) |
/// | `WatcherStopped` | nothing wrote a verdict in the watcher's whole life, and the daemon that settled the record is not the version it was for (#3302) |
/// | `Unreadable` | a file is there and does not parse; `note` carries the error |
///
/// Additive everywhere: a daemon that predates it sends no key, an older
/// client ignores it. A word this client does not know is a newer daemon's
/// and is shown as it is, never an error.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LastInstallStatus {
    pub status: String,
    /// The release the install was for (`agent-v0.4.172`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<String>,
    /// What the new binary's `--version` printed, when the probe ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_binary_version: Option<String>,
    /// When the watcher started, unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_unix: Option<u64>,
    /// When it wrote its verdict, unix seconds; unset while `InProgress`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer_exit_code: Option<i32>,
    /// The watcher's own note on the verdict; for `Unreadable`, the error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The file this answer was read from, or looked for. `None` when the
    /// daemon resolved no log dir at all (a checkout run with no home).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// FR-150 P1b — a Windows per-user daemon after the install, as the
    /// watcher found it and brought it back ([`InstallDaemon`]). `None` from a
    /// watcher that predates P1b, and on every other flavour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon: Option<InstallDaemon>,
}

/// FR-150 P1b — the post-install watcher's last act on a Windows per-user
/// device: whether a daemon runs once the verdict is written, how it came
/// back, and what each rung of the relaunch answered. The verdict words are
/// unchanged: an install that went through and left no daemon is
/// `SucceededVerified` with `running: false` here (#3507).
///
/// Additive in `last-install.json` and on this wire: a watcher before P1b
/// writes no key, an older client ignores it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct InstallDaemon {
    /// A daemon for this config holds its stop event: it runs.
    pub running: bool,
    /// How it came back, when it did, in [`Self::BY_THE_TASK`]'s words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<String>,
    /// Each rung the watcher took and its answer, in order. Empty when the
    /// daemon came back by itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rungs: Vec<String>,
}

impl InstallDaemon {
    /// The install's own registration started it: the task's one-shot.
    pub const BY_THE_TASK: &'static str = "by the task";
    /// `service start`, a `/Run` of the account's task, started it.
    pub const STARTED_THROUGH_THE_TASK: &'static str = "started through the task";
    /// `service install` registered the task again, and its start started it.
    pub const AFTER_THE_TASK_WAS_REGISTERED_AGAIN: &'static str =
        "after the task was registered again";
    /// The watcher started the launcher itself: the daemon runs outside its
    /// task, which `rungs` says could not start it (D2).
    pub const OUTSIDE_ITS_TASK: &'static str = "outside its task";
}

impl LastInstallStatus {
    pub const ABSENT: &'static str = "Absent";
    pub const IN_PROGRESS: &'static str = "InProgress";
    pub const SUCCEEDED_VERIFIED: &'static str = "SucceededVerified";
    pub const SUCCEEDED_UNVERIFIED: &'static str = "SucceededUnverified";
    pub const INSTALLER_FAILED: &'static str = "InstallerFailed";
    pub const TIMEOUT: &'static str = "Timeout";
    pub const WATCHER_STOPPED: &'static str = "WatcherStopped";
    pub const UNREADABLE: &'static str = "Unreadable";

    /// An `InProgress` record older than this never got its verdict. The
    /// watcher's whole life is bounded: 10 min on the installer (twice on a
    /// Windows wedge retry), 2 min settling the Windows service. Nothing is
    /// still writing a record this old.
    pub const STALE_AFTER_SECS: u64 = 25 * 60;

    /// A record with no verdict yet — fresh or stale alike.
    pub fn in_progress(&self) -> bool {
        self.status == Self::IN_PROGRESS
    }

    /// `InProgress`, and old enough that no watcher can still be at work on
    /// it: the install never reported. A record with no start time cannot be
    /// fresh, so it counts as never reported too.
    pub fn never_reported(&self, now_unix: u64) -> bool {
        self.in_progress()
            && self
                .started_unix
                .is_none_or(|s| now_unix.saturating_sub(s) >= Self::STALE_AFTER_SECS)
    }

    /// The one outcome nobody needs to look at.
    pub fn is_verified_success(&self) -> bool {
        self.status == Self::SUCCEEDED_VERIFIED
    }
}

/// FR-19 — the org-relay probe responder's live state (see
/// [`NodeStatus::org_relay`]).
///
/// This exists because the log was not enough in the field: the responder
/// summarises its counters every 300 s **and sleeps before the first report**,
/// so a freshly restarted relay is unreadable for five minutes — exactly the
/// window in which someone is asking "is it working?". Reading it out of
/// `roomler status` answers that immediately.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct OrgRelayStatus {
    /// The bound `ip:port`.
    ///
    /// ⚠️ Present means **bound**, which is NOT the same as reachable. A
    /// coturn-style DNAT can consume the port in `PREROUTING` while the socket
    /// sees nothing and `ss -ulnp` shows it free — measured on mars, where that
    /// confound nearly inverted FR-19's port decision. `answered > 0` is the
    /// evidence of reachability; this field is only evidence of a listener.
    pub listening: String,
    /// Probes answered since start.
    pub answered: u64,
    /// Datagrams refused for not being org-relay shaped at all.
    pub refused_not_shaped: u64,
    /// Org-relay shaped, but not a probe (wrong length, or a data frame).
    pub refused_not_probe: u64,
    /// Refused because the source had spent its per-window allowance.
    ///
    /// One counter per refusal REASON rather than a single "refused", because
    /// during a flood the reason is the whole diagnostic: an attack and a
    /// misconfigured peer look identical in a total.
    pub refused_rate_limited: u64,
}

/// PR-B1 — one bound direct socket's receive liveness (plane or per-device
/// demux). See [`NodeStatus::direct_socks`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DirectSockStatus {
    /// The socket's bound `ip:port` (the wildcard public dialer is labeled).
    pub local: String,
    /// Datagrams the owning recv loop actually READ (cumulative since bind).
    pub rx_pkts: u64,
    /// Seconds since the last read datagram; `None` = never read one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rx_age_s: Option<u64>,
}

/// Multi-org P1 — one enrollment's live state (see [`NodeStatus::orgs`]).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct OrgStatus {
    /// `primary` for the scalar identity, else the `[[orgs]]` label.
    pub label: String,
    pub server_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    /// This org's server-assigned agent id (hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    pub primary: bool,
    /// Config-level soft-enable; a disabled org has no supervised WS loop.
    pub enabled: bool,
    /// This org's signaling WS is currently established.
    pub connected: bool,
    /// The org's supervisor stopped permanently this run (server goodbye /
    /// duplicate-instance escalation). Cleared by a daemon restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_error: Option<String>,
    /// `rc:agent.update` pushes ignored on this org's WS because only the
    /// primary enrollment may drive the machine-wide self-updater.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub updates_ignored: u32,
    /// FR-49 — this enrollment's overlay participation: `off` | `netstack` |
    /// `tun` (`OrgOverlayMode::wire`).
    ///
    /// ⚠️ **Empty means "this daemon does not report it", NOT "off".** A
    /// secondary org defaults to `off` and its WS still connects, so an org
    /// with no mesh was indistinguishable from a healthy one on every surface
    /// an operator has — which is the whole reason this field exists. Rendering
    /// an absent value as `off` would put that same lie back, one layer up, and
    /// it is the identical trap to an absent age reading as 0 ms.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub overlay_mode: String,
    /// FR-103 — when the agent token this enrollment uses now expires (unix
    /// seconds), read from the token itself, so it moves when the daemon
    /// renews it. Absent = a daemon older than FR-103, or a token with no
    /// readable expiry: "not reported", never "does not expire".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_expires_at: Option<i64>,
    /// FR-155 P3 — where this enrollment's credentials stand against the re-key root's
    /// daemon carries after a one-row conversion, as its record reads when `Status` is asked.
    /// Absent = "not reported": a daemon older than P3-2, one that carries no re-key (any
    /// daemon but a Mac's root daemon), a record that does not read, or nothing recorded
    /// before the loop's first look. Never read as `current`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<Credentials>,
}

/// FR-155 P3 — where one enrollment's credentials stand against the re-key
/// root's daemon carries after a one-row conversion.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Credentials {
    /// Nothing is left to do: no re-key is recorded for the enrollment, or
    /// its new credentials are in root's file.
    Current,
    /// Recorded, or asked for, and not in root's file yet.
    RekeyPending,
    /// The server answered the request 401.
    RekeyRefused,
    /// A word this reader does not know: a newer daemon's. A daemon never
    /// produces it.
    #[serde(other)]
    Unknown,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// S2 — the MagicDNS state the overlay runtime publishes: what the
/// desktop's DNS section and `roomler status` render. Tenant-level
/// domain administration stays server-side (web admin); these are the
/// per-node facts.
///
/// #1363 — read it through [`DnsStatus::health`], never field by field:
/// `resolver_bound` and `os_steer_active` record attempts, and only `probe`
/// records whether the OS actually reaches the resolver.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DnsStatus {
    /// The magic domain in effect (e.g. `tenant.roomler.net`).
    pub magic_domain: String,
    /// The local resolver holds `<overlay-ip>:53` (the split-DNS target)
    /// right now. #1363: it follows the resolver for the whole session, so a
    /// resolver that lost its socket and is rebinding reads `false`.
    pub resolver_bound: bool,
    /// The OS steer for the magic domain was WRITTEN (Windows: the NRPT rule
    /// was added; reverted on daemon exit). Not evidence that it is in
    /// effect: a policy-managed NRPT discards a written rule (#1363).
    pub os_steer_active: bool,
    /// Upstream resolver non-overlay queries forward to.
    pub upstream: String,
    /// AAAA (derived overlay IPv6) answers are enabled.
    pub answer_aaaa: bool,
    /// FR-97 P3h — the steer is in place, but this host's own resolver never
    /// asks it, and this says where it asks instead. Linux only: the steer
    /// lives in systemd-resolved, so it is bypassed when nsswitch has no
    /// `resolve` and `/etc/resolv.conf` does not name resolved's stub (WSL's
    /// generated file, a static one). `None` from an older daemon too, so
    /// nothing is claimed that was never measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_steer_bypassed: Option<String>,
    /// #1363 — the measured outcome: what the OS made of
    /// `_roomler-probe.<magic domain>` and when. `None` from a daemon that
    /// predates the measurement; its clients then print today's words and
    /// never claim the resolver answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<DnsProbeStatus>,
    /// #1363 — FR-72 P6's hosts-file rung is serving the names (the OS DNS
    /// path was measured not to reach the resolver).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hosts_fallback: bool,
}

/// NAT-traversal: the outcome of this node's server-reflexive (STUN) gather.
///
/// Exists because the srflx tier failed **fleet-wide and silently** for an
/// unknown period (2026-08-06: coturn emitted its UDP replies with `TTL=1`, so
/// every forwarded reply was dropped before the FORWARD chain). Both failure
/// paths logged at `debug!`, so nothing above DEBUG ever said a word — while
/// every pair in the mesh silently degraded to the DERP carrier, its slowest
/// tier. An empty `candidates` here is the single most useful number for
/// "why is everything on relay?".
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct SrflxStatus {
    /// Public `ip:port` candidates STUN reported for our direct sockets.
    /// **Empty = the whole srflx tier is dead on this node**: no hole-punch,
    /// and every peer reads us as UDP-blocked.
    #[serde(default)]
    pub candidates: Vec<String>,
    /// The STUN server actually queried, once resolved. `None` = none of the
    /// netmap's `stun_urls` resolved to a usable v4 endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stun_server: Option<String>,
    /// Our probed NAT class — `cone` (hole-punchable) / `symmetric` /
    /// `None` = unclassified (the punch is still attempted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nat: Option<String>,
    /// R2 — the mapping was gathered via the wildcard public-dial socket
    /// (full-tunnel VPN egress rescue: every LAN-bound vantage was dead and
    /// the captured default route answered). Punches ride the tunnel path.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub via_public_dial: bool,
    /// Why the gather produced nothing, when it produced nothing. `None` on
    /// success. Rendered verbatim by `roomler status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl SrflxStatus {
    /// Did the srflx tier come up at all?
    pub fn is_healthy(&self) -> bool {
        !self.candidates.is_empty()
    }
}

/// B4 (overlay v3) — the measured netcheck capability vector as surfaced by
/// `roomler netcheck`: what selection actually keys on, plus the
/// measurement's age (fresh under 60 min; stale vectors are treated as
/// absent by every consumer).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct NetcheckStatus {
    /// The srflx gather found a public mapping.
    pub stun_udp: bool,
    /// Raw UDP reaches coturn's relay band, measured over the exact
    /// single-relay dialer path. `None` = could not be measured (no creds /
    /// no srflx to permit) — absence of measurement is never evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_band_udp: Option<bool>,
    /// The central `/derp` WS is up + registered (the floor's health).
    pub derp_ws_ok: bool,
    /// Probed NAT class (`cone` / `symmetric`), when typed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nat: Option<String>,
    /// Seconds since the vector was measured.
    pub age_s: u64,
}

/// C4 stage 1 — the standing warm TURN/UDP allocation (measurement-only:
/// nothing routes over it yet). Exists so a VPN transition's effect on the
/// grandfathered relay flow is READABLE — "the allocation survived the VPN
/// connect" must be a status line, not log archaeology.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct WarmRelayStatus {
    /// `live` | `none` | `lost`. `none` = never established this run (or
    /// re-establish pending); `lost` = it existed and a probe/allocation
    /// failure ended it (see `detail`).
    pub state: String,
    /// The allocation's relayed transport address (`worker-ip:port`) —
    /// the future rendezvous `R`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relayed: Option<String>,
    /// C4 stage 2 — which transport the warm leg rides: `udp` (the
    /// grandfather-measurable flavor) or `tls` (TURNS/TCP:443 — the
    /// strict-corp fallback that survives a VPN capture). `None` from a
    /// pre-stage-2 daemon or while nothing is live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flavor: Option<String>,
    /// Seconds since the allocation was established.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_s: Option<u64>,
    /// Seconds until the ephemeral credentials expire (negative = past
    /// due; stage 1 re-establishes fresh rather than re-allocating on the
    /// same socket, so expiry on a UDP-blocked network means `lost`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cred_expiry_in_s: Option<i64>,
    /// Seconds since the last successful liveness probe (a 1-byte
    /// permission assert through the allocation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_probe_ok_s: Option<u64>,
    /// Why `none`/`lost`, when known. Rendered verbatim by `roomler status`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// A peer device as this node currently sees it.
// NOTE: no `Eq` — `PeerWhy` carries the selector's f64 scores, and rounding
// them to keep `Eq` would make the diagnostic lie about the numbers the
// selector actually used. Nothing compares `PeerInfo` for total equality.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PeerInfo {
    pub node_id: String,
    pub name: String,
    /// Multi-org — the label of the org this peer belongs to (the `[[orgs]]`
    /// label, or `primary`). A device in N orgs runs N overlay engines with
    /// DISJOINT peer sets and disjoint address spaces, so a flat peer list is
    /// ambiguous: two orgs can each hold a peer named the same, and the same
    /// physical host appears once per shared org under different overlay IPs.
    ///
    /// Empty for a single-org device and for a daemon older than the field
    /// (`#[serde(default)]` — an older CLI renders its flat table unchanged).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub org: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_ip: Option<String>,
    /// The peer's *derived* overlay IPv6 (`fd72:6f6f:6d6c::<their-v4>`),
    /// published by the overlay runtime alongside the v4.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_ip6: Option<String>,
    pub online: bool,
    pub connection: ConnectionType,
    /// P8-cosmetics — a make-before-break direct-upgrade probe is currently in
    /// flight for this (relay-carried) peer: the CLI renders `upgrading`
    /// instead of `relay`, so a snapshot taken mid-transition reads as what it
    /// is rather than contradicting observed latency. `false` from older
    /// daemons (serde default) and for non-relay peers.
    #[serde(default)]
    pub upgrading: bool,
    /// rc.275 honesty — the carrier is installed but SILENTLY ONE-WAY (no
    /// completed WG handshake past the warm-up grace, or the one-way strike
    /// counter accumulating). The CLI renders `stalled` instead of a
    /// healthy-looking `direct`/`relay`. `#[serde(default)]` — absent from a
    /// pre-rc.275 daemon ⇒ `false` (wire-compatible both ways).
    #[serde(default)]
    pub stalled: bool,
    /// Which relay this peer's carrier rides, when relayed: `turn` | `derp`.
    ///
    /// A bare `relay` in the CONN column could not distinguish a 52 ms coturn
    /// hop from a 175 ms DERP one, nor a healthy PoP from a DEAD one — on
    /// 2026-08-12 a coturn worker was down for 90 minutes while agents
    /// crash-looped and this column said only "relay". Empty for direct peers
    /// and for daemons older than the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_kind: Option<String>,
    /// How that relay is reached: `udp` | `tcp`. Load-bearing for latency
    /// expectations, and for corporate paths where only 443/TCP survives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_transport: Option<String>,
    /// The relay server / PoP, when the carrier knows it (`host:port`). This
    /// is what you would check `kubectl -n coturn get pods` against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_ms: Option<u64>,
    /// The `agents._id` (hex) backing this peer, when it's an agent node
    /// (P3b-3). Carried from the netmap so the daemon can join this peer to a
    /// daemon-originated tunnel flow (keyed by agent id) and label it
    /// `ConnectionType::Tunnel`. `None` for a tunnel-client node / pre-P3b-3
    /// runtime. Not a display column — a join key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// rc.187 — for a RELAY peer: our own coturn-relayed address and the peer's
    /// relayed address we dial (both `host:port`). `None` for direct/blocked/
    /// offline. Lets `peers --json` show which coturn worker each end pinned —
    /// same-worker (the two IPs match) vs cross-worker — without a debug-log hunt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_local: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_dst: Option<String>,
    /// rc.276 diagnostics — the installed carrier's forensic snapshot (which
    /// flow each peer rides + whether it actually works), for `peers --json`
    /// only. `None` for a peer with no installed carrier or from a pre-rc.276
    /// daemon (wire-compatible both ways).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debug: Option<PeerCarrierDebug>,
    /// F — the path decision for this peer, in readable form
    /// (`roomler why <peer>`). Always populated by a current daemon; `None`
    /// from an older one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<PeerWhy>,
    /// A — what the disco prober measures for this peer's path(s). Empty when
    /// the prober is off, or before it has issued a round.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<PathProbe>,
    /// #4367 — set while THIS device's control socket for the peer's org is
    /// down and its mesh still holds the peer. The row is then the data
    /// plane's last known: `connection`, `stalled`, `rtt_ms` and
    /// `last_seen_ms` stay live (the WireGuard side keeps measuring), and
    /// `online` is the control plane's last word from before the loss.
    ///
    /// `None` while the socket is up, and from a daemon older than the field,
    /// which listed no peer at all during an outage. An older CLI ignores the
    /// key and prints the kept rows as it always printed rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_down: Option<ControlDown>,
}

/// #4367 — the mark on a peer listed while this device's control socket for
/// the peer's org is down ([`PeerInfo::control_down`]). Its presence is the
/// mark; the time is what the daemon knows about it.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ControlDown {
    /// Unix ms when this device lost that control socket. The control plane's
    /// last frame came at most the socket's receive deadline before it.
    /// `None` when the daemon cannot say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
}

/// A — the disco prober's measurement of one path to this peer (C2).
///
/// Measurement ONLY: nothing in the selector reads this. It is here so an
/// operator (and `roomler why`) can see what the path actually does next to
/// the decision the selector made about it — the two disagreeing is the
/// interesting case, and until now the measurement was visible only in a
/// 5-minute digest log line.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PathProbe {
    /// The remote endpoint probed (`host:port`).
    pub dst: String,
    /// Windowed loss 0.0..=1.0. `None` until enough rounds to judge — an
    /// UNMEASURED path must never read as a bad one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loss: Option<f64>,
    /// Smoothed round-trip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<f64>,
    /// 95th percentile of the raw window — the EWMA above smooths spikes away
    /// by design, and spikes are what make a path feel bad.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_p95_ms: Option<f64>,
    /// Worst raw round-trip in the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtt_max_ms: Option<f64>,
}

/// F — why this peer sits on the tier it sits on (`roomler why <peer>`).
///
/// Populated on every view publish, like [`PeerCarrierDebug`], rather than
/// computed on demand: an incident capture is usually a `peers --json` taken
/// at the time, and the explanation is worth far more inside that snapshot
/// than in a command someone had to know to run while the fault was live.
///
/// `None` from a daemon older than the field (`#[serde(default)]`, wire
/// compatible both ways).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PeerWhy {
    /// LAN, public, srflx, relay — already in ladder order.
    pub tiers: Vec<TierWhy>,
    /// Seconds left on the demote-follow hold-down, if open. While this is
    /// set, EVERY direct tier is ineligible regardless of its own health —
    /// the peer is relaying to us, so we follow it rather than fight it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relayed_instead_s: Option<u64>,
    /// Consecutive demote-follows inside the memory window — the rung of the
    /// escalation ladder. A climbing value is the signature of a pair whose
    /// two ends persistently disagree about the path, which is a different
    /// problem from a path that is simply bad.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub relayed_instead_strikes: u32,
    /// Seconds left on the server's forced-DERP pin, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forced_derp_s: Option<u64>,
    /// A direct-upgrade probe is in flight on this tier right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probing: Option<String>,
}

/// One tier's row in [`PeerWhy`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TierWhy {
    /// `lan` | `public` | `srflx` | `relay`.
    pub tier: String,
    /// May this tier be attempted at all right now?
    pub eligible: bool,
    /// When not eligible, which gate refused: `peer-relays-instead` |
    /// `lan-captured` (FR-33 — this host's route to the peer's LAN prefix
    /// leaves via another adapter, a VPN split-prefix capture) | `penalty`.
    /// Resolved in the same order the selector tests them, so it cannot
    /// contradict `eligible`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by: Option<String>,
    /// #2089 — did this tier have a dialable candidate at the last decision?
    /// The selector only considers a tier that is available AND eligible,
    /// and an untried tier carries no penalty, so `eligible` alone reads
    /// "yes" for a tier with nothing to dial. `None` before the first
    /// decision, and from a daemon that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available: Option<bool>,
    /// The tier's fixed prior.
    pub base: f64,
    /// Measured-quality term (ranking only — never eligibility).
    pub q: f64,
    /// Decaying penalty from recent failures.
    pub penalty: f64,
    /// `base + q − penalty`; meaningful only among ELIGIBLE tiers.
    pub score: f64,
    /// Consecutive failures booked against this tier.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub fails: u32,
}

/// rc.276 — per-carrier forensic fields (see [`PeerInfo::debug`]). Built for
/// the winhost-a-class corp-VPN investigations: two `peers --json` snapshots
/// 30 s apart show exactly which carriers move which counters, which flows
/// were initiated by whom, and whether the WG session ever completed —
/// one-shot field captures instead of multi-session log archaeology.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PeerCarrierDebug {
    /// Carrier tier: `lan` / `public` / `srflx` / `relay`.
    pub tier: String,
    /// `true` = we initiated this flow (outbound dial / our allocation);
    /// `false` = adopted from the peer's authenticated inbound dial.
    pub initiated: bool,
    /// The WG session latch (either role) as of the last health sweep.
    pub hs_done: bool,
    /// Carrier socket's local address (relay: our relayed address).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<String>,
    /// Carrier send destination (direct: dial dst / accepted src; relay: the
    /// peer's relayed address).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst: Option<String>,
    /// IP-data packets sent / received over this carrier (handshakes and
    /// keepalives touch NEITHER — `tx>0, rx==0` past the grace = one-way).
    pub tx: u64,
    pub rx: u64,
    /// Seconds since we last heard ANY authenticated packet (keepalives
    /// included) from this peer.
    pub last_rx_age_s: u64,
    /// Relay flavor (`turn` / `derp`); `None` for direct carriers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_kind: Option<String>,
    /// P4 — inbound packets from this peer the ingress ACL refused: a forged
    /// SOURCE, a DESTINATION outside this node's advertised scope, or a
    /// cidr/port/proto the tenant's policies didn't grant. Monotonic since the
    /// carrier was installed.
    ///
    /// Under the default `overlay_rpf=warn` NOTHING is dropped, so a non-zero
    /// value is pure evidence: it is exactly what `enforce` WOULD have killed.
    /// Read this before flipping. Omitted when 0 so a healthy fleet's
    /// `peers --json` stays unchanged.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub rx_denied: u64,
    /// The `Rpf(NoRoute)` subset of [`Self::rx_denied`]: packets from a source
    /// NO installed peer owns. Worse than a plain denial even under `warn` —
    /// the packet is delivered but replies to that source are unroutable from
    /// this node, so the flow fails silently. The signature of a multi-org
    /// sender whose OS picked the wrong org's overlay address as source.
    /// Omitted when 0.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub rx_denied_noroute: u64,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Whether a forward is a static `--remote` forward or a SOCKS5 listener.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FlowKind {
    Forward,
    Socks5,
}

/// One active forward / SOCKS5 listener with cumulative throughput. Sourced
/// from the per-flow `forward::FlowStats` the data plane already records.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct FlowInfo {
    pub id: String,
    pub kind: FlowKind,
    pub local_addr: String,
    /// `host:port` for a static forward; `None` for a SOCKS5 listener (its
    /// target is chosen per connection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Peer node this forward reaches (name or id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    pub transport: String,
    pub active_flows: u32,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

/// A DECLARED, daemon-supervised route (P6). Unlike an ephemeral flow
/// (created over the LocalAPI, gone when the daemon restarts), a route is
/// persisted in the daemon's config (`[[tunnel_routes]]` — this struct IS
/// the config-TOML shape, one type for wire + disk) and reconciled back
/// into a live flow on every daemon start until removed or disabled.
///
/// `node` is REQUIRED in v1: daemon-side SOCKS5 needs a concrete target
/// node (mesh-mode routes are a later slice, matching the CLI's own
/// "--daemon socks5 requires --agent" bail).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RouteDescriptor {
    /// Operator-chosen slug, unique among routes. Empty on `RouteAdd` ⇒
    /// the daemon generates one (returned in [`Response::RouteAdded`]).
    #[serde(default)]
    pub id: String,
    pub kind: FlowKind,
    /// Target node (hex agent id).
    pub node: String,
    /// Local loopback listen port.
    pub local: u16,
    /// `host:port` for a static forward; `None` for a SOCKS5 route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// `auto` (default) | `quic` | `webrtc`. Empty ⇒ `auto`.
    #[serde(default)]
    pub transport: String,
    /// Soft-disable without deletion. Defaults true so a hand-written
    /// config entry without the key is live.
    #[serde(default = "route_enabled_default")]
    pub enabled: bool,
    /// Multi-org P1 — which enrollment this route rides. `None` (the wire
    /// default every pre-multi-org client sends) and `"primary"` both mean
    /// the config's scalar primary identity. A secondary org's label is
    /// accepted in the schema today but the P1 reconciler surfaces it as
    /// `Failed` (secondary-org route supervision lands with P2/P3 of the
    /// multi-org program).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
}

fn route_enabled_default() -> bool {
    true
}

/// Runtime state of a declared route, computed by the daemon's reconciler.
///
/// #1685 — `Active` means the route's local listener is BOUND and serving.
/// Before it, `Active` meant only "a hub flow exists for this route": a route
/// to an offline node read `active` while nothing listened on its port and
/// every connect was refused, and the reader had no way to tell it from a
/// healthy one. The two retrying shapes are told apart by `flow_id`: absent,
/// the reconciler could not CREATE the flow (its port is taken); present, the
/// flow exists and its tunnel SESSION toward the node is what is not up (node
/// offline, control WS down, transport setup failing).
///
/// Wire compatibility: the tag set is unchanged and every new field is
/// additive (`default`, skipped when empty). A reader parses this enum with
/// serde, and a tag it does not know fails the WHOLE `RouteList` reply — a
/// companion older than a new tag would lose its Routes page for as long as
/// any route sat in that state. So a pre-#1685 reader sees `pending` /
/// `backoff … <error>` for a route that is dialing or retrying — statements it
/// already renders truthfully, never a false `active` — and a reader from this
/// version on maps a tag it does not know to [`RouteState::Unknown`].
///
/// `Failed` is TERMINAL: a permanent open-failure (enrollment revoked,
/// cross-tenant, ACL policy deny) stops supervision for the route until an
/// operator re-enables it — without this, a revoked route would hammer the
/// server with a TunnelOpen every backoff tick, across reboots, forever.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RouteState {
    /// `enabled = false` — not supervised.
    Disabled,
    /// Declared and enabled, not serving yet. `flow_id` (#1685) is present
    /// once the daemon has a flow for the route whose first session attempt
    /// is in flight — "connecting" — and absent while the reconciler has not
    /// created the flow. Serialises as the bare `{"state":"pending"}` when
    /// absent, byte-identical to the pre-#1685 wire.
    Pending {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow_id: Option<String>,
    },
    /// The route's local listener is bound and serving through `flow_id`.
    Active { flow_id: String },
    /// Not serving; retrying with backoff. Without `flow_id`: flow creation
    /// failed (the local port is taken) and the reconciler retries in
    /// `next_retry_secs`. With `flow_id` (#1685): the flow exists and its
    /// tunnel session is what failed — `last_error` is the last attempt's
    /// error, `attempts` the consecutive failures since the route last
    /// served, `next_retry_secs` the wait before the next attempt (`0` while
    /// one is in flight).
    Backoff {
        next_retry_secs: u64,
        last_error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow_id: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        attempts: u32,
    },
    /// Permanent failure — operator re-enable (or remove); an own-row refusal re-arms (#4639).
    Failed { reason: String },
    /// A `state` word this reader does not know — a newer daemon (#1685).
    /// Rendered as its word, never an error; a daemon never produces it.
    #[serde(other)]
    Unknown,
}

impl RouteState {
    /// The hub flow behind this state, if one exists (#1685): always for
    /// `Active`; for `Pending` / `Backoff` when the flow exists and is what
    /// is dialing or retrying.
    pub fn flow_id(&self) -> Option<&str> {
        match self {
            RouteState::Active { flow_id } => Some(flow_id),
            RouteState::Pending { flow_id } | RouteState::Backoff { flow_id, .. } => {
                flow_id.as_deref()
            }
            RouteState::Disabled | RouteState::Failed { .. } | RouteState::Unknown => None,
        }
    }
}

/// A declared route joined with its live runtime state — the
/// [`Request::RouteList`] row.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct RouteInfo {
    pub route: RouteDescriptor,
    pub state: RouteState,
}

/// One request awaiting an operator consent decision (rc.46).
/// Surfaced by [`Request::ConsentPending`] so the desktop app renders its
/// Approve/Deny modal over the LocalAPI instead of reading the daemon's private
/// sentinel dir — which lives in the daemon's profile and is unreachable to the
/// interactive-user app when the daemon runs as SYSTEM (P2b bug fix).
///
/// FR-27 — no longer remote-control only. Fleet-RPC `exec` and Roomler SSH have
/// always prompted through the same broker, but never wrote a marker, so their
/// prompts were invisible to every UI and answerable only by someone who greped
/// the daemon log for a request id inside 30 s. [`Self::kind`] is what lets one
/// modal serve all three without lying about which is which — "approve this"
/// means something very different for a screen share and for a root shell.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ConsentRequest {
    pub session_id: String,
    #[serde(default)]
    pub controller_name: String,
    /// Pipe-separated permission names (the agent's `Permissions` serde form).
    #[serde(default)]
    pub permissions: String,
    #[serde(default)]
    pub timeout_secs: u64,
    /// FR-27 — which subsystem is asking: `rc` (screen control), `exec` (a
    /// command) or `ssh` (a shell). `#[serde(default)]` yields `""` from a
    /// pre-FR-27 daemon, which a reader should treat as `rc` — the only kind
    /// that existed then.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// FR-27 — the one line that makes the decision answerable: the redacted
    /// command for `exec`, the principal + account mode for `ssh`, empty for
    /// `rc` (where `controller_name` and `permissions` already say everything).
    ///
    /// ⚠️ Redacted BY THE DAEMON before it is written. A consent prompt is
    /// rendered by a GUI process and can be screenshotted, and `exec` payloads
    /// routinely carry tokens — `exec::redactor()` runs first, as it does for
    /// exec output leaving the host.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// FR-27 — unix-millis deadline, so a panel can show a real countdown
    /// instead of restarting one every time it re-reads the list. `0` from a
    /// pre-FR-27 daemon means "unknown"; fall back to `timeout_secs`.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub expires_at_ms: u64,
    /// FR-27 — who is ALREADY showing this prompt: `native` (the daemon's own
    /// overlay is up) or `companion` / absent (nobody is; the desktop app
    /// should).
    ///
    /// ⚠️ Load-bearing for the desktop app, not informational. The daemon
    /// writes a marker even when its native panel is up, because this list is
    /// also what `roomlerd consent --list` reads — so without this field the
    /// companion would pop a SECOND panel asking the same question, and two
    /// Approve buttons for one decision is how someone approves the wrong
    /// thing. A UI must LIST a `native` entry and not render a prompt for it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub surface: String,
    // NOTE: `org` stays LAST; the struct is built field-by-field at three call
    // sites and keeping the multi-org line at the end matches how it reads.
    /// Multi-org — the organization the request comes from, so the modal can
    /// say WHO is asking. On a device enrolled in two orgs, "Alice wants to
    /// control this machine" is not enough to decide on: Alice may be a
    /// colleague in one org and an outside contractor in the other.
    ///
    /// Empty for a single-org device, and for a daemon older than the field
    /// (`#[serde(default)]` — the desktop app simply shows no org line).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub org: String,
}

/// FR-27 — one remote-control session currently LIVE on this device.
///
/// The device side of "who is watching my screen". Distinct from
/// [`ConsentRequest`], which is about sessions not yet allowed to start: this
/// is what the "Being viewed by …" banner renders, and what its Disconnect
/// button acts on.
///
/// There was no LocalAPI verb for this at all before, which is why the banner
/// existed only as the Windows-native overlay inside the daemon — no thin
/// client could see a session, let alone end one.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct RcSessionInfo {
    /// Hex `ObjectId` — the handle [`Request::RcDisconnect`] takes.
    pub session_id: String,
    /// Display name of whoever is controlling.
    #[serde(default)]
    pub controller_name: String,
    /// Pipe-separated permission names — what they were actually granted, so
    /// a view-only watcher is distinguishable from someone typing.
    #[serde(default)]
    pub permissions: String,
    /// Asking organization on a multi-org device; empty otherwise.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub org: String,
    /// Unix millis when the session started, for an "N min" age in the banner.
    /// `0` = unknown.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub started_at_ms: u64,
    /// FR-85 P3 — this controller is RECORDING the screen. The banner must
    /// say so, with a way to stop it, before the first frame is written.
    /// Additive: an older companion ignores it (and an older daemon never
    /// records remotely).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recording: bool,
    /// FR-85 P3b-3 — the SESSION is gone, and its recording goes on for up to
    /// a minute while its controller reconnects. The banner keeps saying so,
    /// with its Stop: a recording is never unseen. There is no session left
    /// to disconnect. Additive, like `recording`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reconnecting: bool,
    /// FR-93 P6h — the desktop's own dialog (the portal's *Remote Control* /
    /// *Share screen*) is asking the person at the screen right now: nothing
    /// is shared yet, and the answer is theirs to give in that dialog. The
    /// banner waits rather than say "Being viewed" over the very window that
    /// asks. Additive: an older companion ignores it, an older daemon never
    /// sets it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asking: bool,
}

/// A string that must never reach a log, wrapped so the compiler carries that
/// rule instead of a comment. [`Request`] derives `Debug`, and the day someone
/// adds `tracing::debug!(?req)` to [`serve_connection`] — an entirely reasonable
/// thing to want while debugging a client — the plaintext external-access
/// password would land in the daemon's rolling log, which `roomler logs` uploads.
/// Serialisation is transparent (the wire carries the bare string); only `Debug`
/// is redacted, which is exactly the direction the leak travels.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Not even the length: it narrows a brute force, and no debugging
        // session needs it.
        f.write_str("Secret(***)")
    }
}

impl Secret {
    /// Borrow the plaintext. Every call site is a place to ask "can this end up
    /// in a log line or an error message?".
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// FR-52 — what the DEVICE believes about the two gates it owns itself
/// ([`Request::ExternalPasswordStatus`]).
///
/// The three states an operator needs told apart, which one boolean would
/// collapse into "no":
/// - `supported: false` — this BUILD has no credential stack, so no password
///   can be held at all. Fix: a build/update. (Same reasoning as
///   `RpcCap::ExternalAccess` being unconditional: "too old" and "opted out"
///   have different fixes and must not render alike.)
/// - `password_set: false` — the build can hold one, none is set. Fix: set it.
/// - `enabled: false` — a password may be set, but gate 3 is shut, so nothing
///   external is admitted. Fix: `roomler config set external_access_enabled true`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct ExternalPasswordState {
    /// Was this daemon compiled with the external-access credential stack?
    pub supported: bool,
    /// Gate 4 — is a password record stored? Never the record itself: it is
    /// not readable back by design, and the answer an operator needs is a
    /// boolean.
    pub password_set: bool,
    /// Gate 3 — `external_access_enabled` in this device's own config.
    pub enabled: bool,
    /// The device's local consent mode for external sessions, if it overrides
    /// the default. `None` = the daemon's built-in default applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent_mode: Option<String>,
    /// The device's local permission ceiling for external sessions, if set.
    /// `None` = whatever the org approved, clamped by the built-in default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_permissions: Option<String>,
}

/// A LocalAPI request. P1 exposed read-only verbs; P2b adds the (mutating)
/// consent verbs. Adjacently tagged on `t`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(tag = "t", content = "d", rename_all = "snake_case")]
pub enum Request {
    /// Local node status.
    Status,
    /// Peers with their current connection type.
    Peers,
    /// Active forwards / SOCKS5 listeners + throughput.
    Flows,
    /// Remote-control sessions awaiting an operator consent decision.
    ConsentPending,
    /// Approve (`allow=true`) or deny a pending consent, by session id.
    /// Mutating, and the endpoint's ACL is NOT the whole boundary: an approval
    /// lets someone see and control this screen, so it is the answer of the
    /// person at that screen. On the daemon's own endpoint the dispatcher takes
    /// it only from that person, SYSTEM or an elevated administrator
    /// ([`peer_may_decide_for_the_screen`]); on the person socket only from
    /// whoever is at the seat now (#3845). Anyone else is refused in words.
    ConsentDecide { session_id: String, allow: bool },
    /// #3967 — a two-row Mac's per-user half tells its root half, over the
    /// root half's person socket, that it lists the root half's consent
    /// questions to its person's app and sends their answers back. Taken only
    /// there, and only from that socket's own person, never root
    /// ([`LocalApiState::consent_relaying`]). The root half keeps it for as
    /// long as the connection stays open ([`HeldForTheConnection`]), and
    /// counts that person's app as its questions' surface only meanwhile.
    ConsentRelaying,
    /// FR-27 — remote-control sessions currently LIVE on this device.
    RcSessions,
    /// FR-27 — end a live remote-control session from the device side. This is
    /// the Disconnect the "Being viewed by …" banner offers. Mutating, and
    /// gated like [`Self::ConsentDecide`] on the daemon's own endpoint: the
    /// person at the screen, SYSTEM or an elevated administrator
    /// ([`peer_may_decide_for_the_screen`]). The person socket serves it to
    /// the person it was made for.
    RcDisconnect { session_id: String },
    /// ICMP-ping an overlay peer (by name or IP) over the userspace netstack —
    /// the OS-free reachability probe. `timeout_ms` 0 ⇒ the daemon's default.
    Ping {
        target: String,
        #[serde(default)]
        timeout_ms: u64,
        /// Resolve a *name* target to the peer's derived overlay IPv6 instead
        /// of its v4 (`roomler ping -6`). Ignored for literal-IP targets.
        #[serde(default)]
        prefer_v6: bool,
    },
    /// Create a daemon-driven static forward: the daemon opens a tunnel to
    /// `node` (a hex agent id) over its own agent WS and listens on `local`,
    /// dialing `remote` (`host:port`) from the target. Mutating — the
    /// pipe/socket ACL is the trust boundary (P3b-2). Returns
    /// [`Response::FlowCreated`] with the assigned flow id.
    CreateForward {
        node: String,
        local: u16,
        remote: String,
        /// `auto` (default) | `quic` | `webrtc`. Empty ⇒ `auto`.
        #[serde(default)]
        transport: String,
        /// FR-86 P2 test lever — a word (`auto` | `quic` | `webrtc`) forcing the
        /// daemon's FIRST session's transport, so an `auto` flow can be started
        /// on a below-best carrier (`webrtc`) the make-before-break re-upgrade
        /// probe then upgrades, without restarting daemons. Empty ⇒ no override
        /// (the ladder picks). Later sessions and the probe behave as `auto`.
        /// Additive + `skip` when empty, so the wire is unchanged for every
        /// client that doesn't set it.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        start_transport: String,
    },
    /// Create a daemon-driven SOCKS5 listener toward `node` (userspace mode —
    /// per-connection CONNECT target, no OS routing). Returns
    /// [`Response::FlowCreated`].
    CreateSocks5 {
        node: String,
        local: u16,
        #[serde(default)]
        transport: String,
    },
    /// Stop + deregister a daemon flow by its id. Returns
    /// [`Response::FlowKilled`] (`ok=false` if the id was unknown).
    KillFlow { id: String },
    /// Declared routes + their live runtime state (P6). Read-only.
    RouteList,
    /// Declare a new supervised route: the daemon persists it to config
    /// (surviving restarts) and reconciles it into a live flow. Mutating —
    /// the pipe/socket ACL is the trust boundary, same as
    /// [`Request::CreateForward`]. Returns [`Response::RouteAdded`] with
    /// the effective descriptor (id generated if empty).
    RouteAdd { route: RouteDescriptor },
    /// Remove a declared route by id: kills its live flow (if any) and
    /// deletes it from config. Returns [`Response::RouteRemoved`]
    /// (`ok=false` if the id was unknown).
    RouteRemove { id: String },
    /// Enable/disable a declared route by id without deleting it.
    /// Disabling kills the live flow; enabling clears a terminal
    /// `Failed` state and re-supervises. Returns
    /// [`Response::RouteUpdated`].
    RouteSetEnabled { id: String, enabled: bool },
    /// FR-84 D1 — replace a declared route IN ONE STEP, keyed by `route.id`.
    /// The daemon validates the new descriptor exactly as [`Self::RouteAdd`]
    /// does (bad node, missing/forbidden `remote`, a local port another
    /// enabled route already holds — the route being replaced excepted);
    /// an invalid replacement is refused and the OLD route keeps running and
    /// stays persisted. A valid one is written to config in ONE save, its
    /// old flow is stopped and the new descriptor is reconciled. The
    /// alternative — `RouteRemove` then `RouteAdd` — loses the route
    /// entirely when the add fails. Unknown id ⇒ [`Response::Error`].
    /// Mutating — the pipe/socket ACL is the trust boundary. Returns
    /// [`Response::RouteReplaced`] with the effective descriptor.
    RouteUpdate { route: RouteDescriptor },
    /// Rename this device: the daemon persists the new `machine_name` to ITS
    /// OWN config file — profile-correct by construction (under a SYSTEM/SCM
    /// install the machine-global config is writable by the daemon but NOT by
    /// an unelevated desktop app / CLI doing a direct file write). Mutating —
    /// the pipe/socket ACL is the trust boundary, like [`Request::RouteAdd`].
    /// The new name is announced on the next server reconnect. Returns
    /// [`Response::DeviceNameSet`] with the effective (trimmed) name.
    SetDeviceName { name: String },
    /// S1b — archive the STALE config copy on a host carrying both a
    /// per-user and a machine-global `config.toml` (the desktop's
    /// "Two configurations found" banner). The DAEMON does the work —
    /// it knows which copy it loaded and has the rights (an unelevated
    /// desktop app can't touch `%PROGRAMDATA%`). Guarded: both copies
    /// must parse, carry the SAME agent identity, and the stale copy is
    /// renamed aside (`config.toml.stale-<ts>`), never deleted. Mutating —
    /// the pipe/socket ACL is the trust boundary, like
    /// [`Request::SetDeviceName`]. Returns [`Response::ConfigCleaned`].
    ConfigCleanupStale,
    /// S2 — list every EDITABLE config key with its current value +
    /// editor metadata (the daemon reads its own config file, so pending
    /// not-yet-restarted edits show). Secrets are excluded by
    /// construction. Returns [`Response::ConfigEntries`].
    ConfigGet,
    /// S2 — set (or clear, `value: None`) one editable config key. The
    /// daemon validates per key, persists through its own config path +
    /// write lock (profile-correct under SYSTEM), and echoes the updated
    /// entry. Mutating — the pipe/socket ACL is the trust boundary.
    /// Returns [`Response::ConfigUpdated`] or [`Response::Error`].
    ConfigSet {
        key: String,
        #[serde(default)]
        value: Option<String>,
    },
    /// FR-52 gate 4 — set the device-held external-access password.
    ///
    /// The plaintext crosses this pipe and **nothing else**: the daemon runs the
    /// whole OPAQUE registration itself (it plays both halves — no network is
    /// involved) and persists only the resulting record, so the password exists
    /// in no file, no log and, above all, on no server. That is the one
    /// constraint the whole feature is shaped around — the alternative a reviewer
    /// finds obvious, POST the password and let the server compare a hash on the
    /// `agents` row, turns a database dump into a fleet-wide credential dump.
    ///
    /// Deliberately **not** a `config set` key: `config get` lists every editable
    /// key with its value, and `config set` would let anyone who can write the
    /// config file choose the password without proving they know the old one.
    ///
    /// Mutating; the pipe/socket ACL is the trust boundary — the same authority
    /// that already flips `exec_enabled`, which is a strictly stronger grant.
    /// Returns [`Response::ExternalPassword`] or [`Response::Error`].
    ExternalPasswordSet { password: Secret },
    /// FR-52 gate 4 — forget the device-held password, closing gate 4.
    ///
    /// Clears **both** halves of the record together: a half-cleared credential
    /// is a parse failure at verify time, which is a *refusal that looks like a
    /// bug* instead of the clean "no password set" the operator asked for.
    /// Deliberately works on a build without the credential stack — a device
    /// that held a password and was then downgraded must still be able to drop
    /// it. Returns [`Response::ExternalPassword`].
    ExternalPasswordClear,
    /// FR-52 — the device's own view of gates 3 and 4
    /// ([`Response::ExternalPassword`]). Read-only, and never carries the record.
    ExternalPasswordStatus,
    /// S2 — read the tail of one of the daemon's log files. `source` is
    /// `daemon` (this process's active rolling log), `service` (the
    /// machine-global SCM host log), `installer` (Windows: the per-Machine
    /// MSI's own steps, #3230), or `panic` (the newest panic dump).
    /// `max_bytes` is clamped daemon-side (≤64 KiB) — bounded response,
    /// poll-based follow (no streaming). Returns [`Response::LogTail`].
    TailLog {
        source: String,
        #[serde(default)]
        max_bytes: Option<u64>,
    },
    /// Fleet RPC — run a command on ANOTHER device in this org and return its
    /// output (`roomler exec <device> -- <cmd>`).
    ///
    /// The daemon relays this over its own already-authenticated agent WS, so
    /// the CLI needs no user credentials of its own. The server resolves this
    /// device's owner as the acting principal and applies all four gates —
    /// the pipe/socket ACL only establishes that the caller is on THIS box,
    /// which is not by itself authority to run commands on another one.
    ///
    /// Mutating in the strongest sense available, so unlike the other verbs
    /// this one's trust boundary is deliberately NOT just the pipe ACL: the
    /// device must also carry `ExecPolicy::can_originate` server-side.
    /// Returns [`Response::ExecResult`].
    ExecRemote {
        /// Target device: a name (e.g. `winhost-a`) or a hex agent id.
        node: String,
        /// `pwsh` | `powershell` | `cmd` | `bash` | `sh`; empty ⇒ host default.
        #[serde(default)]
        shell: String,
        command: String,
        /// 0 ⇒ the server's default; clamped server- and agent-side.
        #[serde(default)]
        timeout_ms: u64,
    },
    /// Roomler SSH (P6b) — ask the server for a single-use session grant on
    /// ANOTHER device, so `roomler ssh <device>` can dial it.
    ///
    /// The daemon relays this over its already-authenticated agent WS; the CLI
    /// carries no user credentials of its own, exactly as with
    /// [`Request::ExecRemote`], and the same four gates apply server-side.
    ///
    /// **The caller supplies `public_key` and keeps the private half.** The
    /// daemon never sees it and the grant is bound to that key, so a grant
    /// intercepted anywhere on this path is useless without the private half
    /// that never left the requesting process.
    ///
    /// Returns [`Response::SshSession`].
    SshSession {
        /// Target device: a name (e.g. `winhost-a`) or a hex agent id.
        node: String,
        /// OpenSSH public key of the caller's EPHEMERAL, single-session
        /// keypair (`ssh-ed25519 AAAA… comment`).
        public_key: String,
        /// 0 ⇒ the server's ceiling; clamped server-side.
        #[serde(default)]
        session_secs: u64,
    },
    /// FR-85 — start a LOCAL screen recording (the daemon spawns
    /// `roomlerd record`). Mutating, and the endpoint ACL is NOT the whole
    /// boundary: the caller must be the console user
    /// ([`ClientPeer::is_console_user`]), on Windows the person at the screen
    /// this daemon shows — another signed-in account must not record that
    /// person's desktop. Returns [`Response::Recording`].
    RecordStart {
        #[serde(default)]
        opts: RecordStartOpts,
    },
    /// FR-85 — stop the active recording; answers once the file is final.
    /// Console user only. Returns [`Response::Recording`].
    RecordStop,
    /// FR-85 — the recorder's state. Read-only. Returns [`Response::Recording`].
    RecordStatus,
    /// FR-85 — the recordings folder and what is in it. Read-only. Returns
    /// [`Response::Recordings`].
    RecordingsList,
    /// FR-85 — delete one recording (and its sidecar) from the folder, by file
    /// name. Console user only. Returns [`Response::RecordingDeleted`].
    RecordingDelete { name: String },
    /// FR-92 — keep busy on this device (pointer patterns that keep it active
    /// until switched off): what it is doing and why. Read-only. Returns
    /// [`Response::KeepBusy`].
    KeepBusyStatus,
    /// FR-92 — stop keep busy. Open to every peer the endpoint admits, the
    /// person socket included: stopping is the safe direction, and it is the
    /// person's own pointer. Returns [`Response::KeepBusy`].
    KeepBusyOff,
    /// FR-92 P10 — the person at the console turns keep busy ON (the tray's
    /// "Start keep busy", `roomler keep-busy on`). Unlike status and off,
    /// this is gated on the peer ([`ClientPeer::may_start_keep_busy`]): root
    /// never, SYSTEM never (P10b), session 0 never, another session never.
    /// The server itself has no "on" (FR-92 §7). ⚠️ The gate decides who is
    /// NAMED; it is not a wall against `roomler exec`, which on an attended
    /// Windows install runs as the person and passes it (FR-92 §3g). Returns
    /// [`Response::KeepBusy`].
    KeepBusyOn {
        #[serde(default)]
        opts: KeepBusyStartOpts,
    },
    /// FR-84 D5b — one page of the devices THIS device may see (itself
    /// included): `GET /api/agent/self/devices` on the org's server, asked by
    /// the daemon with that org's agent token. The server searches, sorts and
    /// pages (`q` / `sort` / `dir` / `page` / `per_page`, its own grid
    /// contract). `org` is an enrollment label; empty or `primary` = the
    /// primary enrollment.
    ///
    /// Read-only, and the token never crosses the pipe: the answer is the
    /// server's list, nothing of the daemon's credentials. Returns
    /// [`Response::Devices`] or a [`Response::Upstream`] naming why not. A
    /// daemon older than the verb answers "unknown variant", which a client
    /// renders as "this service predates the device list".
    Devices {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        org: String,
        #[serde(default)]
        page: u64,
        #[serde(default)]
        per_page: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        q: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sort: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<String>,
    },
    /// FR-84 D5b — the org mesh graph restricted to the same set
    /// (`GET /api/agent/self/mesh`). Returns [`Response::Mesh`] (whose
    /// `enabled: false` means the server has statistics off — data, not an
    /// error) or a [`Response::Upstream`].
    Mesh {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        org: String,
    },
    /// FR-84 D3 — restart this daemon through the service manager that
    /// supervises it ("Apply now" in the companion, `roomler restart`).
    ///
    /// Mutating; the endpoint ACL is the trust boundary, as for
    /// [`Self::ConfigSet`], and the daemon refuses on its own terms: no
    /// supervisor it can prove (an orphan `roomlerd run` would go offline, not
    /// restart), `local_restart_enabled = false`, a recording in progress, or
    /// a previous restart less than 30 s ago. Never sent by a server — remote
    /// configuration does not restart daemons (`docs/remote-config.md` §7b).
    ///
    /// Returns [`Response::DaemonRestarting`] — after which the daemon exits,
    /// once that answer is written — or an `Error` carrying the refusal. A
    /// daemon older than the verb answers `Error("bad request: unknown
    /// variant ...")` ([`RestartAnswer::Unsupported`]).
    RestartDaemon {
        /// Why — logged by the daemon and kept in its restart record.
        #[serde(default)]
        reason: String,
    },
    /// FR-84 D4 — what this device can encode: the codec × backend × chroma
    /// cells the capability probe opened, the denylist, the resolved encoder
    /// preference. READ-ONLY and cheap by contract: it reports the probe's
    /// cached result and **never starts a probe** — the probe runs in child
    /// processes at the first server hello, and a control-surface poll must
    /// not be what launches vendor driver code. Before that first hello the
    /// answer is `not_probed`; a build without encoders answers
    /// `unsupported`. Returns [`Response::EncoderCaps`]. The person-at-the-device
    /// socket serves it too (#3831, [`person_may`]); a daemon older than that
    /// refuses it there.
    EncoderCaps,
    /// FR-151 — what live work this daemon serves now, which an install
    /// that restarts it would cut, and the age of the newest ask for an
    /// update it recorded. The root update helper on a Mac asks it before it
    /// installs. READ-ONLY, sync and cheap: counts the daemon already holds.
    /// Returns [`Response::LiveWork`]. A daemon older than FR-151 answers an
    /// unknown verb ([`is_unknown_verb`]), which the helper counts as live
    /// work. Never on the person socket ([`person_may`]).
    LiveWork,
    /// FR-151 — the person asks for an update now ("Apply update", a
    /// `roomlerd self-update` run as the person). The daemon behind the
    /// person's OWN socket records when, and [`Request::LiveWork`] answers
    /// its age, which lets the root update helper skip the wait over that
    /// person's own work only. A daemon that runs as root refuses it, so a
    /// root daemon's record is only ever an operator's push. Returns
    /// [`Response::UpdateAskRecorded`]. Never on the person socket.
    AskForUpdate,
}

/// FR-151 — [`Request::LiveWork`]'s answer: what an install that restarts
/// this daemon would cut or wedge now, as the daemon's own busy state counts
/// it, and the age of the newest ask for an update it recorded. Every field
/// defaults, so a field added later reads as nothing from an older daemon.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LiveWorkInfo {
    /// Live remote-control sessions.
    #[serde(default)]
    pub rc_sessions: u32,
    /// Open roomler SSH connections.
    #[serde(default)]
    pub ssh_connections: u32,
    /// Fleet RPC `exec` runs in flight.
    #[serde(default)]
    pub exec_runs: u32,
    /// File transfers and recordings in progress.
    #[serde(default)]
    pub work: u32,
    /// FR-156 P1 — tunnel flows that moved bytes, either way, within the
    /// liveness window (90 s). An older daemon's answer has none.
    #[serde(default)]
    pub tunnel_flows: u32,
    /// A network transition in the last 10 minutes (R5b).
    #[serde(default)]
    pub net_transition: bool,
    /// Seconds since the newest ask for an update this daemon recorded: an
    /// operator's push to its row, or its person's own ask. `None` when it
    /// recorded none since it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_age_secs: Option<u64>,
}

/// FR-84 D4 — what this device can encode, as [`Request::EncoderCaps`]
/// reports it. Plain strings on the wire (the vocabulary lives in
/// `roomler_ai_remote_control::models`; this leaf crate carries none of it),
/// every field additive.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct EncoderCapsSummary {
    /// `ready` (the probe ran; `cells` is the matrix), `not_probed` (the
    /// daemon has not connected to a server yet — poll again) or
    /// `unsupported` (this build carries no video encoder at all).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state: String,
    /// One row per encoder the probe opened, with the chroma formats it
    /// produced. Empty until `ready`, and on a host with no encoder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cells: Vec<EncoderCell>,
    /// The legacy descriptive labels (`ffmpeg-hevc_nvenc`, `openh264-sw`, …)
    /// exactly as the hello advertises them — what `roomlerd caps` prints.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hw_encoders: Vec<String>,
    /// Codecs this device can produce (`h264`, `h265`, `av1`, `vp9`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub codecs: Vec<String>,
    /// How long the probe took, or the cached probe's duration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_ms: Option<u32>,
    /// The matrix came from the on-disk probe cache, not a fresh probe.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub probe_cached: bool,
    /// The effective `encoder_cells_deny` list — `name:chroma` entries in
    /// FFmpeg's spelling (`hevc_qsv:yuv444`) — env, config or the built-in
    /// default, whichever is in force. A denied cell is never opened by the
    /// probe or a session, so it appears here and not in `cells`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denied: Vec<String>,
    /// The encoder preference the daemon RESOLVED (CLI > env > config >
    /// `auto`), as `auto` | `hardware` | `software`. `None` when the daemon
    /// has not resolved one (a `caps`-only process).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder_preference: Option<String>,
}

/// FR-84 D4 — one encoder the probe opened: a codec × backend pair and the
/// chroma formats it produced (`yuv420` first).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct EncoderCell {
    /// `h264` · `hevc` · `av1` · `vp9`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub codec: String,
    /// `nvenc` · `qsv` · `amf` · `videotoolbox` · `vaapi` · `d3d12` ·
    /// `vulkan` · `mf` · `openh264` · `libvpx`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backend: String,
    /// `yuv420` and/or `yuv444`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chroma: Vec<String>,
    /// Verified hardware encode (the session will not fall back to software
    /// silently). `false` = a software cell, or a backend whose hardware
    /// path could not be proven.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hardware: bool,
}

/// One editable config entry (S2 config surface). Values travel as
/// strings — bools as `"true"`/`"false"`, lists comma-separated,
/// structured keys as JSON; `kind` tells the client which editor to
/// render. Secrets are never in this surface.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ConfigEntry {
    pub key: String,
    /// Current value; `None` = unset (built-in default applies).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Editor hint: `bool` | `tribool` (unset/on/off) | `string` |
    /// `enum:<a|b|c>` | `list` (comma-separated) | `json`.
    pub kind: String,
    /// The change only takes effect after a daemon restart. `false` = the
    /// daemon puts the new value into force at once (FR-84 D2: the surface
    /// says so per key instead of a client keeping its own list).
    pub restart_required: bool,
    /// One-line operator help.
    pub description: String,
    /// FR-84 D2 — the Settings group this key belongs to, as a stable wire
    /// id (`access` | `network` | `network_carriers` | `network_routing` |
    /// `tunnels` | `ssh` | `remote_desktop` | `capture_input` |
    /// `video_encoding` | `video_rate` | `files` | `device`). Empty from a
    /// daemon older than D2 — the client's cue to render the flat list.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// Human label for `group` (e.g. `Private network`), so a client never
    /// needs its own id → label table.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group_label: String,
    /// `essential` | `standard` | `advanced`. Essentials are the handful a
    /// person is expected to touch; the rest start collapsed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tier: String,
    /// The built-in default, rendered exactly as `value` would be for a
    /// config that never set this key. `None` = the key is unset by
    /// default (the `tribool` / optional-number keys), which is also what
    /// an older daemon sends — so "modified" is `value != default` only
    /// once `group` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// #2871 — why a `ConfigSet` of this key would be refused on the
    /// connection that served this listing, when it would: the one code is
    /// `root_only` — the key is a root daemon's to set, and this listing came
    /// over its person-at-the-device socket, which serves the key read-only
    /// ([`person_view`]). Absent = settable here, and from a daemon older
    /// than this field, whose person socket served no listing at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<String>,
}

/// #2871 — the one [`ConfigEntry::read_only`] code: the key is the root
/// daemon's to set (`sudo roomler config set <key> <value>`), and the person
/// socket serves it read-only.
pub const READ_ONLY_ROOT_ONLY: &str = "root_only";

/// A LocalAPI response. Adjacently tagged so a payload may be a struct
/// (`Status`) or a sequence (`Peers` / `Flows`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "t", content = "d", rename_all = "snake_case")]
pub enum Response {
    /// Boxed: `NodeStatus` is ~408 bytes against a 137-byte second-largest,
    /// so EVERY `Response` (including the frequent `Peers` / `Pong`) paid for a
    /// variant only `status` uses. Serde is transparent through `Box`, so the
    /// wire format is unchanged.
    Status(Box<NodeStatus>),
    Peers(Vec<PeerInfo>),
    Flows(Vec<FlowInfo>),
    /// Sessions awaiting a consent decision.
    ConsentPending(Vec<ConsentRequest>),
    /// Result of a [`Request::ConsentDecide`] — `ok` = the decision was recorded.
    ConsentDecided {
        ok: bool,
    },
    /// #3967 — a [`Request::ConsentRelaying`] was taken, for as long as the
    /// connection that said it stays open. A daemon that does not take it
    /// answers [`Response::Error`]; one older than the verb answers "unknown
    /// variant" ([`is_unknown_verb`]) and keeps the connection open.
    ConsentRelayingTaken,
    /// FR-27 — live remote-control sessions.
    RcSessions(Vec<RcSessionInfo>),
    /// FR-27 — result of [`Request::RcDisconnect`]; `ok` = a session with that
    /// id was found and asked to stop.
    RcDisconnected {
        ok: bool,
    },
    /// Round-trip result of [`Request::Ping`] — the resolved overlay IP + RTT.
    Pong {
        target: String,
        overlay_ip: String,
        /// Round-trip time in microseconds. Integer keeps the wire type `Eq`;
        /// the client renders it as milliseconds.
        rtt_micros: u64,
    },
    /// A forward / SOCKS5 listener was created — carries its assigned flow id
    /// (usable with [`Request::KillFlow`] + shown by [`Request::Flows`]).
    FlowCreated {
        id: String,
    },
    /// Result of [`Request::KillFlow`] — `ok=false` if the id wasn't found.
    FlowKilled {
        ok: bool,
    },
    /// Declared routes + live state ([`Request::RouteList`]).
    Routes(Vec<RouteInfo>),
    /// A route was declared + persisted — carries the effective descriptor
    /// (id filled in if the request left it empty).
    RouteAdded {
        route: RouteDescriptor,
    },
    /// Result of [`Request::RouteRemove`] — `ok=false` if the id was unknown.
    RouteRemoved {
        ok: bool,
    },
    /// Result of [`Request::RouteSetEnabled`] — `ok=false` if the id was
    /// unknown.
    RouteUpdated {
        ok: bool,
    },
    /// FR-84 D1 — a route was replaced + persisted ([`Request::RouteUpdate`])
    /// — carries the effective descriptor. A daemon that predates the verb
    /// answers the request with a bad-request [`Response::Error`] instead,
    /// which a client should render as "this service predates route
    /// editing", never as a blank page.
    RouteReplaced {
        route: RouteDescriptor,
    },
    /// The device was renamed + persisted ([`Request::SetDeviceName`]) —
    /// carries the effective (trimmed) name.
    DeviceNameSet {
        name: String,
    },
    /// Result of [`Request::ConfigCleanupStale`] — `ok=true` means the
    /// stale copy was archived; `detail` explains either outcome
    /// (archived-to path, or why nothing was touched).
    ConfigCleaned {
        ok: bool,
        detail: String,
    },
    /// The editable config surface ([`Request::ConfigGet`]).
    ConfigEntries(Vec<ConfigEntry>),
    /// One key was set/cleared + persisted ([`Request::ConfigSet`]) —
    /// echoes the updated entry (normalized value + restart flag).
    ConfigUpdated {
        entry: ConfigEntry,
    },
    /// FR-52 — the device's gate-3 / gate-4 state after a set/clear, or on a
    /// bare status read. One shape for all three verbs so a client renders the
    /// outcome from the same struct it renders the status from.
    ExternalPassword(ExternalPasswordState),
    /// The tail of a daemon log file ([`Request::TailLog`]). `size` is
    /// the file's TOTAL size — a client polls it to detect growth and
    /// re-request; `content` starts on a line boundary when the tail cut
    /// mid-line (lossy UTF-8).
    LogTail {
        path: String,
        size: u64,
        content: String,
    },
    /// Result of [`Request::ExecRemote`]. `exit_code: None` + `error: Some`
    /// covers every way the command didn't run (any of the four gates, an
    /// offline device, a timeout) — a caller must be able to tell that from
    /// "ran and exited 0".
    ExecResult {
        /// Server-minted; addresses a later cancel.
        request_id: String,
        node: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        stdout: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        stderr: String,
        #[serde(default)]
        truncated: bool,
        #[serde(default)]
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Answer to [`Request::SshSession`]. Either every dial field is present
    /// or `error` is — a caller must never be left with half a connection.
    SshSession {
        request_id: String,
        node: String,
        /// The target's overlay address.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        address: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        /// The target's SSH host public key (P6a). **Absent means the device
        /// cannot prove itself** — never "any key is fine". A client that
        /// cannot verify should refuse rather than fall back to TOFU.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_pubkey: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_id: Option<String>,
        /// Unix ms the grant stops being redeemable — dial before this.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at_ms: Option<u64>,
        /// Set when the request was refused, naming which gate said no.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// FR-84 D4 — answer to [`Request::EncoderCaps`].
    EncoderCaps(EncoderCapsSummary),
    /// FR-151 — answer to [`Request::LiveWork`].
    LiveWork(LiveWorkInfo),
    /// FR-151 — answer to [`Request::AskForUpdate`]: the ask is recorded.
    UpdateAskRecorded,
    /// FR-85 — the recorder's state, answering [`Request::RecordStart`],
    /// [`Request::RecordStop`] and [`Request::RecordStatus`].
    Recording(RecordingState),
    /// FR-85 — the recordings folder and what is in it.
    Recordings(RecordingsListing),
    /// FR-92 — keep busy's state, answering [`Request::KeepBusyStatus`] and
    /// [`Request::KeepBusyOff`].
    KeepBusy(KeepBusyInfo),
    /// FR-85 — the result of [`Request::RecordingDelete`].
    RecordingDeleted {
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// FR-84 D3 — the restart was accepted ([`Request::RestartDaemon`]). The
    /// daemon exits once this answer is written, with `exit_code`, and
    /// `restart_by` names who brings it back: `"supervisor"`, or `"caller"` —
    /// the Windows Scheduled Task, whose own restart is a minute away at best,
    /// so the caller runs `roomlerd service start` until a NEW daemon (a
    /// different [`DaemonInstance`]) answers.
    DaemonRestarting {
        /// `scm` | `task` | `systemd` | `launchd` | `macos-supervisor`.
        supervisor: String,
        /// `supervisor` | `caller`.
        restart_by: String,
        exit_code: i32,
        /// The process that is about to exit ([`NodeStatus::pid`]).
        #[serde(default)]
        pid: u32,
        /// When it started ([`NodeStatus::started_at_ms`]).
        #[serde(default)]
        started_at_ms: u64,
        /// #1684 — how long, in seconds, a stop + relaunch of this daemon may
        /// take, as its supervisor reports it (systemd: `TimeoutStopSec +
        /// RestartSec`). A caller waits at LEAST this long before giving up, so
        /// a SIGTERM-deaf process in the unit's cgroup can't make the verdict
        /// lie. Additive: absent from an older daemon (and every non-systemd
        /// supervisor), where the caller keeps its own fixed wait.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restart_within_s: Option<u64>,
    },
    /// The verb couldn't be served (bad request, state unavailable).
    Error {
        message: String,
    },
    /// FR-84 D5b — one page of the device list ([`Request::Devices`]).
    /// Boxed for the same reason as `Status`: the envelope is the largest
    /// payload on the enum, and every other response would pay for it.
    Devices(Box<DevicesPage>),
    /// FR-84 D5b — the mesh graph ([`Request::Mesh`]).
    Mesh(Box<MeshView>),
    /// FR-84 D5b — the daemon answered FOR THE SERVER and the server did not
    /// give it the list. `code` names the cause so a client can choose what
    /// to show without reading prose: `server_unreachable` (connect / TLS /
    /// timeout) · `unauthorized` (401 — the device's credentials were
    /// refused) · `unsupported_server` (404 — a server older than the route)
    /// · `module_unmounted` (the server's own 503) · `rate_limited` (429) ·
    /// `server_error` (any other failure status) · `bad_request` (400 — e.g.
    /// an unknown sort key) · `bad_response` (a 2xx the daemon could not
    /// read) · `unknown_org` · `org_disabled` · `unsupported` (this node has
    /// no server to ask). `status` is the HTTP status when there was one.
    Upstream {
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
    },
}

/// FR-85 — options for a LOCAL recording. The microphone and system audio are
/// OFF unless asked for, and only a local caller can ask: this verb is served
/// on the device's own LocalAPI, which no remote controller reaches.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordStartOpts {
    /// 1–60; `None` ⇒ 30.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    /// `auto` | `hardware` | `software`; `None` ⇒ `auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder: Option<String>,
    /// Stop cleanly after this many minutes; `None` ⇒ 240.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_minutes: Option<u32>,
    /// Record what the computer plays.
    #[serde(default)]
    pub system_audio: bool,
    /// Record the microphone. Local only, by construction.
    #[serde(default)]
    pub microphone: bool,
}

/// FR-92 — keep busy on this device: what the engine is doing, and why.
/// The codes are the agent's (`docs/fr/FR-92-keep-busy.md`); `sentence` is its
/// own wording of `reason`, ready to show — the tray and the CLI never
/// compose their own.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepBusyInfo {
    /// Keep busy can run here at all: built for this host, and allowed by
    /// the device owner and the org.
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub on: bool,
    /// `off` · `calibrating` · `running` · `paused` · `locked` · `unavailable`.
    #[serde(default)]
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sentence: Option<String>,
    /// `local` · `remote`, while paused for a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumes_in_ms: Option<u64>,
    /// The pattern's wire name (`circle`, `heart`, …).
    #[serde(default)]
    pub pattern: String,
    /// Who turned it on (a controller's display name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_off_at_ms: Option<u64>,
}

impl KeepBusyInfo {
    /// What a service that cannot run keep busy answers.
    pub fn unavailable() -> Self {
        KeepBusyInfo {
            phase: "unavailable".into(),
            reason: Some("unsupported".into()),
            sentence: Some("Unavailable on this computer.".into()),
            ..Default::default()
        }
    }
}

/// FR-92 P10 — what the person at the console asks for when turning keep
/// busy on locally ([`Request::KeepBusyOn`]). Every field is optional:
/// absent means the product default (circle, size m, normal speed, resume
/// after 30 s, no auto-off). The values are the viewer's own wire names
/// (`rc:keep-busy.set`), and the agent checks them with the same parser, so
/// "circel" is refused, never quietly drawn as something else.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepBusyStartOpts {
    /// One of [`KEEP_BUSY_PATTERNS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// `s` · `m` · `l`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    /// `slow` · `normal` · `fast`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    /// How long the computer must be left alone before it resumes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_after_s: Option<u64>,
    /// Turn itself off after this many minutes; absent or 0 = never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_off_min: Option<u64>,
}

/// FR-92 P10 — every keep-busy pattern's wire name, in the viewer's order:
/// what `roomler keep-busy on --pattern` offers. The agent owns the list (a
/// test there keeps this copy equal to it).
pub const KEEP_BUSY_PATTERNS: [&str; 13] = [
    "circle",
    "triangle",
    "square",
    "star",
    "figure8",
    "heart",
    "spirograph",
    "lissajous",
    "rose",
    "wave",
    "wander",
    "subtle",
    "shuffle",
];

/// FR-85 — what the recorder is doing now, and how the last recording ended.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordingState {
    /// A local recording can be started here at all. `false` on a service
    /// built without the recorder, and on a SYSTEM/root service until the
    /// recorder can run as the console user — the reason says which. A
    /// client greys its Start out instead of offering one that can only fail.
    #[serde(default)]
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub active: bool,
    /// The file being written (its final path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Unix milliseconds the recording started; 0 when idle.
    #[serde(default)]
    pub started_at_ms: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub frames: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder: Option<String>,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub fps: u32,
    /// FR-85 P1c — which audio is going into the active recording.
    #[serde(default)]
    pub system_audio: bool,
    #[serde(default)]
    pub microphone: bool,
    /// #1760 — why a recording here could not include what the computer
    /// plays (`system_audio` in [`RecordStartOpts`]), in words: the service
    /// was built without audio capture, or the platform has no loopback to
    /// open (macOS, until ScreenCaptureKit). `None` where it can. A client
    /// greys its "Computer audio" box out with the words, and the owner's
    /// "Include computer audio" remote toggle likewise, instead of offering
    /// a start that can only fail. Absent from a service older than this,
    /// which reads as "it can": today's behaviour, the recorder refusing by
    /// name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_audio_unavailable_reason: Option<String>,
    /// FR-85 P3 — the active recording was started by a REMOTE controller
    /// (this is their display name); `None` for a local one. What the host
    /// sees in the tray and the Recordings view: "recording for Alice".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_controller: Option<String>,
    /// Why the default or configured folder was not used, when it was not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_reason: Option<String>,
    /// How the previous recording ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<RecordingEnded>,
}

/// FR-85 — why a service without the recorder cannot record.
pub const NO_RECORDER: &str = "this device service was built without the screen recorder";

impl RecordingState {
    /// Idle, and unable to record here, for `reason`.
    pub fn unavailable(reason: &str) -> Self {
        Self {
            available: false,
            unavailable_reason: Some(reason.to_string()),
            ..Default::default()
        }
    }
}

/// FR-85 — how a recording ended.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordingEnded {
    /// The closed stop-reason set (`requested`, `disk_low`, …), or a refusal
    /// code (`encoder_unavailable`, `no_frame`, …) when it never started.
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// FR-85 — one finished recording in the folder.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordingItem {
    /// File name (no path — it lives in [`RecordingsListing::dir`]).
    pub name: String,
    pub bytes: u64,
    #[serde(default)]
    pub duration_ms: u64,
    /// RFC 3339, from the sidecar; empty when the sidecar is missing.
    #[serde(default)]
    pub started_at: String,
    /// `local` | `remote`.
    #[serde(default)]
    pub origin: String,
    /// A remote recording's controller, as the sidecar names them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

/// FR-85 — the recordings folder, why it is that one, and its recordings.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordingsListing {
    pub dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_reason: Option<String>,
    pub items: Vec<RecordingItem>,
}

/// FR-85 — who is on the other end of a LocalAPI connection, captured by the
/// listener at accept time from the OS (never from anything the client says).
///
/// The pipe ACL admits every Interactive User — RDP sessions included — and
/// the unix socket every process of its uid. That is the right boundary for
/// reading status, and the wrong one for starting a screen recording: another
/// signed-in account must not be able to record the desktop this daemon
/// shows. The recording verbs, and a `ConfigSet` of any `record_*` key,
/// therefore require [`ClientPeer::is_console_user`]; a consent answer and a
/// Disconnect require [`ClientPeer::may_decide_for_the_screen`]. On Windows
/// both take the session whose screen this daemon shows ([`screen_session`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientPeer {
    /// Windows: the client process's session id.
    pub session_id: Option<u32>,
    /// Unix: the client's uid.
    pub uid: Option<u32>,
    /// Windows (FR-92 P10b): does the client process run as a service
    /// account — SYSTEM, LocalService or NetworkService? Read from its token
    /// at accept time. `None` when it could not be read, and always `None` off
    /// Windows.
    pub system_account: Option<bool>,
    /// Unix (FR-90 P3-9-2b): the client's gid, read with its uid.
    pub gid: Option<u32>,
    /// Windows (FR-90 P3-9-2b): the account the client process runs as, by
    /// SID (`S-1-5-…`), read from the same token as `system_account`.
    pub sid: Option<String>,
    /// Windows (FR-90 P3-9-2b): whether that token is elevated.
    pub elevated: Option<bool>,
}

impl ClientPeer {
    /// A peer nothing is known about (tests, and any transport that cannot
    /// say). Fails every console check — the gate is fail-closed.
    pub const UNKNOWN: ClientPeer = ClientPeer {
        session_id: None,
        uid: None,
        system_account: None,
        gid: None,
        sid: None,
        elevated: None,
    };

    /// Is this peer the console person, the person at the screen this daemon
    /// shows? Windows: its session is that screen's session
    /// ([`screen_session`]): the daemon's own, or the active console session
    /// for a daemon in session 0. Unix: it is this daemon's own uid (a
    /// per-user daemon, whose socket is 0600 anyway), or root.
    pub fn is_console_user(&self) -> bool {
        peer_is_console_user(self, console_session_id(), own_session_id(), own_uid())
    }

    /// #2871 — may this peer set a key that is the console person's call
    /// ([`CONSOLE_PERSON_KEYS`]), on `scope`'s endpoint?
    /// [`peer_may_set_console_key`].
    pub fn may_set_console_key(&self, scope: Scope) -> bool {
        peer_may_set_console_key(
            self,
            scope,
            console_session_id(),
            own_session_id(),
            own_uid(),
        )
    }

    /// Is this peer root (Unix)? Root is root on every endpoint, so the
    /// person socket's fresh seat check before a console person's key is
    /// written (#2871) passes it by. Unknown is not root.
    pub fn is_root(&self) -> bool {
        self.uid == Some(0)
    }

    /// FR-92 P10 — may this peer turn keep busy ON? Only the console person,
    /// at the screen this daemon shows, on `scope`'s endpoint
    /// ([`peer_may_start_keep_busy`]).
    pub fn may_start_keep_busy(&self, scope: Scope) -> bool {
        peer_may_start_keep_busy(
            self,
            scope,
            console_session_id(),
            own_session_id(),
            own_uid(),
        )
    }

    /// FR-85 P2e — may this peer start, stop or delete a recording, on
    /// `scope`'s endpoint? [`peer_may_record`].
    pub fn may_record(&self, scope: Scope) -> bool {
        peer_may_record(
            self,
            scope,
            console_session_id(),
            own_session_id(),
            own_uid(),
        )
    }

    /// May this peer answer a consent prompt or end a live session over the
    /// daemon's own endpoint? [`peer_may_decide_for_the_screen`].
    pub fn may_decide_for_the_screen(&self) -> bool {
        peer_may_decide_for_the_screen(self, console_session_id(), own_session_id(), own_uid())
    }
}

/// FR-92 P10 — the pure decision behind [`ClientPeer::may_start_keep_busy`].
///
/// Stricter than [`peer_is_console_user`] in one way that matters: **root
/// never**. That gate lets root through on Unix, and root is how
/// `roomler exec` arrives there — so with it, a plain
/// `roomler exec <host> -- roomler keep-busy on` would start synthetic input
/// under the person's name.
/// - **Windows**: the session whose screen this daemon shows
///   ([`screen_session`]: its own, or the active console session for a
///   daemon in session 0), never session 0 (services), and (P10b) **never a
///   service account** — SYSTEM, LocalService or NetworkService — nor a peer
///   whose account could not be read. With no screen's session known, no
///   Windows peer.
/// - **A per-user daemon's own socket** (macOS GUI worker, Linux user
///   daemon): its owner, who is the person.
/// - **The person socket of a Linux system install** ([`Scope::Person`]):
///   the person it was made for, by the uid the kernel read
///   ([`person_peer_ok`], root being refused above).
/// - Anything unknown: no.
///
/// **SYSTEM is Windows' root** (P10b). A SystemContext-mode worker runs as
/// SYSTEM *inside* the console session, and `roomler exec` runs as that
/// worker, so before P10b an exec there passed the session test. The account
/// comes from the client's token, read by the listener at accept time
/// ([`ClientPeer::system_account`]), never from anything the client says.
/// The pipe is served by the worker, so what it can read depends on what the
/// worker is:
/// - **An attended install, an admin** (the user's elevated token): the
///   person's tray and CLI are the same user, so their tokens open and read
///   as a user. A SYSTEM client usually opens too and reads as SYSTEM.
/// - **An attended install, a standard user** (a filtered token): the
///   person's own processes open. A SYSTEM process usually does not, and an
///   account that cannot be read is a refusal, so SYSTEM is refused either
///   way.
/// - **SystemContext mode** (the worker is SYSTEM): every client opens. The
///   person reads as a user; an exec runs as the worker, reads as SYSTEM, and
///   is refused.
///
/// ⚠️ **Not a wall against `roomler exec`.** On an attended install exec runs
/// as the signed-in user, in the console session, so it passes and is named
/// "the person at this computer" (measured on 0.4.129, FR-92 §9 row 43). On
/// Unix root can `sudo -u` the person. Nothing a local gate sees tells them
/// apart: what an exec caller may do on a device is the owner's
/// `exec_enabled`, not this. Which identity exec should have is #2021.
pub fn peer_may_start_keep_busy(
    peer: &ClientPeer,
    scope: Scope,
    console_session: Option<u32>,
    own_session: Option<u32>,
    own_uid: Option<u32>,
) -> bool {
    if peer.uid == Some(0) {
        return false;
    }
    if let (Some(p), Some(s)) = (
        peer.session_id,
        screen_session(own_session, console_session),
    ) {
        // P10b — `Some(false)` only: SYSTEM and its kin never, and an
        // account that could not be read never either (fail closed).
        return p == s && p != 0 && peer.system_account == Some(false);
    }
    match scope {
        Scope::Person { owner_uid } => person_peer_ok(peer, owner_uid),
        Scope::Full => matches!((peer.uid, own_uid), (Some(p), Some(o)) if p == o),
    }
}

/// FR-85 P2e — the pure decision behind [`ClientPeer::may_record`].
///
/// The daemon's own endpoints keep [`peer_is_console_user`]. On the person
/// socket of a system install that gate cannot pass: it compares the peer with
/// this daemon, which is root, and the person at the seat is not. There the
/// listener has already taken the kernel's word that the peer is that person
/// or root ([`person_peer_ok`]), and the same check is made again here, as for
/// every per-peer gate on that socket (#2871's review), so the decision does
/// not rest on the listener's one call site.
pub fn peer_may_record(
    peer: &ClientPeer,
    scope: Scope,
    console_session: Option<u32>,
    own_session: Option<u32>,
    own_uid: Option<u32>,
) -> bool {
    match scope {
        Scope::Person { owner_uid } => person_peer_ok(peer, owner_uid),
        Scope::Full => peer_is_console_user(peer, console_session, own_session, own_uid),
    }
}

/// The pure decision behind [`ClientPeer::is_console_user`], testable
/// without an OS.
///
/// On Windows the console person is the person at the screen this daemon
/// shows, as for a consent answer: a peer in [`screen_session`]'s session,
/// the daemon's own non-zero session or, for a daemon in session 0, the
/// console session. With neither known, no Windows peer passes. A worker,
/// which the service host starts in the console session, takes the console
/// session's person. On Unix no session is read: the daemon's own uid, or
/// root.
pub fn peer_is_console_user(
    peer: &ClientPeer,
    console_session: Option<u32>,
    own_session: Option<u32>,
    own_uid: Option<u32>,
) -> bool {
    if let (Some(p), Some(s)) = (
        peer.session_id,
        screen_session(own_session, console_session),
    ) {
        return p == s;
    }
    match (peer.uid, own_uid) {
        (Some(p), Some(o)) => p == o || p == 0,
        _ => false,
    }
}

/// #2871 — the pure decision behind [`ClientPeer::may_set_console_key`]: who
/// may set a key that is the console person's call ([`CONSOLE_PERSON_KEYS`]),
/// by the endpoint the request came in on.
///
/// - **The daemon's own endpoint** ([`Scope::Full`]): the console person as
///   [`peer_is_console_user`] reads them — on Windows the session whose screen
///   this daemon shows ([`screen_session`]; the pipe admits every interactive
///   user, RDP sessions included), the daemon's own uid or root on Unix.
/// - **The person-at-the-device socket** ([`Scope::Person`]): its person. On a
///   root daemon `peer_is_console_user` reduces to "root" (the daemon's own uid
///   IS 0), so through that gate alone the person at the seat of a Linux system
///   install or a Mac's root half could set none of these — keys the code
///   itself calls theirs. Here the connection's uid, which the kernel read
///   (`SO_PEERCRED`, `getpeereid`), must be the person the socket was made for,
///   or root ([`person_peer_ok`]) — the check the listener already made before
///   a byte was read, made again where the decision is (#2871's review: with it
///   in the listener alone, no test could tell it was there). An unknown peer
///   is refused, as everywhere. On top of this the dispatcher asks the daemon
///   whether that person is STILL at the seat before it applies the change
///   ([`LocalApiState::at_the_seat_now`]).
///
/// What this does NOT widen: the person socket still refuses every key that is
/// not the console person's ([`person_may`] → [`person_socket_admits_key`]),
/// and the device-owned gates (`exec_enabled`, `ssh_enabled`,
/// `remote_config_enabled`) are not in [`CONSOLE_PERSON_KEYS`].
pub fn peer_may_set_console_key(
    peer: &ClientPeer,
    scope: Scope,
    console_session: Option<u32>,
    own_session: Option<u32>,
    own_uid: Option<u32>,
) -> bool {
    match scope {
        Scope::Full => peer_is_console_user(peer, console_session, own_session, own_uid),
        Scope::Person { owner_uid } => person_peer_ok(peer, owner_uid),
    }
}

/// The session whose screen this daemon shows, on Windows: the one whose
/// person a consent prompt asks, and whose session a Disconnect ends. Its
/// person is also the console person whose gates the daemon's own endpoint
/// keeps: a console person's keys, the recording verbs, keep busy on and the
/// external-access password ([`peer_is_console_user`],
/// [`peer_may_start_keep_busy`]).
///
/// - **Its own session**, when that is not session 0: a worker, which the
///   service host starts in the active console session, or a per-user
///   daemon, which runs where its person signed in, over RDP too. The person
///   at the console is someone else then, and is not the one asked.
/// - **The console session** (`WTSGetActiveConsoleSessionId`) for a daemon
///   in session 0, the service host.
/// - **None** when its own session cannot be read, or it runs in session 0
///   and there is no console session: no person's screen, so only SYSTEM
///   and an elevated administrator decide ([`peer_may_decide_for_the_screen`]),
///   and no Windows peer passes a console person's gate.
///
/// Never session 0: no person sits there.
pub fn screen_session(own_session: Option<u32>, console_session: Option<u32>) -> Option<u32> {
    match own_session? {
        0 => console_session.filter(|&s| s != 0),
        own => Some(own),
    }
}

/// Who may answer a consent prompt (approve or deny) or end a live session
/// (a Disconnect) over the daemon's own endpoint ([`Scope::Full`]).
///
/// Both decide what happens to a screen, and an approval lets someone see
/// and control it, so they are the answer of the person at that screen, as
/// on the person socket, where the seat is asked (#3845). The Windows pipe
/// admits every interactive user (its `IU` ace), so here the peer the OS
/// read at accept decides, never anything the client says:
/// - **SYSTEM** (`S-1-5-18`, read from the client's token; LocalService and
///   NetworkService are not SYSTEM) and **an administrator who elevated**:
///   either can change the daemon itself.
/// - **Windows**: a peer in the session whose screen this daemon shows
///   ([`screen_session`]).
/// - **Unix**: this daemon's own account, or root: who its owner-only socket
///   admits, so nothing changes there.
/// - Anything unknown: no. A peer the endpoint could not read is refused.
///
/// [`ClientPeer::is_root`] reads a uid, which a pipe client never has: on
/// Windows it is false for every peer, SYSTEM's included, so SYSTEM is
/// named here by its SID.
pub fn peer_may_decide_for_the_screen(
    peer: &ClientPeer,
    console_session: Option<u32>,
    own_session: Option<u32>,
    own_uid: Option<u32>,
) -> bool {
    if peer.sid.as_deref() == Some(SYSTEM_SID) || peer.elevated == Some(true) {
        return true;
    }
    if let Some(session) = peer.session_id {
        return screen_session(own_session, console_session) == Some(session);
    }
    matches!((peer.uid, own_uid), (Some(p), Some(o)) if p == o || p == 0)
}

/// The session this process runs in (Windows), `None` when it cannot be read
/// or on other platforms.
pub fn own_session_id() -> Option<u32> {
    #[cfg(test)]
    {
        if let Some((own, _)) = PINNED_SESSIONS.get() {
            return own;
        }
    }
    #[cfg(windows)]
    {
        process_session(std::process::id())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(test)]
thread_local! {
    /// Tests only: what this thread reads as the daemon's own session and the
    /// console session ([`own_session_id`], [`console_session_id`]), on every
    /// OS, while a test holds them pinned. A dispatch test can then stand
    /// where a daemon in another session stands, an RDP session or session 0.
    static PINNED_SESSIONS: std::cell::Cell<Option<(Option<u32>, Option<u32>)>> =
        const { std::cell::Cell::new(None) };
}

/// The active console session (Windows), `None` when there is none or on
/// other platforms.
pub fn console_session_id() -> Option<u32> {
    #[cfg(test)]
    {
        if let Some((_, console)) = PINNED_SESSIONS.get() {
            return console;
        }
    }
    #[cfg(windows)]
    {
        // SAFETY: no arguments, no preconditions.
        let s =
            unsafe { windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId() };
        (s != u32::MAX).then_some(s)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// This process's effective uid (unix), `None` elsewhere.
fn own_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        // SAFETY: geteuid never fails.
        Some(unsafe { libc::geteuid() })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Who is on the far end of a server pipe handle, from the OS: the client
/// process's session and, from its token, (FR-92 P10b) whether it runs as a
/// service account and (FR-90 P3-9-2b) as which account, elevated or not.
/// Whatever cannot be read stays `None`, which every gate reads as "no".
#[cfg(windows)]
fn pipe_client_peer(handle: std::os::windows::io::RawHandle) -> ClientPeer {
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    let mut pid = 0u32;
    // SAFETY: `handle` is a live server-end pipe handle owned by the caller for
    // the duration of this call; the out-param is a valid u32.
    if unsafe { GetNamedPipeClientProcessId(handle as _, &mut pid) } == 0 {
        return ClientPeer::UNKNOWN;
    }
    let token = process_token(pid);
    ClientPeer {
        session_id: process_session(pid),
        system_account: token.as_ref().map(|t| t.service),
        sid: token.as_ref().and_then(|t| t.sid.clone()),
        elevated: token.as_ref().and_then(|t| t.elevated),
        ..ClientPeer::UNKNOWN
    }
}

/// What a process's token says about who runs it, read in one opening of
/// the token, so every gate decides on one account.
#[cfg(windows)]
struct TokenFacts {
    /// FR-92 P10b — its user is a service account ([`sid_is_service_account`]).
    service: bool,
    /// FR-90 P3-9-2b — its user, by SID; `None` when it would not convert.
    sid: Option<String>,
    /// FR-90 P3-9-2b — whether it is elevated; `None` when that could not be
    /// read.
    elevated: Option<bool>,
}

/// The session process `pid` runs in.
#[cfg(windows)]
fn process_session(pid: u32) -> Option<u32> {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut session = 0u32;
    // SAFETY: a plain query by pid; the out-param is a valid u32.
    (unsafe { ProcessIdToSessionId(pid, &mut session) } != 0).then_some(session)
}

/// What process `pid`'s token says ([`TokenFacts`]): FR-92 P10b — whether it
/// runs as SYSTEM, LocalService or NetworkService; FR-90 P3-9-2b — as which
/// account, and whether elevated. `None` when its token cannot be opened or
/// its user read, which every gate treats as a refusal.
///
/// The token is opened by pid rather than through `ImpersonateNamedPipeClient`
/// because the peer is captured at accept time, before a byte is read, and a
/// pipe server can impersonate only after it has read from the client.
#[cfg(windows)]
fn process_token(pid: u32) -> Option<TokenFacts> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: a query-only open by pid; the handle is closed below, once.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let mut token = std::ptr::null_mut();
    // SAFETY: `process` is the live handle opened above; `token` is a valid
    // out-param.
    let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } != 0;
    // SAFETY: closes the process handle opened above, exactly once.
    unsafe { CloseHandle(process) };
    if !opened {
        return None;
    }
    let facts = token_facts(token);
    // SAFETY: closes the token opened above, exactly once.
    unsafe { CloseHandle(token) };
    facts
}

/// What `token` says ([`TokenFacts`]). `None` when its user cannot be read.
#[cfg(windows)]
fn token_facts(token: windows_sys::Win32::Foundation::HANDLE) -> Option<TokenFacts> {
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_USER, TokenElevation, TokenUser,
    };
    // A TOKEN_USER and the SID it points into. A SID is at most 68 bytes
    // (SECURITY_MAX_SID_SIZE), so 256 bytes is ample; u64 keeps the
    // structure's pointer-sized field aligned.
    let mut buf = [0u64; 32];
    let mut len = 0u32;
    // SAFETY: `token` is a live token handle with TOKEN_QUERY; `buf` is
    // writable for the length passed and aligned for TOKEN_USER.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut len,
        )
    } != 0;
    if !ok {
        return None;
    }
    // SAFETY: on success `buf` begins with a TOKEN_USER whose SID points into
    // `buf`, which outlives every use of `sid` below.
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    // SAFETY: a live token; `elevation` is sized for TokenElevation.
    let elevated = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    } != 0;
    Some(TokenFacts {
        service: sid_is_service_account(sid),
        sid: sid_text(sid),
        elevated: elevated.then_some(elevation.TokenIsElevated != 0),
    })
}

/// FR-90 P3-9-2b — `sid` as text (`S-1-5-…`), as every other place this
/// device names an account by SID writes it. `None` when it would not
/// convert.
#[cfg(windows)]
fn sid_text(sid: windows_sys::Win32::Security::PSID) -> Option<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: `sid` is a valid SID for this call; on success `text` is a
    // LocalAlloc'd, NUL-terminated wide string, freed below exactly once.
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 || text.is_null() {
        return None;
    }
    // SAFETY: `text` is NUL-terminated, so every unit read up to it is
    // inside the allocation.
    let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
    // SAFETY: `len` units from `text` were just read as the string's.
    let s = String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) }).ok();
    // SAFETY: the one allocation ConvertSidToStringSidW made, freed once.
    unsafe { LocalFree(text.cast()) };
    s
}

/// FR-92 P10b — SYSTEM (S-1-5-18), LocalService (S-1-5-19) or NetworkService
/// (S-1-5-20): the accounts services run as, and Windows' counterparts of
/// root. A person never signs in as one.
#[cfg(windows)]
fn sid_is_service_account(sid: windows_sys::Win32::Security::PSID) -> bool {
    use windows_sys::Win32::Security::{
        IsWellKnownSid, WinLocalServiceSid, WinLocalSystemSid, WinNetworkServiceSid,
    };
    [WinLocalSystemSid, WinLocalServiceSid, WinNetworkServiceSid]
        .into_iter()
        // SAFETY: `sid` is a valid SID for the duration of this call.
        .any(|kind| unsafe { IsWellKnownSid(sid, kind) } != 0)
}

/// The overlay runtime's live view of the mesh, republished on a
/// [`tokio::sync::watch`] channel whenever the netmap / carrier state changes
/// (see `overlay::runtime`). NOT a wire type — it's the daemon-internal bridge
/// between the overlay runtime (which owns `by_node` inside its single
/// `select!` loop and has no other external accessor) and the daemon's
/// [`LocalApiState`] impl, which turns it into [`Response::Status`]'s
/// `overlay_ip` + [`Response::Peers`]. Kept here (not under the overlay
/// feature) so a daemon compiled WITHOUT `overlay-l3` can still hold an empty
/// `Default` one and answer `peers` with `[]`.
#[derive(Debug, Clone, Default)]
pub struct OverlayView {
    /// This node's assigned overlay IP (the netmap `self_ip`), once joined.
    pub self_ip: Option<String>,
    /// This node's *derived* overlay IPv6, filled by the overlay runtime
    /// alongside `self_ip` (the daemon never derives — it has no `overlay`
    /// feature guarantee).
    pub self_ip6: Option<String>,
    /// Peers as the runtime currently reaches them.
    pub peers: Vec<PeerInfo>,
    /// P5 exit-node routing status (S4), filled by the overlay runtime. `None`
    /// unless this node is configured as an exit-node client. The daemon copies
    /// it verbatim into [`NodeStatus::exit_node`].
    pub exit_node: Option<ExitNodeStatus>,
    /// FR-97 P0b — why this node offers no routes it was configured to, filled
    /// by the overlay runtime. The daemon copies it verbatim into
    /// [`NodeStatus::route_offer_withheld`].
    pub route_offer_withheld: Option<String>,
    /// FR-97 P3i — what the host's firewall lets a mesh peer reach on this
    /// node's overlay adapter, probed by the overlay runtime at bring-up and
    /// every ten minutes. The daemon copies it verbatim into
    /// [`NodeStatus::host_firewall`].
    pub host_firewall: Option<HostFirewallStatus>,
    /// S2 — MagicDNS status, filled by the overlay runtime after its DNS
    /// bring-up. `None` when MagicDNS is off. The daemon copies it
    /// verbatim into [`NodeStatus::dns`].
    pub dns: Option<DnsStatus>,
    /// NAT-traversal — the srflx gather outcome, filled by the overlay runtime
    /// on every gather (success or failure). The daemon copies it verbatim
    /// into [`NodeStatus::srflx`]. `None` before the first gather.
    pub srflx: Option<SrflxStatus>,
    /// C4 stage 1 — the warm TURN/UDP allocation's state, filled by the
    /// overlay runtime on every view publish when `overlay_warm_relay` is
    /// on. The daemon copies it verbatim into [`NodeStatus::warm_relay`].
    pub warm_relay: Option<WarmRelayStatus>,
    /// PR-B1 — per-bound-direct-socket receive liveness, filled by the overlay
    /// runtime on every view publish (plane stats when the shared carrier
    /// plane is on, per-device demux stats otherwise). The daemon copies it
    /// verbatim into [`NodeStatus::direct_socks`].
    pub direct_socks: Vec<DirectSockStatus>,
    /// #32 — see [`NodeStatus::derp_inbound_drops`]. Filled by the overlay
    /// runtime on every view publish; the daemon copies it verbatim.
    pub derp_inbound_drops: Option<(u64, u64)>,
}

/// #3967 — how a connection that holds something ([`HeldForTheConnection`])
/// ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionEnd {
    /// Its far end closed it, or reading or writing it failed: the process
    /// that dialled is gone, or let it go.
    ClosedByThePeer,
    /// The daemon stopped serving it: the person socket's listener stopped
    /// (the person at the seat changed, or the daemon is stopping).
    Dropped,
}

/// #3967 — what a daemon keeps for one connection, for as long as that
/// connection is open ([`LocalApiState::consent_relaying`]). The connection's
/// loop holds it, and `on_end` runs once when the connection ends, saying how
/// ([`ConnectionEnd`]).
pub struct HeldForTheConnection {
    on_end: Option<Box<dyn FnOnce(ConnectionEnd) + Send>>,
}

impl HeldForTheConnection {
    /// Held until the connection ends; `on_end` is told how.
    pub fn new(on_end: impl FnOnce(ConnectionEnd) + Send + 'static) -> Self {
        Self {
            on_end: Some(Box::new(on_end)),
        }
    }

    /// The connection ended `how`.
    fn end(mut self, how: ConnectionEnd) {
        if let Some(on_end) = self.on_end.take() {
            on_end(how);
        }
    }
}

impl Drop for HeldForTheConnection {
    /// Dropped without [`Self::end`]: the loop that held it was cut short.
    fn drop(&mut self) {
        if let Some(on_end) = self.on_end.take() {
            on_end(ConnectionEnd::Dropped);
        }
    }
}

impl std::fmt::Debug for HeldForTheConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldForTheConnection")
            .field("held", &self.on_end.is_some())
            .finish()
    }
}

/// Read-only snapshot the daemon provides to [`handle`]. The daemon's impl
/// gathers this from its live overlay / tunnel / forward state; the trait keeps
/// the protocol unit-testable with a mock and free of daemon internals.
#[async_trait]
pub trait LocalApiState: Send + Sync {
    fn status(&self) -> NodeStatus;
    fn peers(&self) -> Vec<PeerInfo>;
    fn flows(&self) -> Vec<FlowInfo>;
    /// FR-97 P2h — what a `Status` request answers. Default: [`Self::status`].
    /// A daemon whose network view is another process's (a two-half Mac's
    /// per-user half, which has no overlay node) overrides it to ask that
    /// process; the sync read stays what everything else uses.
    async fn status_view(&self) -> NodeStatus {
        self.status()
    }
    /// FR-97 P2h — what a `Peers` request answers. Default: [`Self::peers`];
    /// overridden as [`Self::status_view`] is.
    async fn peers_view(&self) -> Vec<PeerInfo> {
        self.peers()
    }
    /// #2871 (review) — is `uid` the person at this device's seat RIGHT NOW:
    /// on Linux the person signed in at seat0, on a Mac the console user?
    /// Asked fresh by the person-at-the-device socket before it applies a
    /// `ConfigSet` ([`Scope::Person`]), and since #3845 before it takes a
    /// `ConsentDecide`: its listener follows the seat on a poll, so a
    /// connection can outlive its person's turn at the seat.
    /// #3796 — or not known yet ([`AtTheSeat::NotKnownYet`]): a daemon that
    /// asks other processes, which may not answer, waits a bounded time.
    /// Default: no — a daemon that cannot say changes nothing there.
    async fn at_the_seat_now(&self, _uid: u32) -> AtTheSeat {
        AtTheSeat::No
    }
    /// Remote-control sessions awaiting an operator consent decision (P2b).
    /// Default: none — so existing impls / mocks and the read-only contract are
    /// undisturbed; the agent daemon overrides this.
    fn consent_pending(&self) -> Vec<ConsentRequest> {
        Vec::new()
    }
    /// Apply an operator consent decision to `session_id` (P2b). Returns whether
    /// it was recorded. Default: no-op `false`.
    fn consent_decide(&self, _session_id: &str, _allow: bool) -> bool {
        false
    }
    /// #3864 — what a `ConsentPending` request answers. Default:
    /// [`Self::consent_pending`]. A one-row Mac's worker overrides it: the
    /// root half asks that Mac's questions, on a broker of its own, so the
    /// worker lists those too, asked over the root half's person socket.
    async fn consent_pending_view(&self) -> Vec<ConsentRequest> {
        self.consent_pending()
    }
    /// #3864 — what a `ConsentDecide` request answers once the endpoint's
    /// gates have passed. Default: [`Self::consent_decide`]'s verdict. A
    /// one-row Mac's worker overrides it to send an answer to a question its
    /// own broker is not asking to the root half, and passes on the root
    /// half's refusal in its own words.
    async fn consent_decide_view(&self, session_id: &str, allow: bool) -> Response {
        Response::ConsentDecided {
            ok: self.consent_decide(session_id, allow),
        }
    }
    /// #3967 — a [`Request::ConsentRelaying`] from `uid`, the person socket's
    /// own person (the dispatcher admits nobody else, root included): that
    /// person's per-user half lists this daemon's consent questions to their
    /// app. `Some` takes it, kept until the connection ends; `None` refuses
    /// it. Default: refused. A two-row Mac's root half takes it.
    fn consent_relaying(&self, _uid: u32) -> Option<HeldForTheConnection> {
        None
    }
    /// #3967 — whether this daemon is a two-row Mac's per-user half, which
    /// lists its root half's questions to its person's app and so tells the
    /// root half ([`Request::ConsentRelaying`]) for as long as it runs.
    /// Default: no.
    fn announces_consent_relay(&self) -> bool {
        false
    }
    /// FR-27 — remote-control sessions currently LIVE on this device. Distinct
    /// from [`Self::consent_pending`], which is about sessions not yet allowed
    /// to start. Default: none.
    fn rc_sessions(&self) -> Vec<RcSessionInfo> {
        Vec::new()
    }
    /// #2531 — [`Self::rc_sessions`], read by `uid`, the person the person
    /// socket serves, over that socket ([`Scope::Person`]; the dispatcher
    /// admits nobody else, root included). The daemon notes when that person
    /// last read the live sessions: it is what shows that their companion is
    /// listening, so that its banner can say a session is viewed. Default:
    /// the list, with nothing noted.
    fn rc_sessions_for_person(&self, _uid: u32) -> Vec<RcSessionInfo> {
        self.rc_sessions()
    }
    /// FR-27 — tear down a live remote-control session from the device side.
    /// Returns whether a session with that id was found and asked to stop.
    /// Default: no-op `false`.
    fn rc_disconnect(&self, _session_id: &str) -> bool {
        false
    }
    /// ICMP-ping an overlay peer by name/IP over the userspace netstack, and
    /// return a [`Response::Pong`] (or [`Response::Error`]). Async — awaited by
    /// [`serve_connection`], not the sync [`handle`]. `prefer_v6` resolves a
    /// name target to the peer's derived overlay IPv6. Default: unsupported (a
    /// node not running the netstack has no OS-free ICMP path).
    async fn ping(&self, _target: &str, _timeout_ms: u64, _prefer_v6: bool) -> Response {
        Response::Error {
            message: "ping is not supported on this node (not running the userspace netstack)"
                .into(),
        }
    }
    /// Create a daemon-driven static forward (P3b-2). Async — awaited by
    /// [`serve_connection`], not the sync [`handle`]. Returns
    /// [`Response::FlowCreated`] or [`Response::Error`]. Default: unsupported
    /// (a node that can't originate tunnels, e.g. no agent WS).
    async fn create_forward(
        &self,
        _node: &str,
        _local: u16,
        _remote: &str,
        _transport: &str,
        _start_transport: &str,
    ) -> Response {
        Response::Error {
            message: "forward origination is not supported on this node".into(),
        }
    }
    /// Create a daemon-driven SOCKS5 listener (P3b-2). Async; default
    /// unsupported.
    async fn create_socks5(&self, _node: &str, _local: u16, _transport: &str) -> Response {
        Response::Error {
            message: "socks5 origination is not supported on this node".into(),
        }
    }
    /// Stop + deregister a daemon flow by id (P3b-2). Returns whether a flow was
    /// found + killed. Default: no-op `false`.
    fn kill_flow(&self, _id: &str) -> bool {
        false
    }
    /// Declared routes + their live runtime state (P6). Default: none —
    /// a node without a route reconciler has no declared routes.
    fn route_list(&self) -> Vec<RouteInfo> {
        Vec::new()
    }
    /// Declare + persist a supervised route (P6). Async — config I/O.
    /// Default: unsupported.
    async fn route_add(&self, _route: RouteDescriptor) -> Response {
        Response::Error {
            message: "declared routes are not supported on this node".into(),
        }
    }
    /// Remove a declared route by id (P6). Async — config I/O. Default:
    /// unsupported.
    async fn route_remove(&self, _id: &str) -> Response {
        Response::Error {
            message: "declared routes are not supported on this node".into(),
        }
    }
    /// Enable/disable a declared route by id (P6). Async — config I/O.
    /// Default: unsupported.
    async fn route_set_enabled(&self, _id: &str, _enabled: bool) -> Response {
        Response::Error {
            message: "declared routes are not supported on this node".into(),
        }
    }
    /// FR-84 D1 — replace a declared route in one step (async — config
    /// I/O). Default: unsupported.
    async fn route_update(&self, _route: RouteDescriptor) -> Response {
        Response::Error {
            message: "declared routes are not supported on this node".into(),
        }
    }
    /// Rename this device — persist the new name to the daemon's own config
    /// (async — config I/O). Default: unsupported, so existing impls / mocks
    /// and the read-only contract are undisturbed; the agent daemon overrides.
    async fn set_device_name(&self, _name: &str) -> Response {
        Response::Error {
            message: "renaming is not supported on this node".into(),
        }
    }
    /// S1b — archive the stale config copy on a split-config host
    /// (async — config I/O). Default: unsupported; the agent daemon
    /// overrides.
    async fn config_cleanup_stale(&self) -> Response {
        Response::Error {
            message: "config cleanup is not supported on this node".into(),
        }
    }
    /// S2 — list the editable config surface (async — reads the config
    /// file). Default: unsupported; the agent daemon overrides.
    async fn config_entries(&self) -> Response {
        Response::Error {
            message: "config editing is not supported on this node".into(),
        }
    }
    /// S2 — set/clear one editable config key (async — config I/O).
    /// Default: unsupported; the agent daemon overrides.
    async fn config_set(&self, _key: &str, _value: Option<&str>) -> Response {
        Response::Error {
            message: "config editing is not supported on this node".into(),
        }
    }
    /// S2 — tail a daemon log file (async — file I/O). Default:
    /// unsupported; the agent daemon overrides.
    /// FR-52 gate 4 — register `password` and persist the record. Default: an
    /// older daemon answers a clean `Error` rather than a silent success.
    async fn external_password_set(&self, _password: &Secret) -> Response {
        Response::Error {
            message: "this daemon does not support external access".into(),
        }
    }

    /// FR-52 gate 4 — drop the stored record.
    async fn external_password_clear(&self) -> Response {
        Response::Error {
            message: "this daemon does not support external access".into(),
        }
    }

    /// FR-52 — report gates 3 and 4. The default is a truthful "nothing here",
    /// not an error: a client asking *whether* the feature exists must get an
    /// answer it can render, and `supported: false` is that answer.
    async fn external_password_status(&self) -> Response {
        Response::ExternalPassword(ExternalPasswordState::default())
    }

    async fn tail_log(&self, _source: &str, _max_bytes: Option<u64>) -> Response {
        Response::Error {
            message: "log tailing is not supported on this node".into(),
        }
    }
    /// Fleet RPC — relay an exec request to another device over this daemon's
    /// agent WS and await the answer (async — a full server round-trip).
    /// Default: unsupported — a node with no agent WS can't originate one.
    async fn exec_remote(
        &self,
        _node: &str,
        _shell: &str,
        _command: &str,
        _timeout_ms: u64,
    ) -> Response {
        Response::Error {
            message: "this node cannot originate remote commands (no server connection)".into(),
        }
    }

    /// Ask the server for a single-use SSH grant on another device (P6b).
    /// Default: this node has no server connection, so it cannot originate.
    async fn ssh_session(&self, _node: &str, _public_key: &str, _session_secs: u64) -> Response {
        Response::Error {
            message: "this node cannot originate SSH sessions (no server connection)".into(),
        }
    }
    /// FR-85 — start a local recording. The console-user check has already
    /// passed when this is called ([`serve_connection_as`] enforces it).
    /// Default: this build has no recorder.
    async fn record_start(&self, _opts: RecordStartOpts) -> Response {
        Response::Error {
            message: "screen recording is not available in this build".into(),
        }
    }
    /// FR-85 — stop the active recording (console user, checked by the caller).
    async fn record_stop(&self) -> Response {
        Response::Error {
            message: "screen recording is not available in this build".into(),
        }
    }
    /// FR-85 — the recorder's state.
    async fn record_status(&self) -> Response {
        Response::Recording(RecordingState::unavailable(NO_RECORDER))
    }
    /// FR-92 — keep busy's state.
    async fn keep_busy_status(&self) -> Response {
        Response::KeepBusy(KeepBusyInfo::unavailable())
    }
    /// FR-92 — stop keep busy (any admitted peer; checked by nobody, on
    /// purpose — see [`Request::KeepBusyOff`]).
    async fn keep_busy_off(&self) -> Response {
        Response::KeepBusy(KeepBusyInfo::unavailable())
    }
    /// FR-92 P10 — the person at the console turns keep busy on. The
    /// dispatcher has already checked the peer IS that person.
    async fn keep_busy_on(&self, _opts: KeepBusyStartOpts) -> Response {
        Response::KeepBusy(KeepBusyInfo::unavailable())
    }
    /// FR-85 — the recordings folder and its recordings.
    async fn recordings_list(&self) -> Response {
        Response::Error {
            message: "screen recording is not available in this build".into(),
        }
    }
    /// FR-85 — delete a recording by name (console user, checked by the caller).
    async fn recording_delete(&self, _name: &str) -> Response {
        Response::Error {
            message: "screen recording is not available in this build".into(),
        }
    }

    /// FR-84 D5b — one page of the devices this device may see, fetched from
    /// `org`'s server (async — an HTTP round-trip). Default: this node has no
    /// server to ask, which is an [`Response::Upstream`] with code
    /// `unsupported` rather than a bare error, so a client falls back the
    /// same way it does for every other upstream failure.
    async fn devices(&self, _org: &str, _query: &DevicesQuery) -> Response {
        Response::Upstream {
            code: "unsupported".into(),
            message: "this node has no server connection to list devices from".into(),
            status: None,
        }
    }

    /// FR-84 D5b — the mesh graph for `org`'s visible set (async). Default:
    /// unsupported, as for [`Self::devices`].
    async fn mesh(&self, _org: &str) -> Response {
        Response::Upstream {
            code: "unsupported".into(),
            message: "this node has no server connection to read the mesh from".into(),
            status: None,
        }
    }

    /// FR-84 D3 — decide a restart request: [`Response::DaemonRestarting`]
    /// when accepted (the implementation arms it, it does NOT exit yet), or
    /// an `Error` with the refusal. Default: this node cannot restart itself.
    async fn restart_daemon(&self, _reason: &str) -> Response {
        Response::Error {
            message: "restarting is not supported on this node".into(),
        }
    }
    /// FR-84 D3 — called by the connection loop right after an accepted
    /// [`Response::DaemonRestarting`] has been written (or its write failed —
    /// the restart was accepted and recorded either way). This is the ONLY
    /// point where the shutdown may begin, so a client never sees its
    /// connection die before it learns the restart was accepted. Default:
    /// no-op.
    fn restart_commit(&self) {}
    /// FR-84 D4 — what this device can encode, from the probe's CACHED
    /// result only (never a probe). `None` = this node does not report
    /// encoder capabilities at all (mocks, non-daemon impls); the daemon
    /// overrides and answers `not_probed` / `unsupported` / `ready`.
    fn encoder_caps(&self) -> Option<EncoderCapsSummary> {
        None
    }
    /// FR-151 — what live work this node serves ([`Request::LiveWork`]).
    /// `None` = not reported here (mocks, non-daemon impls), answered as an
    /// `Error`, which the update helper counts as live work.
    fn live_work(&self) -> Option<LiveWorkInfo> {
        None
    }
    /// FR-151 — record the person's own ask for an update
    /// ([`Request::AskForUpdate`]). `Err` carries the refusal. Default: not
    /// served here.
    fn ask_for_update(&self) -> Result<(), String> {
        Err("asking for an update is not served on this node".into())
    }
}

/// FR-85 — a recording verb's refusal, which names the screen's person (#3907).
fn not_the_console_user() -> Response {
    Response::Error {
        message: "only the person at this device's screen can start, stop or delete a \
                  recording, or change where recordings are saved"
            .into(),
    }
}

/// FR-52 — the answer to anyone but the person at this device's screen who
/// tries to open it to people outside its organization, or change how.
fn not_the_console_user_for_external_access() -> Response {
    Response::Error {
        message: "only the person at this device's screen can open it to people outside \
                  the organization, or change how"
            .into(),
    }
}

/// FR-92 P10 — the answer to a keep-busy start from anyone but the person at
/// this device's screen.
fn not_the_person_for_keep_busy() -> Response {
    Response::Error {
        message: "only the person at this device's screen can turn keep busy on here — \
                  not root or SYSTEM, not a background service, not another session \
                  (anyone may stop it)"
            .into(),
    }
}

/// FR-27 P11 — what a connection may ask, decided by WHICH socket it came in on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The daemon's own endpoints. Their ACL is the boundary, so every verb is
    /// served (the per-verb console checks above still apply).
    Full,
    /// The person-at-the-device socket of a Linux system install, and of a
    /// Mac's root half ([`serve_person_socket`]): only what that person needs
    /// to see who is viewing their screen, end it, answer a consent prompt,
    /// record it, see the devices the machine's private network lets it see
    /// and what the device can encode (#3831), and set the keys that are that
    /// person's own call (#2871).
    ///
    /// `owner_uid` is the person it was made for (#2871's review): the
    /// listener drops any connection whose kernel-read uid is neither theirs
    /// nor root's ([`person_peer_ok`]), and the per-peer gates check the same
    /// thing again here, so what a peer may set does not rest on that one
    /// call site.
    Person { owner_uid: u32 },
}

impl Scope {
    /// Is this the person-at-the-device socket?
    pub const fn is_person(self) -> bool {
        matches!(self, Scope::Person { .. })
    }
}

/// #2871 — how a [`ConsoleKey`] names the config keys the console gate
/// RESTRICTS on the daemon's own endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMatch {
    /// The key itself, by equality. `files_dir` is not `files_dir_x`.
    Exact(&'static str),
    /// Every key with this prefix: a whole surface that is one decision
    /// (`record_`, `external_`). Fail-safe as a restriction — a new
    /// `record_*` key is console-gated before anyone thinks about it — and
    /// for that reason never what the person socket ADMITS: there it would
    /// fail open (`ConsoleKey::person_socket`).
    Prefix(&'static str),
}

impl KeyMatch {
    /// Does `key` fall under this entry?
    pub fn matches(self, key: &str) -> bool {
        match self {
            KeyMatch::Exact(k) => key == k,
            KeyMatch::Prefix(p) => key.starts_with(p),
        }
    }
}

/// #2871 — one entry of [`CONSOLE_PERSON_KEYS`]: a config key (or a prefix
/// of them) that is the console person's call, and what that means on each
/// endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsoleKey {
    pub keys: KeyMatch,
    /// The FR that made it the console person's.
    pub fr: &'static str,
    /// On the daemon's own endpoint, where the ACL may admit more than that
    /// person (Windows' pipe admits every interactive user, RDP guests
    /// included), a `ConfigSet` from anyone else is refused with these words.
    pub refusal: &'static str,
    /// The keys under this entry that the person-at-the-device socket of a
    /// root daemon serves a `ConfigSet` of to the person at the seat (design A
    /// on #2871), each by EQUALITY — under a prefix entry too (#2871's
    /// review): a prefix that is a fail-safe restriction on the daemon's own
    /// endpoint would be a fail-OPEN allowlist here, admitting every future
    /// `record_*` / `external_*` key without anyone deciding it is the seat
    /// person's on a root install. A key of the entry left out stays root's
    /// on a root-mode install, with `why_not_person_socket` saying why.
    pub person_socket: &'static [&'static str],
    /// Why a key of this entry is left out of `person_socket`; empty when
    /// none is.
    pub why_not_person_socket: &'static str,
}

/// #2871 — the config keys that are the person at the console's call, as
/// one table.
///
/// Each was gated to the console person by its own FR, in its own `match`
/// arm of the dispatcher, because the daemon's own endpoint may admit more
/// than that person: Windows' pipe admits every interactive user (an RDP
/// guest must not steer where another person's files land, or switch off the
/// check on the browsers that connect to their screen). This table is those
/// arms, and its entries' `person_socket` lists are the person-at-the-device
/// socket's allowlist for `ConfigSet` ([`person_socket_admits_key`]), exact
/// keys only: on a root daemon the console gate alone reduces to "root", so
/// until design A these keys — the code's own words call them the console
/// person's — were unsettable from the seat of every root-mode Unix install.
///
/// Every key here is one the console person can already set on Windows and
/// on a per-user install. ⚠️ What is NOT here, by decision: the device-owned
/// gates `exec_enabled`, `ssh_enabled` and `remote_config_enabled` — whether
/// the person at the seat may switch them is a policy call the operator has
/// not made (#2871), so on a root daemon they stay root's. Locked by
/// `the_console_person_key_table_is_the_person_sockets_allowlist`.
pub const CONSOLE_PERSON_KEYS: &[ConsoleKey] = &[
    // FR-85 — where recordings of this console's screen are written, and
    // whether a remote controller may record it, with its audio. The
    // recorder writes as the console user, never as root. A prefix: on the
    // daemon's own endpoint the whole surface is one decision. On the person
    // socket the two remote switches are the person's, and `record_dir` is
    // not (#2871): on a root-mode install it is the whole device's folder.
    ConsoleKey {
        keys: KeyMatch::Prefix("record_"),
        fr: "FR-85",
        refusal: "only the person at this device's screen can start, stop or delete a \
                  recording, or change where recordings are saved",
        person_socket: &["record_remote_enabled", "record_remote_audio"],
        why_not_person_socket: "`record_dir` is where every recording on the device is saved: on \
                                a root-mode install it stays root's, pending a check of the \
                                folder each time a recording starts",
    },
    // FR-84 D4 — where files dropped into the console user's session land:
    // one must not steer another person's incoming files (say, into their
    // Startup folder). Equality, not a prefix match. A root writer stays
    // inside the active user's profile (`files::validate_files_dir_setting`,
    // run with the daemon's own identity before the save).
    ConsoleKey {
        keys: KeyMatch::Exact("files_dir"),
        fr: "FR-84 D4",
        refusal: "only the person at this device's screen can change where incoming files \
                  land",
        person_socket: &["files_dir"],
        why_not_person_socket: "",
    },
    // FR-92 — whether a controller may keep this console's pointer moving:
    // it is the console person's mouse.
    ConsoleKey {
        keys: KeyMatch::Exact("keep_busy_enabled"),
        fr: "FR-92",
        refusal: "only the person at this device's screen can change whether keep busy is \
                  allowed here",
        person_socket: &["keep_busy_enabled"],
        why_not_person_socket: "",
    },
    // FR-99 — whether a controller may cover this console's screen: it is
    // the console person who would sit in front of the curtain.
    ConsoleKey {
        keys: KeyMatch::Exact("privacy_mode_allowed"),
        fr: "FR-99",
        refusal: "only the person at this device's screen can change whether privacy mode \
                  is allowed here",
        person_socket: &["privacy_mode_allowed"],
        why_not_person_socket: "",
    },
    // FR-99 P3 — whether this console's screen is locked when a remote
    // session ends: it is the console person who would have to sign in again.
    ConsoleKey {
        keys: KeyMatch::Exact("lock_on_end"),
        fr: "FR-99 P3",
        refusal: "only the person at this device's screen can change whether this computer \
                  locks when a remote session ends",
        person_socket: &["lock_on_end"],
        why_not_person_socket: "",
    },
    // FR-164 — how this device reads its console's lock, and its kill
    // switch: set at the device, as `lock_on_end` is, never pushed, and on
    // the daemon's own endpoint by the console person, who can already set
    // `lock_on_end`. Kept off the person socket.
    ConsoleKey {
        keys: KeyMatch::Exact("lock_from_session"),
        fr: "FR-164",
        refusal: "only the person at this device's screen can change how it reads whether \
                  its screen is locked",
        person_socket: &[],
        why_not_person_socket: "how the device reads its console's lock, a kill switch for \
                                every part that reads it, not the person's own screen or \
                                session: on a root-mode install it stays root's",
    },
    // FR-164 P2a — how the device's lock readings wait, and its kill switch:
    // set where `lock_from_session` is, by whom it is, for the same reasons.
    ConsoleKey {
        keys: KeyMatch::Exact("lock_one_flight"),
        fr: "FR-164",
        refusal: "only the person at this device's screen can change how its lock readings \
                  wait",
        person_socket: &[],
        why_not_person_socket: "how the device's lock readings wait, a kill switch for every \
                                part that reads the lock, not the person's own screen or \
                                session: on a root-mode install it stays root's",
    },
    // FR-108 — whether a controller's display match may switch this
    // console's display mode: it is the console person whose screen would
    // change.
    ConsoleKey {
        keys: KeyMatch::Exact("display_match"),
        fr: "FR-108",
        refusal: "only the person at this device's screen can change whether a remote \
                  session may switch this display",
        person_socket: &["display_match"],
        why_not_person_socket: "",
    },
    // FR-100 P1c — whether this device checks the browsers that connect to
    // it: switching the check off weakens the console person's OWN remote
    // access, and the pipe admits RDP guests and non-admins too.
    ConsoleKey {
        keys: KeyMatch::Exact("peer_auth"),
        fr: "FR-100 P1c",
        refusal: "only the person at this device's screen can change whether this device \
                  checks the browsers that connect to it",
        person_socket: &["peer_auth"],
        why_not_person_socket: "",
    },
    // FR-101 P2b — what a remote session may take from this console: its
    // clipboard, its files, its audio. Three exact keys, one decision.
    ConsoleKey {
        keys: KeyMatch::Exact("rc_clipboard"),
        fr: "FR-101 P2b",
        refusal: "only the person at this device's screen can change what a remote session \
                  may use here (clipboard, files, audio)",
        person_socket: &["rc_clipboard"],
        why_not_person_socket: "",
    },
    ConsoleKey {
        keys: KeyMatch::Exact("rc_files"),
        fr: "FR-101 P2b",
        refusal: "only the person at this device's screen can change what a remote session \
                  may use here (clipboard, files, audio)",
        person_socket: &["rc_files"],
        why_not_person_socket: "",
    },
    ConsoleKey {
        keys: KeyMatch::Exact("rc_audio"),
        fr: "FR-101 P2b",
        refusal: "only the person at this device's screen can change what a remote session \
                  may use here (clipboard, files, audio)",
        person_socket: &["rc_audio"],
        why_not_person_socket: "",
    },
    // FR-101 P1b — whether this device may reach its server without TLS.
    // Console-gated on the daemon's own endpoint so that an RDP guest cannot
    // downgrade the device's link — an upper bound on who may touch it, not a
    // statement that the person at the seat owns it: it is about the device's
    // server link, not their screen or session. On a root-mode install it
    // stays root's.
    ConsoleKey {
        keys: KeyMatch::Exact("allow_plaintext_server"),
        fr: "FR-101 P1b",
        refusal: "only the person at this device's screen can let it reach its server \
                  without TLS",
        person_socket: &[],
        why_not_person_socket: "the device's server link, not the person's screen or session: \
                                a root daemon's TLS posture is its administrator's",
    },
    // FR-52 — whether someone OUTSIDE the organization may take this
    // console's screen at all: gates 3–5 are the console person's to give. A
    // prefix, like `record_`: the whole surface is one decision. (The
    // password behind gate 4, `ExternalPasswordSet` / `Clear`, is a verb, not
    // a key, and is NOT admitted on the person socket here: `sudo roomler rc
    // password …` on a system install.)
    ConsoleKey {
        keys: KeyMatch::Prefix("external_"),
        fr: "FR-52",
        refusal: "only the person at this device's screen can open it to people outside \
                  the organization, or change how",
        person_socket: &[
            "external_access_enabled",
            "external_consent_mode",
            "external_max_permissions",
        ],
        why_not_person_socket: "",
    },
];

/// #2871 — the [`CONSOLE_PERSON_KEYS`] entry `key` falls under, if any. First
/// match wins; the table has no overlapping entries (locked by its test).
pub fn console_person_key(key: &str) -> Option<&'static ConsoleKey> {
    CONSOLE_PERSON_KEYS.iter().find(|k| k.keys.matches(key))
}

/// #2871 — does the person-at-the-device socket serve `ConfigSet` of `key`
/// to the person at the seat? Exactly the keys a [`CONSOLE_PERSON_KEYS`] entry
/// lists in `person_socket`, by EQUALITY, never by its prefix (#2871's review:
/// `record_anything_new` is console-gated and still refused here); every other
/// key — the device-owned gates, the overlay, SSH, the updater, an unknown
/// key — is refused there ([`not_on_the_person_socket_for_key`]).
pub fn person_socket_admits_key(key: &str) -> bool {
    console_person_key(key).is_some_and(|k| k.person_socket.contains(&key))
}

/// #2871 — the console gate's refusal for `key`, in that key's own words. For
/// a key outside the table (unreachable under the dispatcher's guard) the
/// recording gate's words, which are the oldest.
fn console_key_refusal(key: &str) -> Response {
    match console_person_key(key) {
        Some(k) => Response::Error {
            message: k.refusal.into(),
        },
        None => not_the_console_user(),
    }
}

/// FR-27 P11 — may the person-at-the-device socket serve this request?
///
/// ⚠️ Exhaustive on purpose, with no `_` arm. A verb added to [`Request`]
/// must be put on one side of this line by hand, so the person socket can
/// never pick up a new administrative verb by default. The allowed set is the
/// safety surface the companion draws for the person: the status that says
/// the service is up, the sessions behind the "Being viewed by …" banner, its
/// Disconnect, the consent prompt and its answer, and whether a recording is
/// running (the tray turns red). FR-97 P2g adds the companion's Devices page,
/// and P2h the live links its Connection column and Overview read. FR-85 P2e
/// adds recording that person's own screen, and #2871 (design A) the
/// configuration: the listing, read-only but for the keys that are the
/// console person's call, and `ConfigSet` of exactly those
/// ([`person_socket_admits_key`]). #3831 adds what this device can encode,
/// the Overview's card, from the probe's cached summary.
pub fn person_may(req: &Request) -> bool {
    match req {
        Request::Status
        | Request::RcSessions
        | Request::RcDisconnect { .. }
        | Request::ConsentPending
        | Request::ConsentDecide { .. }
        | Request::RecordStatus
        // FR-92 — keep busy moves the person's own pointer: they must see it
        // and be able to stop it from the companion, even on a system
        // install where this socket is all they can reach. P10 — and turn it
        // on: this socket's ACL admits only that person (the start is gated
        // again, on the peer, in the dispatcher).
        | Request::KeepBusyStatus
        | Request::KeepBusyOff
        | Request::KeepBusyOn { .. }
        // FR-97 P2g — the companion's Devices page and mesh graph: the devices
        // THIS machine's private network lets it see. Read-only. The server
        // shapes the list by the machine's own overlay ACL, and the person
        // can search, sort and page it but not widen it. Windows serves the
        // same to its interactive users (the pipe's `IU` ace). A Mac's
        // per-user half asks for it here, because only the root half is on
        // the network; before this it listed itself alone.
        | Request::Devices { .. }
        | Request::Mesh { .. }
        // FR-97 P2h — the live state of this machine's links to those devices
        // (online, direct or relayed, round trip), which the Devices page's
        // Connection column and Overview's count read. Read-only, and served
        // without the endpoints and probe detail (`person_view`).
        | Request::Peers
        // FR-85 P2e — this person's own screen, into this person's own folder.
        // The recorder runs as them and the daemon lists and deletes as them
        // (`RecordingManager`), so this reaches nothing they could not reach
        // themselves. The Recordings view needs the list to show anything,
        // and the start is gated again, on the peer, in the dispatcher. Whether
        // a controller may make one is the console person's key, set below by
        // name (#2871); where recordings go stays root's on a root-mode install.
        | Request::RecordStart { .. }
        | Request::RecordStop
        | Request::RecordingsList
        | Request::RecordingDelete { .. }
        // #2871 (design A) — the configuration listing. Secrets are never on
        // this surface (`config_surface`), Windows serves it to every
        // interactive user, and the companion needs it to show the root
        // daemon's switches — the device-owned gates read-only, with the
        // administrator's command — instead of another daemon's file. Every
        // key the person socket does not serve a `ConfigSet` of is marked
        // `read_only` on the way out (`person_view`).
        | Request::ConfigGet
        // #3831 — what this device can encode: the Overview's "Hardware video
        // encoding" card, which read Error on every Linux system install
        // while this socket refused it. It can go here because the answer is
        // read-only and cached: `handle` asks `LocalApiState::encoder_caps`,
        // which the daemon answers with `caps::summarize_cached`, a
        // `OnceLock::get` and lock reads of what the probe already found plus
        // the denylist from its env and config. That never starts a probe or
        // runs vendor driver code (`not_probed_never_triggers_a_probe` pins
        // it), and it changes nothing on the host. The denylist and the
        // preference it reports are on the configuration listing above
        // already, and Windows serves the verb to every interactive user.
        | Request::EncoderCaps
        // #3967 — a two-row Mac's per-user half says it lists the root
        // half's consent questions to its person's app. It reads nothing and
        // grants nothing: it decides only whether the root half counts that
        // person's app as its questions' surface, which nobody but that
        // person can reach anyway. The dispatcher takes it only from the
        // socket's own person, never root, and only for as long as the
        // connection stays open.
        | Request::ConsentRelaying => true,
        // #2871 (design A) — and `ConfigSet` of exactly the keys that are the
        // console person's call (`CONSOLE_PERSON_KEYS`): where their incoming
        // files land, whether a controller may record their screen, what a
        // remote session may use on it, privacy, lock on end, display match,
        // the browser check, external access. Not where recordings are saved,
        // not the device-owned gates, not the overlay, SSH or the
        // updater, and not an unknown key — each refused with the key's name
        // and the `sudo` command (`not_on_the_person_socket_for_key`). The
        // dispatcher gates the peer again (`may_set_console_key`), and the
        // listener checked its uid against the seat's person before that.
        Request::ConfigSet { key, .. } => person_socket_admits_key(key),
        Request::Flows
        | Request::Ping { .. }
        | Request::CreateForward { .. }
        | Request::CreateSocks5 { .. }
        | Request::KillFlow { .. }
        | Request::RouteList
        | Request::RouteAdd { .. }
        | Request::RouteRemove { .. }
        | Request::RouteSetEnabled { .. }
        | Request::RouteUpdate { .. }
        | Request::SetDeviceName { .. }
        | Request::ConfigCleanupStale
        // FR-52 — the device-held external-access password: a verb, not a
        // key, and administrative here (`sudo roomler rc password …` on a
        // system install) even now that the `external_*` keys are the
        // person's (#2871): admitting it is the follow-up that decision
        // left open.
        | Request::ExternalPasswordSet { .. }
        | Request::ExternalPasswordClear
        | Request::ExternalPasswordStatus
        | Request::TailLog { .. }
        | Request::ExecRemote { .. }
        | Request::SshSession { .. }
        // FR-151 — the root update helper's read of live work, and the record
        // of a person's own ask for an update. The first lists the root
        // half's SSH connections and runs, which this socket lists nowhere
        // else. The second must never reach a root daemon from a person: a
        // root daemon's record lets an update install over everything. The
        // helper asks the system socket, and a person asks their own daemon.
        | Request::LiveWork
        | Request::AskForUpdate
        | Request::RestartDaemon { .. } => false,
    }
}

/// FR-97 P2h — an answer as the person socket serves it. `Peers` keeps what
/// the companion draws (the link: online, direct or relayed and over what,
/// round trip, last seen) and loses what only an administrator debugging a
/// path needs: the endpoints of either end and of the relay (`relay_local`,
/// `relay_dst`, `relay_server`), the carrier's forensic snapshot (`debug`), the
/// path decision (`why`) and the prober's measurements (`probes`). Those name
/// other devices' public and LAN addresses. Everything else passes as it is.
///
/// #2871 — a `ConfigEntries` listing is served whole (no secret is on the
/// surface), with every key this socket does NOT serve a `ConfigSet` of
/// marked [`READ_ONLY_ROOT_ONLY`]: the companion renders those rows without
/// a control and with the administrator's command, and the CLI's `config ls`
/// marks them. The marks are the daemon's own truth about THIS connection,
/// so no client keeps a list of its own.
pub fn person_view(resp: Response) -> Response {
    match resp {
        Response::Peers(mut peers) => {
            for p in &mut peers {
                p.relay_local = None;
                p.relay_dst = None;
                p.relay_server = None;
                p.debug = None;
                p.why = None;
                p.probes.clear();
            }
            Response::Peers(peers)
        }
        Response::ConfigEntries(mut entries) => {
            for e in &mut entries {
                if !person_socket_admits_key(&e.key) {
                    e.read_only = Some(READ_ONLY_ROOT_ONLY.into());
                }
            }
            Response::ConfigEntries(entries)
        }
        other => other,
    }
}

/// FR-27 P11 — the answer to anything else on the person-at-the-device socket.
fn not_on_the_person_socket() -> Response {
    Response::Error {
        message: "this is the person-at-the-device socket of a system install: it shows who is \
                  viewing this screen, ends it, answers consent prompts, records this screen, \
                  lists the devices this machine's private network reaches, its links to them \
                  and what this device can encode, and shows this device's settings, changing \
                  only the ones that are the person at the device's own call. Everything else \
                  goes to the daemon's own socket — run `sudo roomler …`"
            .into(),
    }
}

/// #2871 — the answer to a `ConfigSet` on the person-at-the-device socket of
/// a key it does not serve: the device-owned gates, the overlay, SSH, the
/// updater, an unknown key. Names the key and the administrator's command, and
/// keeps the phrase every client already recognises a person-socket refusal by
/// ("person-at-the-device socket"); the listing says the same per key as
/// [`ConfigEntry::read_only`] = [`READ_ONLY_ROOT_ONLY`].
fn not_on_the_person_socket_for_key(key: &str) -> Response {
    Response::Error {
        message: format!(
            "`{key}` is an administrator's on this device: this is the person-at-the-device \
             socket of a system install, which serves that key read-only. Only the settings \
             that are the person at the device's own call change here (where incoming files \
             land, whether a controller may record, what a remote session may use, privacy, \
             external access). Run `sudo roomler config set {key} <value>`"
        ),
    }
}

/// #3796 — whether a uid is the person at this device's seat right now, as
/// the daemon could tell it in time ([`LocalApiState::at_the_seat_now`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtTheSeat {
    /// That uid is the person at the seat.
    Yes,
    /// Someone else, nobody, or a daemon that cannot say.
    No,
    /// Who is at the seat gave no answer within the daemon's wait (logind
    /// stopped, say), or the daemon's lookup failed (#3845): not known yet.
    /// A `ConfigSet` or a `ConsentDecide` is refused with
    /// [`CANNOT_TELL_WHO_IS_AT_THE_SCREEN`], which asks for a retry, never
    /// as if the person had left.
    NotKnownYet,
}

/// #3711, #3796, #3830 — the answer when who is signed in at this computer's
/// screen is not known in time on a Linux system install: a read, a received
/// file, a files folder's set (`files::CANNOT_TELL`), a recording's start
/// (`Refusal::NotKnownYet`), and a `ConfigSet` or (#3845) a `ConsentDecide`
/// over the person socket. A retry asks again.
pub const CANNOT_TELL_WHO_IS_AT_THE_SCREEN: &str =
    "Could not tell who is signed in at this computer's screen. Try again.";

/// #2871 (review) — is the peer of a person-socket connection the person at
/// the seat RIGHT NOW ([`LocalApiState::at_the_seat_now`])? A peer the kernel
/// said nothing about never is.
async fn still_at_the_seat(state: &dyn LocalApiState, peer: &ClientPeer) -> AtTheSeat {
    match peer.uid {
        Some(uid) => state.at_the_seat_now(uid).await,
        None => AtTheSeat::No,
    }
}

/// #2871 (review) — the answer to a `ConfigSet` on the person-at-the-device
/// socket from an account that is no longer the person at the seat: the seat
/// changed while this connection stayed open (the listener moves within a few
/// seconds), or the daemon cannot tell who is there.
fn not_at_the_seat_now(key: &str) -> Response {
    Response::Error {
        message: format!(
            "`{key}` was not changed: the person-at-the-device socket changes a setting only for \
             the person signed in at this device's own screen, and that is not this account right \
             now (the seat changed since this connection opened). Change it from the device's \
             screen, or as an administrator: `sudo roomler config set {key} <value>`"
        ),
    }
}

/// #3845 — the answer to a consent answer on the person-at-the-device socket
/// from an account that is not the person at the seat now: the seat changed
/// while this connection stayed open, or nobody is signed in there.
fn not_at_the_seat_to_answer() -> Response {
    Response::Error {
        message: "The answer was not taken: only the person signed in at this device's own \
                  screen answers a request to see or control it, and that is not this account \
                  right now (the seat changed since this connection opened)."
            .into(),
    }
}

/// The answer to a consent answer (`ending` false) or a Disconnect (`ending`
/// true) on the daemon's own endpoint from a peer
/// [`peer_may_decide_for_the_screen`] does not admit. Nothing is decided,
/// and the refusal is on the record.
fn not_the_screens_person(peer: &ClientPeer, ending: bool) -> Response {
    tracing::warn!(
        peer_session = ?peer.session_id,
        peer_uid = ?peer.uid,
        peer_elevated = ?peer.elevated,
        screen_session = ?screen_session(own_session_id(), console_session_id()),
        verb = if ending { "rc_disconnect" } else { "consent_decide" },
        "localapi: refused, from a caller that is not the person at this device's screen, \
         SYSTEM or an elevated administrator"
    );
    let message = if ending {
        "The session was not ended: only the person signed in at this device's screen ends a \
         session on it from here, or SYSTEM, or an administrator from an elevated prompt. This \
         caller is none of those."
    } else {
        "The answer was not taken: only the person signed in at this device's screen answers a \
         request to see or control it, or SYSTEM, or an administrator from an elevated prompt. \
         This caller is none of those."
    };
    Response::Error {
        message: message.into(),
    }
}

/// Pure dispatch: map a [`Request`] to a [`Response`] over a state snapshot.
/// No I/O — the pipe listener (P1-cont) reads a JSON line, deserialises a
/// [`Request`], calls this, and writes the [`Response`] back.
pub fn handle(req: &Request, state: &dyn LocalApiState) -> Response {
    match req {
        Request::Status => Response::Status(Box::new(state.status())),
        Request::Peers => Response::Peers(state.peers()),
        Request::Flows => Response::Flows(state.flows()),
        Request::ConsentPending => Response::ConsentPending(state.consent_pending()),
        Request::ConsentDecide { session_id, allow } => Response::ConsentDecided {
            ok: state.consent_decide(session_id, *allow),
        },
        Request::RcSessions => Response::RcSessions(state.rc_sessions()),
        Request::RcDisconnect { session_id } => Response::RcDisconnected {
            ok: state.rc_disconnect(session_id),
        },
        Request::KillFlow { id } => Response::FlowKilled {
            ok: state.kill_flow(id),
        },
        Request::RouteList => Response::Routes(state.route_list()),
        // FR-84 D4 — sync by contract: a cached read, never a probe.
        Request::EncoderCaps => match state.encoder_caps() {
            Some(summary) => Response::EncoderCaps(summary),
            None => Response::Error {
                message: "encoder capabilities are not reported on this node".into(),
            },
        },
        // FR-151 — sync by contract: counts the daemon already holds.
        Request::LiveWork => match state.live_work() {
            Some(info) => Response::LiveWork(info),
            None => Response::Error {
                message: "live work is not reported on this node".into(),
            },
        },
        Request::AskForUpdate => match state.ask_for_update() {
            Ok(()) => Response::UpdateAskRecorded,
            Err(message) => Response::Error { message },
        },
        // `Ping` / `Create*` / the mutating `Route*` verbs are async —
        // intercepted in `serve_connection` before this sync dispatch runs.
        // These arms only satisfy match exhaustiveness.
        Request::Ping { .. }
        | Request::CreateForward { .. }
        | Request::CreateSocks5 { .. }
        | Request::RouteAdd { .. }
        | Request::RouteRemove { .. }
        | Request::RouteSetEnabled { .. }
        | Request::RouteUpdate { .. }
        | Request::SetDeviceName { .. }
        | Request::ConfigCleanupStale
        | Request::ConfigGet
        | Request::ConfigSet { .. }
        | Request::ExternalPasswordSet { .. }
        | Request::ExternalPasswordClear
        | Request::ExternalPasswordStatus
        | Request::TailLog { .. }
        | Request::ExecRemote { .. }
        | Request::SshSession { .. }
        | Request::RecordStart { .. }
        | Request::RecordStop
        | Request::RecordStatus
        | Request::KeepBusyStatus
        | Request::KeepBusyOff
        | Request::KeepBusyOn { .. }
        | Request::RecordingsList
        | Request::RecordingDelete { .. }
        | Request::Devices { .. }
        | Request::Mesh { .. }
        | Request::ConsentRelaying
        | Request::RestartDaemon { .. } => Response::Error {
            message: "this verb must be served on the async path".into(),
        },
    }
}

/// Serve one LocalAPI client connection to completion: read
/// newline-delimited JSON [`Request`]s, [`handle`] each against `state`,
/// write the newline-delimited JSON [`Response`] back, and loop until the
/// client closes the stream (EOF). A line that isn't a valid `Request`
/// gets an [`Response::Error`] and the connection stays open (so a client
/// can recover). **Transport-agnostic** — the platform listeners (Windows
/// named pipe with an ACL'd security descriptor, unix socket; P1-cont)
/// accept a connection and hand the accepted stream here. The daemon
/// spawns one task per connection: `serve_connection(stream, state.as_ref())`.
pub async fn serve_connection<S>(stream: S, state: &dyn LocalApiState) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    serve_connection_as(stream, state, ClientPeer::UNKNOWN).await
}

/// [`serve_connection`] with the peer the listener identified at accept time.
/// FR-85: the recording verbs and a `ConfigSet` of any `record_*` key require
/// [`ClientPeer::is_console_user`]; a consent answer and a Disconnect require
/// [`ClientPeer::may_decide_for_the_screen`]. An unknown peer fails both.
pub async fn serve_connection_as<S>(
    stream: S,
    state: &dyn LocalApiState,
    peer: ClientPeer,
) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    serve_connection_scoped(stream, state, peer, Scope::Full).await
}

/// [`serve_connection_as`] under a [`Scope`]. FR-27 P11: on a
/// [`Scope::Person`] connection, a request [`person_may`] does not allow is
/// answered with a refusal before it reaches any handler.
pub async fn serve_connection_scoped<S>(
    stream: S,
    state: &dyn LocalApiState,
    peer: ClientPeer,
    scope: Scope,
) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (rd, mut wr) = tokio::io::split(stream);
    let mut lines = tokio::io::BufReader::new(rd).lines();
    // #3967 — what this connection holds for as long as it stays open: a
    // per-user half's `ConsentRelaying`. Ended below when the loop ends
    // (the peer closed it, or it failed); dropped with this future when the
    // listener stops serving it.
    let mut held: Option<HeldForTheConnection> = None;
    let served: std::io::Result<()> = async {
        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let resp = match serde_json::from_str::<Request>(&line) {
                // #2871 — on the person-at-the-device socket, a `ConfigSet` of a
                // key that is not the console person's is refused by name, with
                // the administrator's command.
                Ok(Request::ConfigSet { ref key, .. })
                    if scope.is_person() && !person_socket_admits_key(key) =>
                {
                    not_on_the_person_socket_for_key(key)
                }
                // FR-27 P11 — on the person-at-the-device socket, anything but the
                // safety surface is refused before any handler runs.
                Ok(ref req) if scope.is_person() && !person_may(req) => not_on_the_person_socket(),
                // The async verbs — await them here; everything else is a pure sync
                // dispatch through `handle`.
                // FR-97 P2h — the network view, which a daemon may take from
                // another process (a two-half Mac's root half).
                Ok(Request::Status) => Response::Status(Box::new(state.status_view().await)),
                Ok(Request::Peers) => Response::Peers(state.peers_view().await),
                // #3864 — and the consent questions, which a one-row Mac's
                // worker lists from the root half too.
                Ok(Request::ConsentPending) => {
                    Response::ConsentPending(state.consent_pending_view().await)
                }
                // #3967 — a two-row Mac's per-user half says it lists them,
                // over the root half's person socket: taken only from that
                // socket's own person, never root, and held on this
                // connection.
                Ok(Request::ConsentRelaying) => match scope {
                    Scope::Person { owner_uid }
                        if owner_uid != 0 && peer.uid == Some(owner_uid) =>
                    {
                        if held.is_none() {
                            held = state.consent_relaying(owner_uid);
                        }
                        if held.is_some() {
                            Response::ConsentRelayingTaken
                        } else {
                            Response::Error {
                                message: CONSENT_RELAYING_NOT_TAKEN.into(),
                            }
                        }
                    }
                    _ => Response::Error {
                        message: CONSENT_RELAYING_NOT_HERE.into(),
                    },
                },
                // #2531 — the live sessions, as the person this socket serves
                // reads them: the daemon notes the read, which is what shows
                // that their companion is listening. Root, and every other
                // endpoint, reads them as before, and nothing is noted.
                Ok(Request::RcSessions) => match scope {
                    Scope::Person { owner_uid }
                        if owner_uid != 0 && peer.uid == Some(owner_uid) =>
                    {
                        Response::RcSessions(state.rc_sessions_for_person(owner_uid))
                    }
                    _ => Response::RcSessions(state.rc_sessions()),
                },
                Ok(Request::Ping {
                    target,
                    timeout_ms,
                    prefer_v6,
                }) => state.ping(&target, timeout_ms, prefer_v6).await,
                Ok(Request::CreateForward {
                    node,
                    local,
                    remote,
                    transport,
                    start_transport,
                }) => {
                    state
                        .create_forward(&node, local, &remote, &transport, &start_transport)
                        .await
                }
                Ok(Request::CreateSocks5 {
                    node,
                    local,
                    transport,
                }) => state.create_socks5(&node, local, &transport).await,
                Ok(Request::RouteAdd { route }) => state.route_add(route).await,
                Ok(Request::RouteRemove { id }) => state.route_remove(&id).await,
                Ok(Request::RouteSetEnabled { id, enabled }) => {
                    state.route_set_enabled(&id, enabled).await
                }
                Ok(Request::RouteUpdate { route }) => state.route_update(route).await,
                Ok(Request::SetDeviceName { name }) => state.set_device_name(&name).await,
                Ok(Request::ConfigCleanupStale) => state.config_cleanup_stale().await,
                Ok(Request::ConfigGet) => state.config_entries().await,
                // The keys that are the console person's call — where their
                // recordings and incoming files land (FR-85, FR-84 D4), keep
                // busy (FR-92), privacy mode and lock on end (FR-99), how the
                // console's lock is read (FR-164), display match (FR-108),
                // the browser check (FR-100 P1c), what a
                // session may use (FR-101 P2b), the TLS escape (FR-101 P1b),
                // external access (FR-52) — are ONE table, `CONSOLE_PERSON_KEYS`
                // (#2871), each refused in its own words to anyone but that
                // person: on the daemon's own endpoint the session whose screen
                // the daemon shows (`screen_session`) or the daemon's uid (the
                // pipe admits every interactive user), on the person socket its
                // person (`may_set_console_key`).
                Ok(Request::ConfigSet { key, .. })
                    if console_person_key(&key).is_some() && !peer.may_set_console_key(scope) =>
                {
                    console_key_refusal(&key)
                }
                // #2871 (review) — and on the person socket the seat is asked
                // again, fresh, before anything is written: the listener follows
                // the seat on a poll, so a connection can outlive its person's
                // turn there, and these settings are the person AT the seat's.
                // Root is root on every endpoint.
                Ok(Request::ConfigSet { key, value }) if scope.is_person() && !peer.is_root() => {
                    match still_at_the_seat(state, &peer).await {
                        AtTheSeat::Yes => state.config_set(&key, value.as_deref()).await,
                        AtTheSeat::No => not_at_the_seat_now(&key),
                        // #3796 — not known in time: a retry asks again
                        // (#3711: a timeout refuses), never "the seat changed".
                        AtTheSeat::NotKnownYet => Response::Error {
                            message: CANNOT_TELL_WHO_IS_AT_THE_SCREEN.into(),
                        },
                    }
                }
                Ok(Request::ConfigSet { key, value }) => {
                    state.config_set(&key, value.as_deref()).await
                }
                // #3845 — and so is a consent answer, an approval or a denial:
                // it lets someone see and control this screen, so it must come
                // from whoever is at the seat NOW, never over a connection that
                // outlived its person's turn there. Root is root everywhere.
                Ok(Request::ConsentDecide { session_id, allow })
                    if scope.is_person() && !peer.is_root() =>
                {
                    match still_at_the_seat(state, &peer).await {
                        AtTheSeat::Yes => state.consent_decide_view(&session_id, allow).await,
                        AtTheSeat::No => not_at_the_seat_to_answer(),
                        AtTheSeat::NotKnownYet => Response::Error {
                            message: CANNOT_TELL_WHO_IS_AT_THE_SCREEN.into(),
                        },
                    }
                }
                // And on the daemon's own endpoint a consent answer and a
                // Disconnect come from the person at the screen this daemon
                // shows, SYSTEM or an elevated administrator, as the OS read
                // the peer at accept: the Windows pipe admits every interactive
                // user. A peer it could not read is refused. Any scope but the
                // person socket's, so a new one starts refused.
                Ok(Request::ConsentDecide { .. })
                    if !scope.is_person() && !peer.may_decide_for_the_screen() =>
                {
                    not_the_screens_person(&peer, false)
                }
                // #3864 — an answer past its gates: the daemon's view of it.
                Ok(Request::ConsentDecide { session_id, allow }) => {
                    state.consent_decide_view(&session_id, allow).await
                }
                Ok(Request::RcDisconnect { .. })
                    if !scope.is_person() && !peer.may_decide_for_the_screen() =>
                {
                    not_the_screens_person(&peer, true)
                }
                Ok(Request::ExternalPasswordSet { .. } | Request::ExternalPasswordClear)
                    if !peer.is_console_user() =>
                {
                    not_the_console_user_for_external_access()
                }
                Ok(Request::ExternalPasswordSet { password }) => {
                    state.external_password_set(&password).await
                }
                Ok(Request::ExternalPasswordClear) => state.external_password_clear().await,
                // Read-only, and it never carries the record: anyone may ask.
                Ok(Request::ExternalPasswordStatus) => state.external_password_status().await,
                Ok(Request::TailLog { source, max_bytes }) => {
                    state.tail_log(&source, max_bytes).await
                }
                Ok(Request::ExecRemote {
                    node,
                    shell,
                    command,
                    timeout_ms,
                }) => state.exec_remote(&node, &shell, &command, timeout_ms).await,
                Ok(Request::SshSession {
                    node,
                    public_key,
                    session_secs,
                }) => state.ssh_session(&node, &public_key, session_secs).await,
                // FR-85 — recording. Reading state is open to every local client;
                // starting, stopping and deleting are the console user's alone.
                Ok(Request::RecordStatus) => state.record_status().await,
                Ok(Request::RecordingsList) => state.recordings_list().await,
                // FR-92 — keep busy: reading AND stopping are open to every
                // local client. Stopping is the safe direction.
                Ok(Request::KeepBusyStatus) => state.keep_busy_status().await,
                Ok(Request::KeepBusyOff) => state.keep_busy_off().await,
                // P10 — turning it ON is the console person's alone: root
                // never (how `roomler exec` arrives on Unix), session 0 never,
                // and (P10b) SYSTEM never — how exec arrives on a Windows
                // host in SystemContext mode. ⚠️ Not a wall against exec on an
                // attended Windows install, where it runs as the person
                // (FR-92 §3g).
                Ok(Request::KeepBusyOn { .. }) if !peer.may_start_keep_busy(scope) => {
                    not_the_person_for_keep_busy()
                }
                Ok(Request::KeepBusyOn { opts }) => state.keep_busy_on(opts).await,
                Ok(
                    Request::RecordStart { .. }
                    | Request::RecordStop
                    | Request::RecordingDelete { .. },
                ) if !peer.may_record(scope) => not_the_console_user(),
                Ok(Request::RecordStart { opts }) => state.record_start(opts).await,
                Ok(Request::RecordStop) => state.record_stop().await,
                Ok(Request::RecordingDelete { name }) => state.recording_delete(&name).await,
                // FR-84 D5b — read-only, open to every local client like `Peers`.
                Ok(Request::Devices {
                    org,
                    page,
                    per_page,
                    q,
                    sort,
                    dir,
                }) => {
                    let query = DevicesQuery {
                        page,
                        per_page,
                        q,
                        sort,
                        dir,
                    };
                    state.devices(&org, &query).await
                }
                Ok(Request::Mesh { org }) => state.mesh(&org).await,
                // FR-84 D3 — the daemon decides (and records) here; it leaves only
                // after the answer below is on the wire.
                Ok(Request::RestartDaemon { reason }) => state.restart_daemon(&reason).await,
                Ok(req) => handle(&req, state),
                Err(e) => Response::Error {
                    message: format!("bad request: {e}"),
                },
            };
            // FR-97 P2h — what the person socket serves leaves out what only
            // an administrator needs (see `person_view`).
            let resp = if scope.is_person() {
                person_view(resp)
            } else {
                resp
            };
            // #2871 — a change the person at the seat made over the person
            // socket is on the record with who made it, beside the daemon's
            // own line for the key (`localapi: config key updated`), which
            // carries the value and whether it is live.
            if scope.is_person()
                && let Response::ConfigUpdated { entry } = &resp
            {
                tracing::info!(
                    key = %entry.key, peer_uid = ?peer.uid,
                    "localapi: config key set by the person at the device over the \
                     person-at-the-device socket (#2871)"
                );
            }
            let restart_accepted = matches!(resp, Response::DaemonRestarting { .. });
            // A Response always serialises; fall back to an Error line if a
            // custom serializer ever failed, so we never break the frame.
            let mut out = serde_json::to_vec(&resp).unwrap_or_else(|e| {
                serde_json::to_vec(&Response::Error {
                    message: format!("encode error: {e}"),
                })
                .expect("Error response always serialises")
            });
            out.push(b'\n');
            let written = async {
                wr.write_all(&out).await?;
                wr.flush().await
            }
            .await;
            if restart_accepted {
                // FR-84 D3 — the answer is out (or the caller is gone; the
                // restart was accepted and recorded either way): only NOW may the
                // shutdown begin.
                state.restart_commit();
            }
            written?;
        }
        Ok(())
    }
    .await;
    // #3967 — the peer closed the connection (EOF), or reading or writing it
    // failed: whatever it held ends with it.
    if let Some(held) = held.take() {
        held.end(ConnectionEnd::ClosedByThePeer);
    }
    served
}

/// #3967 — a `ConsentRelaying` the daemon does not take: it is no Mac's root
/// half.
const CONSENT_RELAYING_NOT_TAKEN: &str = "consent_relaying was not taken: only a two-row Mac's \
                                          root daemon takes it, from the per-user half of the \
                                          person at its screen";

/// #3967 — a `ConsentRelaying` anywhere but the person socket, or from anyone
/// but that socket's own person.
const CONSENT_RELAYING_NOT_HERE: &str = "consent_relaying is taken only over the person-at-the-\
                                         device socket, from the person it serves, never from \
                                         root";

// ---------------------------------------------------------------------------
// Platform listener (unification P1-cont)
//
// The daemon (`roomlerd` / today's `roomlerd`) calls [`serve`] once at
// startup. It binds the local-only control endpoint — a named pipe on Windows,
// a unix socket elsewhere — restricts it to trusted local principals via the
// pipe/socket ACL (no token: the OS enforces WHO can connect), and serves each
// accepted connection with [`serve_connection`]. Returns when `shutdown` flips
// true (or on a fatal bind error, which the daemon logs without dying).
// ---------------------------------------------------------------------------

/// Bind the platform LocalAPI endpoint and serve clients until `shutdown`
/// fires. Auth is the endpoint ACL, not a token:
/// - **Windows**: named pipe `\\.\pipe\roomler` with a security descriptor
///   granting only `SYSTEM`, `Administrators`, and the interactive user — so a
///   low-privilege local process can't read node state (and, once mutating
///   verbs land in P2, can't drive the daemon).
/// - **Unix**: socket at `$XDG_RUNTIME_DIR/roomler.sock` (per-user, 0700 dir),
///   chmod `0600` — owner-only.
///
/// Each accepted connection is served on its own task; a slow or misbehaving
/// client can't stall the accept loop or another client.
///
/// Uses the built-in listening-instance pool ([`DEFAULT_PIPE_POOL`]); the
/// daemon threads its configured `localapi_pipe_pool` through
/// [`serve_with_pool`] instead.
pub async fn serve(
    state: Arc<dyn LocalApiState>,
    shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    serve_with_pool(state, shutdown, DEFAULT_PIPE_POOL).await
}

/// [`serve`] with an explicit named-pipe listener pool size (FR-84 D1).
///
/// `pipe_pool` is how many pipe instances stay LISTENING at once on Windows
/// (clamped to `1..=`[`MAX_PIPE_POOL`]); `1` is the pre-FR-84 single
/// instance. The unix socket has a kernel accept backlog and ignores it.
pub async fn serve_with_pool(
    state: Arc<dyn LocalApiState>,
    shutdown: watch::Receiver<bool>,
    pipe_pool: u32,
) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        serve_windows(state, shutdown, pipe_pool).await
    }
    #[cfg(not(windows))]
    {
        let _ = pipe_pool;
        serve_unix(state, shutdown).await
    }
}

/// FR-84 D1 — the built-in number of named-pipe instances kept listening
/// (`localapi_pipe_pool` unset). Four covers the companion's worst measured
/// burst — device view, routes and flows opening within the same
/// millisecond — with one to spare for the CLI.
pub const DEFAULT_PIPE_POOL: u32 = 4;

/// Upper bound on the listener pool. Each instance is a kernel object plus
/// a parked accept task; beyond this a burst that large is a bug elsewhere.
pub const MAX_PIPE_POOL: u32 = 16;

/// The pool size the listener actually runs with for a configured value:
/// `None` ⇒ [`DEFAULT_PIPE_POOL`], anything else clamped to
/// `1..=`[`MAX_PIPE_POOL`]. `1` is the kill switch (one listening instance,
/// the pre-FR-84 behaviour).
pub fn effective_pipe_pool(configured: Option<u32>) -> u32 {
    configured
        .unwrap_or(DEFAULT_PIPE_POOL)
        .clamp(1, MAX_PIPE_POOL)
}

// ---- Windows: named pipe + SDDL security descriptor ----------------------

/// The LocalAPI named-pipe path. Fixed name so thin clients (CLI, desktop app)
/// know where to connect.
#[cfg(windows)]
const LOCALAPI_PIPE_NAME: &str = r"\\.\pipe\roomler";

/// SDDL for the pipe. DACL: allow (`A`) generic-all (`GA`) to Local `SY`stem,
/// `B`uiltin `A`dministrators and the pipe's owner (`OW`, OWNER RIGHTS: the
/// daemon's own account, which a worker running as the person is); allow
/// `I`nteractive `U`sers `0x12008b` only — and, by omission, deny everyone
/// else. IU covers the desktop app / CLI running in the operator's interactive
/// session (including a non-elevated admin, whose Administrators SID is
/// deny-only but who still matches IU). No OWNER is set — a user-mode daemon
/// can't assign one it doesn't hold, and the creator is a valid owner anyway.
///
/// #3736 — `0x12008b` is reading and writing data plus reading the owner
/// (`FILE_GENERIC_READ | FILE_WRITE_DATA`), exactly what a client opens with
/// (`PIPE_CLIENT_ACCESS`). Never `GENERIC_WRITE`, whose `FILE_APPEND_DATA` is
/// `FILE_CREATE_PIPE_INSTANCE`: only SYSTEM, the Administrators and the
/// daemon's own account add an instance of this pipe, and every instance
/// carries the first one's owner, which is what a client checks.
///
/// SACL `S:(ML;;NW;;;ME)` — a mandatory-integrity label at **Medium** with
/// No-Write-Up: a process **below** medium integrity (an AppContainer / sandboxed
/// browser child / low-IL malware) can't write to the pipe, so it can't send a
/// request at all — hardening the (mutating) consent verb against a low-IL
/// caller (P2b security review H1). The interactive user's tray + CLI run at
/// medium IL and SYSTEM above it, so both are unaffected. Setting a label at or
/// below the creator's own IL needs no privilege.
#[cfg(windows)]
const LOCALAPI_SDDL: &str =
    "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12008b;;;IU)S:(ML;;NW;;;ME)";

/// `SDDL_REVISION_1` — the only defined SDDL revision.
#[cfg(windows)]
const SDDL_REVISION_1: u32 = 1;

/// A security descriptor built from an SDDL string plus the
/// `SECURITY_ATTRIBUTES` that `create_with_security_attributes_raw` consumes.
/// Owns the `LocalAlloc`'d descriptor and `LocalFree`s it on drop.
#[cfg(windows)]
struct PipeSecurity {
    sa: windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
    psd: windows_sys::Win32::Security::PSECURITY_DESCRIPTOR,
}

// SAFETY: the security descriptor is a plain `LocalAlloc`'d heap buffer with no
// thread affinity — moving ownership of `PipeSecurity` (and thus the pointer)
// to another thread and calling `LocalFree` there is sound. Needed because the
// accept loop holds it across `.await`, so `localapi::serve`'s future must be
// `Send` for `tokio::spawn`.
#[cfg(windows)]
unsafe impl Send for PipeSecurity {}

#[cfg(windows)]
impl PipeSecurity {
    fn new(sddl: &str) -> std::io::Result<Self> {
        use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
        use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut psd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `wide` is a NUL-terminated UTF-16 buffer; `psd` is a valid
        // out-pointer; the size-out argument is null (documented optional).
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut psd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: psd,
            bInheritHandle: 0,
        };
        Ok(Self { sa, psd })
    }

    /// Pointer to the `SECURITY_ATTRIBUTES`, valid while `self` lives. The OS
    /// copies the descriptor when the pipe instance is created, so reusing this
    /// across instances is fine.
    fn as_ptr(&mut self) -> *mut core::ffi::c_void {
        &raw mut self.sa as *mut core::ffi::c_void
    }
}

#[cfg(windows)]
impl Drop for PipeSecurity {
    fn drop(&mut self) {
        if !self.psd.is_null() {
            // SAFETY: `psd` was allocated by ConvertStringSecurityDescriptor…
            // (LocalAlloc); LocalFree is the documented release.
            unsafe {
                windows_sys::Win32::Foundation::LocalFree(self.psd as _);
            }
        }
    }
}

#[cfg(windows)]
async fn serve_windows(
    state: Arc<dyn LocalApiState>,
    shutdown: watch::Receiver<bool>,
    pipe_pool: u32,
) -> std::io::Result<()> {
    serve_windows_at(LOCALAPI_PIPE_NAME, state, shutdown, pipe_pool).await
}

/// The named-pipe listener, parameterised on the pipe name so tests can use a
/// private one. Binds the FIRST instance (retrying while another process
/// holds the name), then runs a POOL of `pipe_pool` accept tasks, each owning
/// one listening instance — so there is never a moment with zero listening
/// instances, which is what a client sees as `ERROR_PIPE_BUSY`.
///
/// Before FR-84 there was exactly one listening instance, and its replacement
/// was created only after `connect()` had returned to this task. A client
/// opening the pipe in that gap — or while the one instance was already taken
/// — was refused on the spot (`CreateFileW` does not wait). The desktop
/// companion opens three connections within the same millisecond every 2 s,
/// and the raw 3-open probe measured on the reporting host had open #2 fail
/// 60/60 times. With `pipe_pool = 1` this is exactly the old behaviour (the
/// kill switch); with N, up to N clients can open back-to-back and each
/// accept task re-creates its own instance after handing the connected one
/// off.
#[cfg(windows)]
pub(crate) async fn serve_windows_at(
    pipe_name: &str,
    state: Arc<dyn LocalApiState>,
    mut shutdown: watch::Receiver<bool>,
    pipe_pool: u32,
) -> std::io::Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    if *shutdown.borrow() {
        return Ok(());
    }
    let pool = effective_pipe_pool(Some(pipe_pool));
    let mut security = PipeSecurity::new(LOCALAPI_SDDL)?;
    // Retry the FIRST-instance create instead of failing permanently. If another
    // process already holds `\\.\pipe\roomler` (a stale/leftover agent, or a
    // rogue squatter), a one-shot bind would leave the LocalAPI dead until the
    // daemon restarts — and a squatter keeps feeding thin clients FAKE data
    // (field-observed: a leftover test server made the tray show mock peers +
    // no consent prompts). Retrying every 30 s self-heals the moment the pipe
    // frees, with a loud warning so the operator sees the contention.
    //
    // SAFETY: `security.as_ptr()` stays valid for the lifetime of `security`,
    // which outlives every create call below.
    let first = loop {
        match unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .create_with_security_attributes_raw(pipe_name, security.as_ptr())
        } {
            Ok(s) => break s,
            Err(e) => {
                tracing::warn!(
                    pipe = pipe_name, error = %e,
                    "localapi: pipe bind failed — another process may hold the pipe; retrying in 30s"
                );
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() { return Ok(()); }
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
                }
            }
        }
    };

    // The spare instances. Only the very first create above may claim
    // `first_pipe_instance`; these join the name the first one now owns. Each
    // accept task gets its own `PipeSecurity` (it is `Send`, not `Sync`).
    // Best-effort: a spare that cannot be created degrades the pool, it does
    // not take the listener down — slot 0 still serves.
    let mut spares = Vec::new();
    for slot in 1..pool {
        let mut sec = match PipeSecurity::new(LOCALAPI_SDDL) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(slot, error = %e, "localapi: pipe pool slot skipped (security descriptor)");
                break;
            }
        };
        match create_pipe_instance(pipe_name, &mut sec) {
            Ok(server) => {
                spares.push(tokio::spawn(accept_pipe(
                    pipe_name.to_string(),
                    slot,
                    server,
                    sec,
                    state.clone(),
                    shutdown.clone(),
                )));
            }
            Err(e) => {
                tracing::warn!(slot, error = %e, "localapi: pipe pool slot skipped (create failed)");
                break;
            }
        }
    }
    tracing::info!(
        pipe = pipe_name,
        pool = spares.len() + 1,
        "localapi: named-pipe listener up (SYSTEM + Administrators + interactive user)"
    );

    // Slot 0 runs inline; every slot exits on the same shutdown watch, and
    // the abort below is only a belt for the case where slot 0 returns first.
    let result = accept_pipe(pipe_name.to_string(), 0, first, security, state, shutdown).await;
    for task in spares {
        task.abort();
    }
    result
}

/// One more listening instance of an already-bound pipe.
///
/// SAFETY: `security.as_ptr()` is valid for the lifetime of `security`; the OS
/// copies the descriptor into the new instance.
#[cfg(windows)]
fn create_pipe_instance(
    pipe_name: &str,
    security: &mut PipeSecurity,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::ServerOptions;
    // SAFETY: see the function doc — the pointer outlives the call and the
    // kernel copies the descriptor.
    unsafe {
        ServerOptions::new().create_with_security_attributes_raw(pipe_name, security.as_ptr())
    }
}

/// One pool slot: own a listening instance, and on every client connect hand
/// the connected instance to its own task and re-create the listener. A
/// re-create that fails is retried (bounded by `shutdown`) rather than ending
/// the slot — with one slot that would be today's whole listener dying.
#[cfg(windows)]
async fn accept_pipe(
    pipe_name: String,
    slot: u32,
    first: tokio::net::windows::named_pipe::NamedPipeServer,
    mut security: PipeSecurity,
    state: Arc<dyn LocalApiState>,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    const RETRY: std::time::Duration = std::time::Duration::from_millis(200);
    let mut listening = Some(first);
    loop {
        let Some(server) = listening.as_mut() else {
            // The replacement create failed after the last handoff; this slot
            // is dark until it succeeds.
            match create_pipe_instance(&pipe_name, &mut security) {
                Ok(s) => listening = Some(s),
                Err(e) => {
                    tracing::warn!(slot, error = %e, "localapi: pipe instance create failed; retrying");
                    tokio::select! {
                        biased;
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() { return Ok(()); }
                        }
                        _ = tokio::time::sleep(RETRY) => {}
                    }
                }
            }
            continue;
        };
        tokio::select! {
            biased;
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    tracing::info!(slot, "localapi: shutdown; pipe listener exiting");
                    return Ok(());
                }
            }
            conn = server.connect() => match conn {
                Ok(()) => {
                    let connected = listening.take().expect("a connected instance");
                    // Re-create BEFORE handing off, so with a pool of one the
                    // gap is no wider than it ever was; a failure here is
                    // retried at the top of the loop, after the client is served.
                    match create_pipe_instance(&pipe_name, &mut security) {
                        Ok(next) => listening = Some(next),
                        Err(e) => {
                            tracing::warn!(slot, error = %e, "localapi: pipe instance re-create failed; will retry");
                        }
                    }
                    let st = state.clone();
                    // FR-85 — who connected, from the OS, before a byte is read
                    // (P10b: and as which account).
                    let peer = {
                        use std::os::windows::io::AsRawHandle;
                        pipe_client_peer(connected.as_raw_handle())
                    };
                    tokio::spawn(async move {
                        if let Err(e) = serve_connection_as(connected, &*st, peer).await {
                            tracing::debug!(error = %e, "localapi: pipe client ended");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!(slot, error = %e, "localapi: pipe connect failed; retrying");
                    tokio::time::sleep(RETRY).await;
                }
            }
        }
    }
}

// ---- Unix: socket in the per-user runtime dir, chmod 0600 -----------------

/// The LocalAPI socket file name (under the per-user runtime dir).
#[cfg_attr(not(unix), allow(dead_code))]
const LOCALAPI_SOCKET_NAME: &str = "roomler.sock";

/// Well-known home for a SYSTEM (root) daemon's control socket.
///
/// A per-user path cannot serve a root daemon. On macOS `temp_dir()` is
/// already per-user (`/var/folders/…`), so a root daemon's socket would land
/// in ROOT's folder and a user-session `roomler peers` would look in its own
/// and find *nothing* — not a permission error, an apparent absence. That is
/// the trap the macOS LaunchDaemon split walks into, and this is the fix:
/// when the process can own `/var/run/roomler`, it is the daemon and the
/// socket goes somewhere every session can name.
#[cfg(unix)]
const LOCALAPI_SYSTEM_DIR: &str = "/var/run/roomler";

/// The PER-USER socket path of this process's account
/// ([`per_user_socket_path_for`]): `$XDG_RUNTIME_DIR/roomler.sock` off
/// macOS, `<per-user temp folder>/roomler/roomler.sock` on macOS, each only
/// when that directory is private to this account. `None` otherwise, and
/// always for root on macOS. The socket itself is chmod 0600.
#[cfg(unix)]
pub(crate) fn per_user_socket_path() -> Option<std::path::PathBuf> {
    // SAFETY: geteuid never fails.
    let euid = unsafe { libc::geteuid() };
    per_user_socket_path_for(
        euid,
        std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from),
        std::env::temp_dir(),
        &dir_facts,
    )
}

/// FR-151 — this account's OWN per-user endpoint, never the system one:
/// where `roomlerd self-update`, run as a person, records that person's ask
/// for an update, so the ask can never land in a root daemon. `None` when
/// this account has no private directory for one, and always for root on
/// macOS.
#[cfg(unix)]
pub fn own_socket_path() -> Option<std::path::PathBuf> {
    per_user_socket_path()
}

/// FR-151 — [`own_socket_path`] for a process that reads no environment:
/// the root update helper's child (`roomlerd one-row-home live-work`). The
/// caller names the folder: on macOS `temp_dir`, which the child resolves
/// with `confstr(_CS_DARWIN_USER_TEMP_DIR)`, the folder launchd gives the
/// person's daemon as `TMPDIR`; elsewhere `runtime_dir`. The same rule as
/// the daemon's own ([`per_user_socket_path_for`]).
#[cfg(unix)]
pub fn own_socket_path_in(
    temp_dir: std::path::PathBuf,
    runtime_dir: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    // SAFETY: geteuid never fails.
    let euid = unsafe { libc::geteuid() };
    per_user_socket_path_for(euid, runtime_dir, temp_dir, &dir_facts)
}

/// The SYSTEM socket path, used by a daemon privileged enough to bind it.
#[cfg(unix)]
pub fn system_socket_path() -> std::path::PathBuf {
    std::path::PathBuf::from(LOCALAPI_SYSTEM_DIR).join(LOCALAPI_SOCKET_NAME)
}

/// Where a CLIENT looks, in order: its own account's per-user daemon first,
/// when it has a private directory for one, then the system daemon.
#[cfg(unix)]
pub(crate) fn unix_socket_candidates() -> Vec<std::path::PathBuf> {
    per_user_socket_path()
        .into_iter()
        .chain(std::iter::once(system_socket_path()))
        .collect()
}

/// What `lstat` says about a directory an endpoint could live in, as plain
/// facts, so the rule that reads them is tested on every platform.
#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DirFacts {
    pub(crate) is_dir: bool,
    pub(crate) is_symlink: bool,
    pub(crate) uid: u32,
    pub(crate) mode: u32,
}

/// `lstat` of `dir`: its last component is never followed.
#[cfg(unix)]
fn dir_facts(dir: &std::path::Path) -> Option<DirFacts> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(dir).ok()?;
    Some(DirFacts {
        is_dir: m.is_dir(),
        is_symlink: m.file_type().is_symlink(),
        uid: m.uid(),
        mode: m.mode(),
    })
}

/// #3736 — a directory where only `euid` (and root) can create an entry: a
/// real directory, not a link to one, owned by `euid`, and writable by
/// neither its group nor anyone else.
#[cfg_attr(not(unix), allow(dead_code))]
fn private_dir(facts: &DirFacts, euid: u32) -> bool {
    facts.is_dir && !facts.is_symlink && facts.uid == euid && facts.mode & 0o022 == 0
}

/// #3736 — the per-user endpoint of the account `euid`, or `None` when it has
/// no private directory for one. Never a shared directory such as `/tmp`: a
/// per-user endpoint lives where only its own account can create it.
///
/// - Off macOS: `runtime_dir` (`$XDG_RUNTIME_DIR`, which logind makes 0700
///   and the account's) and nothing else. Root under `sudo`, cron or a system
///   service has none, so it goes straight to the system socket.
/// - On macOS: the per-user temp folder (`/var/folders/…/T`, what launchd sets
///   `TMPDIR` to and what `temp_dir()` reads without it), and never for root,
///   whose daemon serves the system socket.
///
/// Either directory counts only when [`private_dir`] holds for `euid`,
/// as `facts` (`lstat`) reads it. A trailing slash is dropped first, because
/// `lstat("dir/")` follows a link named `dir`.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn per_user_socket_path_for(
    euid: u32,
    runtime_dir: Option<std::path::PathBuf>,
    temp_dir: std::path::PathBuf,
    facts: &dyn Fn(&std::path::Path) -> Option<DirFacts>,
) -> Option<std::path::PathBuf> {
    let private = |dir: std::path::PathBuf| {
        let dir: std::path::PathBuf = dir.components().collect();
        facts(&dir)
            .is_some_and(|f| private_dir(&f, euid))
            .then_some(dir)
    };
    if cfg!(target_os = "macos") {
        if euid == 0 {
            return None;
        }
        private(temp_dir).map(|dir| dir.join("roomler").join(LOCALAPI_SOCKET_NAME))
    } else {
        private(runtime_dir?).map(|dir| dir.join(LOCALAPI_SOCKET_NAME))
    }
}

/// #3736 — whether a client running as `caller` keeps a socket whose server
/// runs as `server`: its own account, or root, the two accounts a LocalAPI
/// daemon it may talk to runs as.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn server_uid_trusted(server: u32, caller: u32) -> bool {
    server == caller || server == 0
}

/// #3736 — the endpoints a daemon serves: the system socket alone when it
/// could bind it, else its own per-user one, when it has a private directory
/// for it, else none.
///
/// A system daemon serves no per-user path beside its own (it once did, for
/// CLIs that predate the system socket, 2026-08). Nothing still supported
/// needs one: the CLI on a daemon host re-execs `roomlerd cli`, the
/// standalone CLI knows the system socket since tunnel-v0.4.149, and the
/// companion runs as the person, whom that root-only path never admitted.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn unix_endpoints(
    system: &std::path::Path,
    system_bound: bool,
    per_user: Option<std::path::PathBuf>,
) -> Vec<std::path::PathBuf> {
    if system_bound {
        vec![system.to_path_buf()]
    } else {
        per_user.into_iter().collect()
    }
}

/// #3736 — why this account has no per-user socket to try, for a "not
/// running" message: `None` for root, who reaches the system socket, and
/// whenever there is one.
#[cfg(unix)]
pub fn no_per_user_socket_note() -> Option<String> {
    // SAFETY: geteuid never fails.
    if unsafe { libc::geteuid() } == 0 || per_user_socket_path().is_some() {
        return None;
    }
    Some(if cfg!(target_os = "macos") {
        "this account's temp folder is not private to it, so there is no per-user socket to try"
            .to_string()
    } else {
        match std::env::var_os("XDG_RUNTIME_DIR") {
            None => "XDG_RUNTIME_DIR is not set (a login session sets it), so there is no \
                     per-user socket to try"
                .to_string(),
            Some(dir) => format!(
                "XDG_RUNTIME_DIR ({}) is not a directory private to this account, so there \
                 is no per-user socket to try",
                std::path::Path::new(&dir).display()
            ),
        }
    })
}

/// Windows has no per-user socket: the pipe is one name for every account.
#[cfg(windows)]
pub fn no_per_user_socket_note() -> Option<String> {
    None
}

/// #3937 — the "not running" words for a client running as `euid` that
/// found no socket at `tried`, in place of the plain line, or `None` to keep
/// that line.
///
/// Root keeps only a socket that root serves ([`server_uid_trusted`]), the
/// system daemon's, so a per-user daemon never answers it, and under `sudo`
/// it has no per-user path to try ([`per_user_socket_path_for`]). Its words
/// name the socket it tried, say whom a per-user daemon answers, and drop
/// "is the service started?": on a per-user install the system unit has no
/// config, and starting it loops (#3841). `sudo_user` (`SUDO_USER`) names
/// the account `sudo` ran for when it is a portable user name
/// ([`portable_user_name`]). It is only printed: never a path, never a
/// socket to try (#3736). Every other account keeps its line: `None`.
pub fn not_running_words_for(
    euid: u32,
    sudo_user: Option<&str>,
    tried: &std::path::Path,
) -> Option<String> {
    if euid != 0 {
        return None;
    }
    let who = sudo_user
        .filter(|name| portable_user_name(name))
        .unwrap_or("that account");
    Some(format!(
        "roomler daemon not running: no socket at {}, the system daemon's; a per-user \
         daemon, if this host runs one, answers only its own account: run this as {who}, \
         without `sudo`",
        tried.display()
    ))
}

/// #3937 — a POSIX portable user name: one or more of `A-Za-z0-9._-`, never
/// `-` first. Any other value names no one, so a `SUDO_USER` can put neither
/// a control character nor a second line on the terminal.
fn portable_user_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// #3937 — [`not_running_words_for`] for this process: its effective uid,
/// the `SUDO_USER` it was started with, and the system socket, the one a
/// root daemon serves.
#[cfg(unix)]
pub fn not_running_words() -> Option<String> {
    // SAFETY: geteuid never fails.
    let euid = unsafe { libc::geteuid() };
    let sudo_user = std::env::var("SUDO_USER").ok();
    not_running_words_for(euid, sudo_user.as_deref(), &system_socket_path())
}

/// Windows keeps its words: one pipe serves every account.
#[cfg(windows)]
pub fn not_running_words() -> Option<String> {
    None
}

/// Bind the daemon's control socket, preferring the SYSTEM path.
///
/// Which path is right depends on whether this process is privileged, and
/// rather than ask (`geteuid` would mean a `libc` dependency for one call —
/// and a uid is only a PROXY for the thing we actually need) this TESTS the
/// capability: if `/var/run/roomler` can be created and bound, we are the
/// system daemon and belong there. An unprivileged daemon fails that and
/// serves its own per-user path, which lives only in a directory private to
/// its account ([`per_user_socket_path_for`]).
///
/// #3736 — a system daemon serves the system socket alone, and a per-user
/// daemon with no private directory serves nothing and logs why
/// ([`unix_endpoints`]): never a socket in a shared temp dir.
#[cfg(unix)]
async fn serve_unix(
    state: Arc<dyn LocalApiState>,
    shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let system = system_socket_path();
    let bound = prepare_unix_listener(&system);
    let plan = unix_endpoints(&system, bound.is_ok(), per_user_socket_path());
    match bound {
        Ok(listener) => {
            tracing::info!(
                path = %system.display(),
                "localapi: system-daemon socket (privileged); a user session reaches it here"
            );
            accept_unix(listener, system, state, shutdown).await
        }
        Err(e) => {
            tracing::debug!(
                path = %system.display(), error = %e,
                "localapi: not privileged for the system socket; using the per-user path"
            );
            match plan.into_iter().next() {
                Some(path) => serve_unix_at(path, state, shutdown).await,
                None => {
                    let why = no_per_user_socket_note()
                        .unwrap_or_else(|| "there is no per-user socket for it".to_string());
                    tracing::warn!(
                        "localapi: not served: this account cannot bind the system socket, and {why}"
                    );
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("localapi: not served: {why}"),
                    ))
                }
            }
        }
    }
}

/// The unix-socket accept loop, parameterised on the path so tests can use a
/// private one.
#[cfg(unix)]
pub(crate) async fn serve_unix_at(
    path: std::path::PathBuf,
    state: Arc<dyn LocalApiState>,
    shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    if *shutdown.borrow() {
        return Ok(());
    }
    let listener = prepare_unix_listener(&path)?;
    accept_unix(listener, path, state, shutdown).await
}

/// Create the parent dir, clear a stale socket, bind, and lock the socket to
/// 0600. Split out from the accept loop so a caller can TEST whether a path is
/// bindable (the privileged-vs-per-user decision) without committing to
/// serving it forever.
#[cfg(unix)]
fn prepare_unix_listener(path: &std::path::Path) -> std::io::Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        // Lock the parent to owner-only: the `roomler/` subdir of a Mac's
        // per-user temp folder, or `/var/run/roomler`. A per-user parent is
        // in a directory private to this account, and for $XDG_RUNTIME_DIR
        // this is already true (#3736).
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    // A stale socket from an unclean exit makes bind fail with EADDRINUSE.
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    // Owner-only: no other local user can open the control socket.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    tracing::info!(path = %path.display(), "localapi: unix-socket listener up (0600)");
    Ok(listener)
}

#[cfg(unix)]
async fn accept_unix(
    listener: tokio::net::UnixListener,
    path: std::path::PathBuf,
    state: Arc<dyn LocalApiState>,
    mut shutdown: watch::Receiver<bool>,
) -> std::io::Result<()> {
    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    let _ = std::fs::remove_file(&path);
                    tracing::info!("localapi: shutdown; unix listener exiting");
                    return Ok(());
                }
            }
            accept = listener.accept() => match accept {
                Ok((stream, _addr)) => {
                    let st = state.clone();
                    // FR-85 — who connected, from the kernel (SO_PEERCRED);
                    // FR-90 P3-9-2b — its gid with its uid.
                    let cred = stream.peer_cred().ok();
                    let peer = ClientPeer {
                        uid: cred.map(|c| c.uid()),
                        gid: cred.map(|c| c.gid()),
                        ..ClientPeer::UNKNOWN
                    };
                    tokio::spawn(async move {
                        if let Err(e) = serve_connection_as(stream, &*st, peer).await {
                            tracing::debug!(error = %e, "localapi: unix client ended");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "localapi: unix accept failed; retrying");
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    }
}

/// FR-27 P11 — where a Linux system install's person-at-the-device socket
/// lives: that person's own `$XDG_RUNTIME_DIR/roomler.sock` (logind's
/// `/run/user/<uid>`). Their companion and their CLI already try it FIRST
/// ([`unix_socket_candidates`]), so neither needs to know it exists.
#[cfg(target_os = "linux")]
pub fn person_socket_path(uid: u32) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("/run/user/{uid}")).join(LOCALAPI_SOCKET_NAME)
}

/// FR-97 P2g — where a Mac's ROOT half serves the console user's person socket.
/// Not in a directory of theirs, as on Linux: on a Mac the per-user half
/// already serves that person a socket of its own (in their temp dir), which
/// is what their companion and CLI talk to. This one is what the per-user half
/// asks for the machine's private-network view (Devices and Mesh), which only
/// the root half has, since only root can hold a utun.
#[cfg(target_os = "macos")]
pub const MACOS_PERSON_SOCKET_DIR: &str = "/var/run/roomler-person";

/// FR-97 P2g — see [`MACOS_PERSON_SOCKET_DIR`].
#[cfg(target_os = "macos")]
pub fn person_socket_path(uid: u32) -> std::path::PathBuf {
    std::path::PathBuf::from(MACOS_PERSON_SOCKET_DIR).join(format!("{uid}.sock"))
}

/// FR-27 P11 — the caller check on the person socket, per connection, from
/// the kernel (`SO_PEERCRED`): the person it belongs to, or root. Unknown is
/// neither. A pure decision, built on every platform so the Windows lane
/// tests it too. The listener drops every other caller with it, and #2871's
/// per-peer gates on a [`Scope::Person`] connection decide by it again
/// (`peer_may_set_console_key`, `peer_may_start_keep_busy`, `peer_may_record`).
pub fn person_peer_ok(peer: &ClientPeer, owner_uid: u32) -> bool {
    matches!(peer.uid, Some(u) if u == owner_uid || u == 0)
}

/// FR-27 P11 — serve the person-at-the-device socket for `owner_uid` until
/// `stop` flips true (or its sender goes away).
///
/// A Linux system daemon's own socket (`/var/run/roomler`, 0700 / 0600) is
/// root-only, and rightly: it is the trust boundary for every administrative
/// verb. But the person at the screen must still be able to see who is
/// viewing it, end that, and answer a consent prompt, and their companion runs
/// as them (#1911). This socket gives them exactly that and nothing more:
/// - it lives in THEIR runtime dir, which logind created and they own — this
///   function never creates it, and refuses a dir owned by anyone else;
/// - it is made AS THEM ([`bind_as_person`]), so it is theirs and 0600 from
///   the start, and no path operation runs with root's rights in their dir;
/// - every connection's `SO_PEERCRED` uid must be theirs or root
///   ([`person_peer_ok`]) — that check, not the file's mode, is what keeps
///   every other account out;
/// - every request goes through [`Scope::Person`] ([`person_may`]).
///
/// ⚠️ It never replaces a LIVE socket at that path (a per-user daemon of the
/// same person would own it), removes a stale file only if it IS a socket,
/// and on the way out unlinks only the entry it bound (`lstat`, never
/// following a link).
///
/// #2531 — **and on Linux it lives only while its path names it.** Every
/// `check_every` it looks at its path: once the path is gone, or names
/// anything but the socket it bound ([`BoundSocket`]), it stops, and so does
/// every connection it serves. That is what a log-out and log-in does
/// underneath it: logind removes the person's runtime directory and makes a
/// new one, so the old socket is reachable by no path. Before, it went on
/// listening there until the daemon restarted, and the person's companion
/// could not reach the daemon at all (measured on 0.4.228). It ends with
/// `Ok`, as it does when `stop` says so; the caller serves the person again.
/// A Mac's is not watched: its directory is root's alone, and no log-out
/// removes it.
///
/// FR-97 P2g — a Mac's root half serves one too, at [`person_socket_path`]
/// in a directory only root can write ([`bind_person_socket`]), with the same
/// per-connection uid check and the same [`Scope::Person`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub async fn serve_person_socket(
    path: std::path::PathBuf,
    owner_uid: u32,
    state: Arc<dyn LocalApiState>,
    mut stop: watch::Receiver<bool>,
    check_every: std::time::Duration,
) -> std::io::Result<()> {
    use tokio::net::UnixListener;

    if *stop.borrow() {
        return Ok(());
    }
    let (std_listener, bound) = bind_person_socket(path.clone(), owner_uid).await?;
    std_listener.set_nonblocking(true)?;
    let listener = UnixListener::from_std(std_listener)?;
    tracing::info!(
        path = %path.display(), uid = owner_uid,
        "localapi: person-at-the-device socket up (FR-27 P11)"
    );
    // A Mac's person socket sits in a directory only root writes, which no
    // log-out removes, so its path is not watched and the Mac serves as it
    // did before #2531.
    #[cfg(target_os = "macos")]
    let lost = {
        let _ = check_every;
        std::future::pending::<()>()
    };
    #[cfg(target_os = "linux")]
    let lost = async {
        // The first check one period after the bind, never at once: a path
        // emptied as fast as it is bound is served again at most once a
        // period, not in a loop.
        let mut every =
            tokio::time::interval_at(tokio::time::Instant::now() + check_every, check_every);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            if !bound.named_by(&path) {
                return;
            }
        }
    };
    let served = serve_person_listener(&listener, owner_uid, state, &mut stop, lost).await;
    // ⚠️ #2531 — compared while the listener is still open, and only then
    // closed. The open socket pins its own filesystem, so no other file can
    // have its device and inode yet; once it is closed, a new runtime
    // directory can take that device number back, with inode numbers that
    // start over, and a socket bound there since could match.
    if bound.named_by(&path) {
        let _ = std::fs::remove_file(&path);
    }
    drop(listener);
    if matches!(served, Ok(PersonListenerEnd::PathLost)) {
        tracing::info!(
            path = %path.display(), uid = owner_uid,
            "localapi: the person-at-the-device socket's path no longer names it (#2531)"
        );
    }
    tracing::info!(path = %path.display(), "localapi: person-at-the-device socket down");
    served.map(|_| ())
}

/// #2531 — the socket file a person socket bound, as its filesystem's device
/// and its inode. Both: a runtime directory that logind removes and makes
/// again is a new filesystem, whose inode numbers start over, and whose
/// device number can be one an earlier directory had (measured on a re-login
/// lab guest: 54, 53, 54, 53 across three re-logins, root inode 1 each time).
/// While the daemon holds the socket open, the pair names that socket alone.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BoundSocket {
    dev: u64,
    ino: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl BoundSocket {
    fn of(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
        }
    }

    /// Whether `path` names this socket now (`lstat`, never following a link).
    fn named_by(self, path: &std::path::Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|m| Self::of(&m) == self)
    }
}

/// #2531 — why [`serve_person_listener`] stopped serving.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PersonListenerEnd {
    /// `stop` said so.
    Stopped,
    /// Its path no longer names its socket.
    PathLost,
}

/// FR-27 P11 — [`serve_person_socket`]'s accept loop, on a listener already
/// bound: a connection whose kernel-read uid is neither `owner_uid` nor root
/// is dropped before a byte of it is read ([`person_peer_ok`]), and every
/// other one is served as [`Scope::Person`] until `stop`, or (#2531) until
/// `lost` completes. Kept apart from the bind so a test can hand it a listener
/// of its own and connect as an account that is not the socket's person
/// (#2871). It borrows the listener, so the caller decides when it closes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn serve_person_listener(
    listener: &tokio::net::UnixListener,
    owner_uid: u32,
    state: Arc<dyn LocalApiState>,
    stop: &mut watch::Receiver<bool>,
    lost: impl std::future::Future<Output = ()>,
) -> std::io::Result<PersonListenerEnd> {
    // ⚠️ Connections are held HERE, not detached: when the person at the seat
    // changes this listener is stopped, and a connection the previous person
    // still holds open must not keep answering consent for the new person's
    // screen. Stopping aborts every one of them.
    let mut conns = tokio::task::JoinSet::new();
    tokio::pin!(lost);
    let served = loop {
        tokio::select! {
            biased;
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break Ok(PersonListenerEnd::Stopped);
                }
            }
            () = &mut lost => break Ok(PersonListenerEnd::PathLost),
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
            accept = listener.accept() => match accept {
                Ok((stream, _addr)) => {
                    let read = stream.peer_cred();
                    let peer = ClientPeer {
                        uid: read.as_ref().ok().map(|c| c.uid()),
                        gid: read.as_ref().ok().map(|c| c.gid()),
                        ..ClientPeer::UNKNOWN
                    };
                    if !person_peer_ok(&peer, owner_uid) {
                        // #4202 — dropped either way, and only the line differs: a
                        // caller that closed before it was read has gone, and is no
                        // stranger ([`PersonDrop`]).
                        PersonDrop::of(read.as_ref().err()).log(peer.uid, owner_uid);
                        continue;
                    }
                    let st = state.clone();
                    conns.spawn(async move {
                        if let Err(e) = serve_connection_scoped(stream, &*st, peer, Scope::Person { owner_uid }).await {
                            tracing::debug!(error = %e, "localapi: person-socket client ended");
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "localapi: person-socket accept failed; retrying");
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
    };
    conns.shutdown().await;
    served
}

/// FR-27 P11 — the Linux bind: in the person's own runtime dir, which logind
/// made and they own (this never creates it, and refuses a dir owned by anyone
/// else), and AS them ([`bind_as_person`]).
#[cfg(target_os = "linux")]
async fn bind_person_socket(
    path: std::path::PathBuf,
    owner_uid: u32,
) -> std::io::Result<(std::os::unix::net::UnixListener, BoundSocket)> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::MetadataExt;
    let dir = path
        .parent()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "person socket path has no parent"))?;
    let dir_meta = std::fs::metadata(dir)?;
    if !dir_meta.is_dir() || dir_meta.uid() != owner_uid {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "{} is not a directory owned by uid {owner_uid}",
                dir.display()
            ),
        ));
    }
    let owner_gid = dir_meta.gid();
    tokio::task::spawn_blocking(move || bind_as_person(&path, owner_uid, owner_gid))
        .await
        .map_err(|e| Error::other(format!("person socket: the bind task failed: {e}")))?
}

/// FR-97 P2g — the Mac bind: in [`MACOS_PERSON_SOCKET_DIR`], a directory
/// ROOT owns and only root can write, so no one else can make, swap or link an
/// entry in it. That is what lets root bind and then hand the socket over,
/// which on Linux, in the person's own dir, is the race [`bind_as_person`]
/// exists to avoid (macOS has no per-thread filesystem ids to borrow).
#[cfg(target_os = "macos")]
async fn bind_person_socket(
    path: std::path::PathBuf,
    owner_uid: u32,
) -> std::io::Result<(std::os::unix::net::UnixListener, BoundSocket)> {
    tokio::task::spawn_blocking(move || bind_root_owned(&path, owner_uid))
        .await
        .map_err(|e| std::io::Error::other(format!("person socket: the bind task failed: {e}")))?
}

/// FR-97 P2g — the directory check of [`bind_root_owned`], on plain facts so
/// it is tested on every platform: a real directory (not a link to one),
/// root's, and writable by nobody else.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn root_only_dir(is_dir: bool, is_symlink: bool, uid: u32, mode: u32) -> bool {
    is_dir && !is_symlink && uid == 0 && mode & 0o022 == 0
}

/// FR-97 P2g — see [`bind_person_socket`]. Makes the directory 0755 if it is
/// missing (under `/var/run` only root can), refuses one that is not
/// [`root_only_dir`], clears a stale socket (never anything else), binds, and
/// only then gives the socket to the person, 0600. Nothing is accepted before
/// that, and every connection is checked against the person or root
/// ([`person_peer_ok`]) whatever the mode was in between. The `chmod` follows
/// links, which is safe only because nobody but root can change an entry in
/// this directory. Returns the listener and the socket file it bound.
#[cfg(target_os = "macos")]
fn bind_root_owned(
    path: &std::path::Path,
    uid: u32,
) -> std::io::Result<(std::os::unix::net::UnixListener, BoundSocket)> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
    let dir = path
        .parent()
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "person socket path has no parent"))?;
    if let Err(e) = std::fs::symlink_metadata(dir) {
        if e.kind() != ErrorKind::NotFound {
            return Err(e);
        }
        std::fs::DirBuilder::new().mode(0o755).create(dir)?;
        // The mode above is under the umask; the person must be able to
        // search the directory to reach their socket in it.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    }
    let m = std::fs::symlink_metadata(dir)?;
    if !root_only_dir(m.is_dir(), m.file_type().is_symlink(), m.uid(), m.mode()) {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "{} is not a directory only root owns and writes",
                dir.display()
            ),
        ));
    }
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        return Err(Error::new(
            ErrorKind::AddrInUse,
            format!("{} is already served by another process", path.display()),
        ));
    }
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if !m.file_type().is_socket() {
            return Err(Error::new(
                ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        std::fs::remove_file(path)?;
    }
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    std::os::unix::fs::lchown(path, Some(uid), None)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let bound = BoundSocket::of(&std::fs::symlink_metadata(path)?);
    Ok((listener, bound))
}

/// FR-27 P11 — make the person socket AS the person: check the path, clear a
/// stale socket, bind, and chmod 0600, all with THIS thread's filesystem ids
/// switched to theirs. Returns the listener and the socket file it bound.
///
/// ⚠️ Load-bearing, not tidiness. The socket's directory belongs to the
/// person, so they can swap its entry between any two calls the daemon makes
/// on the PATH, and `chmod` and `chown` follow symlinks. A root daemon that
/// bound the socket and then chown'ed the path could be raced into handing
/// them `/etc/shadow`. With `setfsuid`/`setfsgid` (per-thread on Linux; glibc
/// broadcasts only the POSIX set*id calls to every thread) the socket is born
/// theirs, so there is no chown at all, and whatever a swapped entry
/// redirects to is reached with THEIR rights, i.e. only what they already
/// own. The previous ids are restored on every way out, error and panic
/// included, before this blocking-pool thread serves anything else.
#[cfg(target_os = "linux")]
fn bind_as_person(
    path: &std::path::Path,
    uid: u32,
    gid: u32,
) -> std::io::Result<(std::os::unix::net::UnixListener, BoundSocket)> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    struct Restore {
        uid: u32,
        gid: u32,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            // SAFETY: setfsuid/setfsgid change only this thread's filesystem
            // ids. The uid first, which brings back the filesystem
            // capabilities a non-zero fsuid drops.
            unsafe {
                libc::setfsuid(self.uid);
                libc::setfsgid(self.gid);
            }
        }
    }
    // SAFETY: as above. The group first, while the fsuid is still ours.
    let prev_gid = unsafe { libc::setfsgid(gid) } as u32;
    let prev_uid = unsafe { libc::setfsuid(uid) } as u32;
    let _restore = Restore {
        uid: prev_uid,
        gid: prev_gid,
    };
    // Both calls report the PREVIOUS id and fail silently; an invalid id
    // changes nothing and reports the current one, which proves the switch.
    // SAFETY: as above.
    let (now_uid, now_gid) = unsafe {
        (
            libc::setfsuid(u32::MAX) as u32,
            libc::setfsgid(u32::MAX) as u32,
        )
    };
    if now_uid != uid || now_gid != gid {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("could not act as uid {uid} to make its person socket"),
        ));
    }
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        return Err(Error::new(
            ErrorKind::AddrInUse,
            format!("{} is already served by another process", path.display()),
        ));
    }
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if !m.file_type().is_socket() {
            return Err(Error::new(
                ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        std::fs::remove_file(path)?;
    }
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let bound = BoundSocket::of(&std::fs::symlink_metadata(path)?);
    Ok((listener, bound))
}

// ---------------------------------------------------------------------------
// Client (unification P2)
//
// The thin clients — the CLI (`roomler`) and the desktop app — connect to the
// daemon's LocalAPI over the same platform endpoint the server binds and issue
// read-only requests. Lives in-module so it shares the endpoint constants
// (`LOCALAPI_PIPE_NAME` / `unix_socket_candidates`) and the wire types with the
// server: one source of truth, no re-declared pipe name.
// ---------------------------------------------------------------------------

/// A boxed local-endpoint stream (Windows named pipe or unix socket) — both are
/// `AsyncRead + AsyncWrite`, so the client is transport-agnostic like the
/// server's [`serve_connection`].
trait ClientStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> ClientStream for T {}

/// A connected LocalAPI client. Open with [`connect`], then issue requests one
/// at a time. The daemon serves multiple requests on one connection, so a
/// single `Client` is reused across a poll (e.g. `status()` then `peers()`).
pub struct Client {
    stream: tokio::io::BufReader<Box<dyn ClientStream>>,
}

/// Connect to the local daemon's LocalAPI endpoint (the fixed
/// `\\.\pipe\roomler` / `$XDG_RUNTIME_DIR/roomler.sock`). "Daemon not running"
/// surfaces as [`std::io::ErrorKind::NotFound`] — callers should render that as
/// "device service not running", not a hard failure.
///
/// #3736 — an endpoint is kept only when the account serving it is this
/// process's own or the system's: on Unix the server's uid, from the kernel,
/// is this process's or root's ([`server_uid_trusted`]); on Windows the pipe's
/// owner is SYSTEM, the Administrators group or this account
/// ([`pipe_owner_trusted`]). Any other is refused with
/// [`std::io::ErrorKind::PermissionDenied`], naming the endpoint and the
/// account, and on Unix the next candidate is tried.
pub async fn connect() -> std::io::Result<Client> {
    #[cfg(windows)]
    {
        connect_windows_at(LOCALAPI_PIPE_NAME).await
    }
    #[cfg(not(windows))]
    {
        // Try this account's per-user daemon first, then the system daemon.
        // Without the second candidate a root daemon is invisible to a user
        // session on macOS, where the per-user path lives under the person's
        // own `/var/folders/…`: the CLI would report "not running" for a
        // daemon that is running perfectly well.
        // SAFETY: geteuid never fails.
        let caller = unsafe { libc::geteuid() };
        connect_first_trusted(unix_socket_candidates(), caller, |_, stream| {
            Ok(stream.peer_cred()?.uid())
        })
        .await
    }
}

/// [`connect`]'s Unix loop: the first of `paths` that answers AND is served
/// by an account [`server_uid_trusted`] keeps for `caller`. `server_uid`
/// reads the serving account off a connected stream (the kernel's peer
/// credentials in production; tests may report another).
#[cfg(unix)]
pub(crate) async fn connect_first_trusted<F>(
    paths: Vec<std::path::PathBuf>,
    caller: u32,
    server_uid: F,
) -> std::io::Result<Client>
where
    F: Fn(&std::path::Path, &tokio::net::UnixStream) -> std::io::Result<u32>,
{
    let mut last: Option<std::io::Error> = None;
    let mut refused: Option<std::io::Error> = None;
    for path in paths {
        let stream = match tokio::net::UnixStream::connect(&path).await {
            Ok(s) => s,
            Err(e) => {
                last = Some(e);
                continue;
            }
        };
        match server_uid(&path, &stream) {
            Ok(server) if server_uid_trusted(server, caller) => {
                return Ok(Client::new(Box::new(stream)));
            }
            Ok(server) => {
                let e = untrusted_socket(&path, server, caller);
                tracing::warn!(error = %e, "localapi: a socket served by another account was not used");
                refused.get_or_insert(e);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(refused
        .or(last)
        .unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no LocalAPI socket")))
}

/// The refusal for a socket whose server runs as `server`.
#[cfg(unix)]
fn untrusted_socket(path: &std::path::Path, server: u32, caller: u32) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!(
            "{} is served by uid {server}, which is neither this account (uid {caller}) nor root, \
             so it was not used; to talk to that daemon, run this as uid {server}",
            path.display()
        ),
    )
}

/// The OTHER daemon's socket, when this host runs two and [`connect`] would
/// have taken the per-user one.
///
/// macOS installs two halves by necessity — a per-user LaunchAgent for capture
/// and input, a root LaunchDaemon for the overlay — and they listen on
/// different sockets. `connect()` prefers the per-user one, so an unprivileged
/// `roomler status` on such a host answers for the half that has no overlay and
/// prints `overlay ip —`, while `roomler peers` prints nothing. Both are
/// truthful about the process they reached and completely misleading about the
/// machine, which reads as "the overlay is broken".
///
/// Returns `Some(path)` only when BOTH exist AND different processes answer
/// them, i.e. exactly when a caller could be looking at the wrong one.
///
/// #2511 — both existing is not two daemons. A system daemon older than #3736
/// also binds a per-user path, so a root CLI on a host with one root daemon
/// found both, and told its reader a second daemon ran and to use the sudo
/// they already had: on every `roomler exec <linux host> -- roomler status`.
/// Each socket is asked who answers it, by the peer's PID. A PID that cannot
/// be read keeps the note, because staying silent would hide a real second
/// daemon. Since #3736 root has no per-user candidate on its own (no private
/// runtime dir under `sudo`, cron or a system service; never on a Mac), and
/// with no per-user candidate there is nothing to compare.
///
/// #2871 — `exists()` on the system socket answers **false to the very caller
/// this note is for**: its directory is `0700 root` ([`prepare_unix_listener`]),
/// so the console user's `stat` fails with `EACCES`, and on a supervised Mac
/// (FR-43) the note never printed — `roomler status`, `peers` and `config ls`
/// answered for the per-user half with no word that a root half existed
/// (measured on 0.4.169). On a Mac the root half's presence IS visible to that
/// person, through the person socket it serves them ([`person_socket_path`],
/// FR-97 P2g), so that is read as the root half's evidence too.
#[cfg(unix)]
pub async fn other_daemon_socket() -> Option<std::path::PathBuf> {
    let user = per_user_socket_path()?;
    let system = system_socket_path();
    let user_exists = user.exists();
    let system_exists = system.exists() || macos_root_half_serves_me().await;
    let same_process = if user_exists && system_exists {
        match (socket_peer_pid(&user).await, socket_peer_pid(&system).await) {
            (Some(a), Some(b)) => Some(a == b),
            _ => None,
        }
    } else {
        None
    };
    second_daemon(user_exists, system_exists, same_process).then_some(system)
}

/// The decision behind [`other_daemon_socket`]: a second daemon only when
/// both sockets exist and they are not known to lead to one process.
#[cfg(unix)]
fn second_daemon(user_exists: bool, system_exists: bool, same_process: Option<bool>) -> bool {
    user_exists && system_exists && same_process != Some(true)
}

/// #2871 — the person socket a Mac's ROOT half serves THIS process's account
/// ([`person_socket_path`], FR-97 P2g): `None` as root, who reaches the
/// daemon's own socket, and `None` off macOS, where the person socket is the
/// person's own `$XDG_RUNTIME_DIR` path that [`connect`] tries first anyway.
///
/// Only root can make an entry in [`MACOS_PERSON_SOCKET_DIR`], and a caller
/// keeps what it finds there only after [`connect_unix_served_by_root`]'s uid
/// check, so a path from here is evidence of a root half, never a claim.
#[cfg(target_os = "macos")]
pub fn own_person_socket_path() -> Option<std::path::PathBuf> {
    // SAFETY: geteuid never fails.
    let uid = unsafe { libc::geteuid() };
    (uid != 0).then(|| person_socket_path(uid))
}

/// #2891 — does this process run as root? A companion that does reaches a
/// root daemon's own socket; one that does not reaches, at most, that
/// daemon's person socket ([`person_may`]), which sets only the console
/// person's own keys (#2871, design A) and, on a daemon older than that,
/// serves no config verb at all.
/// That is how its Device configuration page tells a refusal it must explain
/// (a Linux system install) from a daemon that is down.
#[cfg(unix)]
pub fn process_is_root() -> bool {
    // SAFETY: geteuid never fails.
    unsafe { libc::geteuid() == 0 }
}

/// #2871 — is a root half serving this (non-root) process's account its
/// person socket right now? The one evidence of a root daemon that a console
/// user on a Mac can read ([`other_daemon_socket`]): the system socket's
/// directory refuses their `stat`. Bounded, so a wedged root half costs a
/// CLI call half a second, not a hang.
#[cfg(target_os = "macos")]
async fn macos_root_half_serves_me() -> bool {
    let Some(path) = own_person_socket_path() else {
        return false;
    };
    if !path.exists() {
        return false;
    }
    tokio::time::timeout(
        std::time::Duration::from_millis(500),
        connect_unix_served_by_root(path),
    )
    .await
    .is_ok_and(|connected| connected.is_ok())
}

/// Off macOS the person socket, where there is one, is the person's own
/// `$XDG_RUNTIME_DIR/roomler.sock` — [`connect`]'s first candidate — so it
/// says nothing about a SECOND daemon.
#[cfg(all(unix, not(target_os = "macos")))]
async fn macos_root_half_serves_me() -> bool {
    false
}

/// The PID of whoever answers `path`, from its peer credentials (Linux's
/// `SO_PEERCRED`, macOS's `LOCAL_PEEREPID`). `None` when nothing answers
/// within half a second or the OS does not say.
#[cfg(unix)]
async fn socket_peer_pid(path: &std::path::Path) -> Option<tokio::net::unix::pid_t> {
    let stream = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        tokio::net::UnixStream::connect(path),
    )
    .await
    .ok()?
    .ok()?;
    stream.peer_cred().ok()?.pid()
}

/// Windows runs a single daemon, so there is never another one to point at.
#[cfg(windows)]
pub async fn other_daemon_socket() -> Option<std::path::PathBuf> {
    None
}

/// FR-84 D1 — how long to wait before the `attempt`-th retry of a pipe open
/// that was refused with `ERROR_PIPE_BUSY` (every listening instance taken):
/// `5, 10, 20, 40, 80, 160` ms, then `None` = give up and surface the error.
/// Bounded at 315 ms in total — this is an interactive path, and a daemon
/// that keeps every instance busy for longer than that is not "momentarily
/// between instances", it is wedged, and the caller must hear about it.
///
/// Before FR-84 the client retried ONCE after 50 ms. Against a single
/// listening instance that lost to the companion's own sibling poll every
/// 2 s: the loser's retry landed while the winner's instance was still being
/// replaced, and the error became an empty table.
#[cfg_attr(not(windows), allow(dead_code))] // only the pipe client backs off; the pure test runs everywhere
pub(crate) fn pipe_busy_backoff(attempt: u32) -> Option<std::time::Duration> {
    const LADDER_MS: [u64; 6] = [5, 10, 20, 40, 80, 160];
    LADDER_MS
        .get(attempt as usize)
        .map(|ms| std::time::Duration::from_millis(*ms))
}

/// Named-pipe connect, parameterised on the pipe name so tests can target a
/// private one, for this process's own account ([`connect_windows_checked`]).
#[cfg(windows)]
pub(crate) async fn connect_windows_at(pipe_name: &str) -> std::io::Result<Client> {
    let caller = own_account_sid().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "localapi: this process's own account cannot be read",
        )
    })?;
    connect_windows_checked(pipe_name, &caller).await
}

/// Unix-socket connect, parameterised on the path so tests can target a private
/// one. #3736 — kept only when this process's own account or root serves it
/// ([`server_uid_trusted`]).
#[cfg(unix)]
pub async fn connect_unix_at(path: std::path::PathBuf) -> std::io::Result<Client> {
    // SAFETY: geteuid never fails.
    connect_unix_checked(path, unsafe { libc::geteuid() }).await
}

/// [`connect_unix_at`] for a client running as `caller`.
#[cfg(unix)]
pub(crate) async fn connect_unix_checked(
    path: std::path::PathBuf,
    caller: u32,
) -> std::io::Result<Client> {
    connect_first_trusted(vec![path], caller, |_, stream| {
        Ok(stream.peer_cred()?.uid())
    })
    .await
}

/// SYSTEM's SID.
const SYSTEM_SID: &str = "S-1-5-18";
/// The Administrators group's SID: the owner of what an elevated
/// administrator creates, unless policy makes it the person.
const ADMINISTRATORS_SID: &str = "S-1-5-32-544";

/// #3736 — whether a client running as the account `caller_sid` keeps a pipe
/// whose owner is `owner_sid` (both as `S-1-…` text): SYSTEM, the
/// Administrators group, or the caller's own account. These are the owners
/// the daemon's pipe has (a SYSTEM worker's, an elevated one's, or a worker
/// that runs as the person), and no other account can make SYSTEM or the
/// Administrators group the owner of a pipe it creates. An owner that could
/// not be read is no account at all.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn pipe_owner_trusted(owner_sid: &str, caller_sid: &str) -> bool {
    owner_sid == SYSTEM_SID
        || owner_sid == ADMINISTRATORS_SID
        || (!owner_sid.is_empty() && owner_sid == caller_sid)
}

/// #3736 — the access a pipe client asks for: reading and writing data, and
/// nothing else. Never `GENERIC_WRITE`, whose `FILE_APPEND_DATA` is the
/// right to create an instance of the pipe, and nothing that changes the
/// pipe itself (`FILE_WRITE_ATTRIBUTES`: no client sets a pipe's state).
/// `GENERIC_READ` carries `READ_CONTROL`, which reading the owner needs.
#[cfg(windows)]
const PIPE_CLIENT_ACCESS: u32 = windows_sys::Win32::Foundation::GENERIC_READ
    | windows_sys::Win32::Storage::FileSystem::FILE_WRITE_DATA;

/// #3736 — overlapped, for tokio, and at identification level: the server
/// may learn who the client is, and may never act as it.
#[cfg(windows)]
const PIPE_CLIENT_FLAGS: u32 = windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED
    | windows_sys::Win32::Storage::FileSystem::SECURITY_SQOS_PRESENT
    | windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

/// #3736 — [`connect_windows_at`] for a client running as the account
/// `caller_sid`: the pipe is opened with [`PIPE_CLIENT_ACCESS`] and
/// [`PIPE_CLIENT_FLAGS`], retrying `ERROR_PIPE_BUSY` (every listening
/// instance taken) on the bounded [`pipe_busy_backoff`] ladder, and any other
/// open error (notably `ERROR_FILE_NOT_FOUND` = daemon not running)
/// propagates immediately. Then it is kept only when [`pipe_owner_trusted`]
/// holds for its owner, read through the client's own handle. Not the server
/// process's token: a person may not open a SYSTEM process's token, so that
/// check would refuse the real daemon.
#[cfg(windows)]
pub(crate) async fn connect_windows_checked(
    pipe_name: &str,
    caller_sid: &str,
) -> std::io::Result<Client> {
    let pipe = open_pipe_client(pipe_name).await?;
    let (owner, name) = pipe_owner(&pipe)?;
    if !pipe_owner_trusted(&owner, caller_sid) {
        let who = match &name {
            Some(n) => format!("{n} ({owner})"),
            None => owner.clone(),
        };
        let account = name.as_deref().unwrap_or(&owner);
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "{pipe_name} is owned by {who}, which is neither SYSTEM, the Administrators \
                 group nor this account ({caller_sid}), so it was not used. Where the device \
                 service runs as {account} (an attended install), run this as {account}"
            ),
        ));
    }
    Ok(Client::new(Box::new(pipe)))
}

/// [`connect_windows_checked`]'s open: the exact access and flags, on the
/// busy ladder.
#[cfg(windows)]
async fn open_pipe_client(
    pipe_name: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
    let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut attempt = 0u32;
    loop {
        // SAFETY: a NUL-terminated name; the handle is handed to tokio below,
        // which owns it from then on, or no handle was made.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                PIPE_CLIENT_ACCESS,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                PIPE_CLIENT_FLAGS,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            // SAFETY: a live pipe handle opened overlapped, owned by nothing
            // else; tokio takes it (and closes it on failure).
            return unsafe {
                tokio::net::windows::named_pipe::NamedPipeClient::from_raw_handle(handle as _)
            };
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            return Err(e);
        }
        match pipe_busy_backoff(attempt) {
            Some(delay) => {
                attempt += 1;
                tokio::time::sleep(delay).await;
            }
            None => return Err(e),
        }
    }
}

/// The owner of the pipe `pipe` is a client of, as `S-1-…` text, and its
/// account name when it resolves. Read through the client's own handle
/// (its `READ_CONTROL`). An owner that cannot be read is an error.
#[cfg(windows)]
fn pipe_owner(
    pipe: &tokio::net::windows::named_pipe::NamedPipeClient,
) -> std::io::Result<(String, Option<String>)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};
    let mut owner: PSID = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: a live pipe handle opened with READ_CONTROL; `owner` points into
    // `sd`, which the call allocates and is freed below, once.
    let rc = unsafe {
        GetSecurityInfo(
            pipe.as_raw_handle() as _,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    let read = (rc == 0 && !owner.is_null()).then(|| (sid_text(owner), account_name(owner)));
    if !sd.is_null() {
        // SAFETY: the one descriptor GetSecurityInfo allocated, freed once.
        unsafe { LocalFree(sd as _) };
    }
    match read {
        Some((Some(sid), name)) => Ok((sid, name)),
        _ if rc != 0 => Err(std::io::Error::from_raw_os_error(rc as i32)),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "localapi: the pipe's owner cannot be read",
        )),
    }
}

/// `DOMAIN\name` of `sid`, when it resolves.
#[cfg(windows)]
fn account_name(sid: windows_sys::Win32::Security::PSID) -> Option<String> {
    use windows_sys::Win32::Security::{LookupAccountSidW, SID_NAME_USE};
    let mut name = [0u16; 256];
    let mut domain = [0u16; 256];
    let mut name_len = name.len() as u32;
    let mut domain_len = domain.len() as u32;
    let mut kind: SID_NAME_USE = 0;
    // SAFETY: `sid` is valid for this call; the buffers are writable for the
    // lengths passed, which the call updates to the characters written.
    let ok = unsafe {
        LookupAccountSidW(
            std::ptr::null(),
            sid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        )
    } != 0;
    if !ok {
        return None;
    }
    let name = String::from_utf16(&name[..name_len as usize]).ok()?;
    let domain = String::from_utf16(&domain[..domain_len as usize]).ok()?;
    Some(if domain.is_empty() {
        name
    } else {
        format!("{domain}\\{name}")
    })
}

/// This process's own account, as `S-1-…` text: its token's user.
#[cfg(windows)]
fn own_account_sid() -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::TOKEN_QUERY;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = std::ptr::null_mut();
    // SAFETY: this process's own token; closed below, once.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let facts = token_facts(token);
    // SAFETY: the token opened above, closed once.
    unsafe { CloseHandle(token) };
    facts.and_then(|f| f.sid)
}

/// FR-97 P2g — [`connect_unix_at`], kept only when the process serving the
/// socket is ROOT (its uid, from the kernel). A Mac's per-user half asks the
/// root half's person socket for the machine's Devices and Mesh, and shows the
/// answer to the person as the machine's own. Only root can make an entry in
/// [`MACOS_PERSON_SOCKET_DIR`] in the first place, so this is the second lock:
/// a socket served by anyone else is refused, not believed.
#[cfg(unix)]
pub async fn connect_unix_served_by_root(path: std::path::PathBuf) -> std::io::Result<Client> {
    let stream = connect_unix_stream_served_by_root(path).await?;
    Ok(Client::new(Box::new(stream)))
}

/// #3967 — [`connect_unix_served_by_root`]'s stream itself, for a caller that
/// holds the connection open after its request: a two-row Mac's per-user
/// half, telling its root half that it lists the root half's questions
/// ([`Request::ConsentRelaying`]).
#[cfg(unix)]
pub async fn connect_unix_stream_served_by_root(
    path: std::path::PathBuf,
) -> std::io::Result<tokio::net::UnixStream> {
    let stream = tokio::net::UnixStream::connect(&path).await?;
    let server = stream.peer_cred()?.uid();
    if server != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is served by uid {server}, not root", path.display()),
        ));
    }
    Ok(stream)
}

impl Client {
    fn new(stream: Box<dyn ClientStream>) -> Self {
        Self {
            stream: tokio::io::BufReader::new(stream),
        }
    }

    /// One newline-JSON round-trip — write the request, read one response line.
    /// Mirrors the server's [`serve_connection`] framing.
    pub async fn request(&mut self, req: &Request) -> std::io::Result<Response> {
        let mut buf = serde_json::to_vec(req).map_err(std::io::Error::other)?;
        buf.push(b'\n');
        self.stream.write_all(&buf).await?;
        self.stream.flush().await?;

        let mut line = String::new();
        if self.stream.read_line(&mut line).await? == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "localapi: connection closed before a response",
            ));
        }
        serde_json::from_str(line.trim_end()).map_err(std::io::Error::other)
    }

    /// `Request::Status` → [`NodeStatus`]. A `Response::Error` maps to `Err`.
    pub async fn status(&mut self) -> std::io::Result<NodeStatus> {
        match self.request(&Request::Status).await? {
            Response::Status(s) => Ok(*s),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::Peers` → the peer list with connection types.
    pub async fn peers(&mut self) -> std::io::Result<Vec<PeerInfo>> {
        match self.request(&Request::Peers).await? {
            Response::Peers(p) => Ok(p),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::Flows` → active forwards / SOCKS5 listeners (empty on the agent
    /// daemon until the tunnel-client folds in at P3).
    pub async fn flows(&mut self) -> std::io::Result<Vec<FlowInfo>> {
        match self.request(&Request::Flows).await? {
            Response::Flows(f) => Ok(f),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::Ping` → the resolved `(overlay_ip, rtt_ms)`. A daemon
    /// [`Response::Error`] (unknown peer / not a netstack node / timeout)
    /// surfaces its message verbatim.
    pub async fn ping(
        &mut self,
        target: &str,
        timeout_ms: u64,
        prefer_v6: bool,
    ) -> std::io::Result<(String, f64)> {
        let req = Request::Ping {
            target: target.to_string(),
            timeout_ms,
            prefer_v6,
        };
        match self.request(&req).await? {
            Response::Pong {
                overlay_ip,
                rtt_micros,
                ..
            } => Ok((overlay_ip, rtt_micros as f64 / 1000.0)),
            Response::Error { message } => Err(std::io::Error::other(message)),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::ConsentPending` → remote-control sessions awaiting a decision.
    pub async fn consent_pending(&mut self) -> std::io::Result<Vec<ConsentRequest>> {
        match self.request(&Request::ConsentPending).await? {
            Response::ConsentPending(v) => Ok(v),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-27 — `Request::RcSessions` → remote-control sessions currently live
    /// on this device.
    pub async fn rc_sessions(&mut self) -> std::io::Result<Vec<RcSessionInfo>> {
        match self.request(&Request::RcSessions).await? {
            Response::RcSessions(v) => Ok(v),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-27 — `Request::RcDisconnect` → end a live session from the device
    /// side. `false` = no session with that id (already gone, or never here).
    pub async fn rc_disconnect(&mut self, session_id: &str) -> std::io::Result<bool> {
        let req = Request::RcDisconnect {
            session_id: session_id.to_string(),
        };
        match self.request(&req).await? {
            Response::RcDisconnected { ok } => Ok(ok),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::ConsentDecide` → approve/deny a pending consent. Returns
    /// whether the daemon recorded the decision.
    pub async fn consent_decide(&mut self, session_id: &str, allow: bool) -> std::io::Result<bool> {
        let req = Request::ConsentDecide {
            session_id: session_id.to_string(),
            allow,
        };
        match self.request(&req).await? {
            Response::ConsentDecided { ok } => Ok(ok),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::CreateForward` → the assigned flow id. A daemon
    /// [`Response::Error`] (bad node/remote, port unavailable, no agent WS)
    /// surfaces its message verbatim.
    pub async fn create_forward(
        &mut self,
        node: &str,
        local: u16,
        remote: &str,
        transport: &str,
        start_transport: &str,
    ) -> std::io::Result<String> {
        let req = Request::CreateForward {
            node: node.to_string(),
            local,
            remote: remote.to_string(),
            transport: transport.to_string(),
            start_transport: start_transport.to_string(),
        };
        match self.request(&req).await? {
            Response::FlowCreated { id } => Ok(id),
            Response::Error { message } => Err(std::io::Error::other(message)),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::CreateSocks5` → the assigned flow id.
    pub async fn create_socks5(
        &mut self,
        node: &str,
        local: u16,
        transport: &str,
    ) -> std::io::Result<String> {
        let req = Request::CreateSocks5 {
            node: node.to_string(),
            local,
            transport: transport.to_string(),
        };
        match self.request(&req).await? {
            Response::FlowCreated { id } => Ok(id),
            Response::Error { message } => Err(std::io::Error::other(message)),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::KillFlow` → whether a flow with that id was found + killed.
    pub async fn kill_flow(&mut self, id: &str) -> std::io::Result<bool> {
        match self
            .request(&Request::KillFlow { id: id.to_string() })
            .await?
        {
            Response::FlowKilled { ok } => Ok(ok),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::RouteList` → declared routes + live state.
    pub async fn route_list(&mut self) -> std::io::Result<Vec<RouteInfo>> {
        match self.request(&Request::RouteList).await? {
            Response::Routes(v) => Ok(v),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::RouteAdd` → the effective persisted descriptor (id
    /// generated if the request left it empty). A daemon
    /// [`Response::Error`] (duplicate id/port, bad node, config write
    /// failure) surfaces its message verbatim.
    pub async fn route_add(&mut self, route: RouteDescriptor) -> std::io::Result<RouteDescriptor> {
        match self.request(&Request::RouteAdd { route }).await? {
            Response::RouteAdded { route } => Ok(route),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::RouteRemove` → whether a route with that id existed.
    pub async fn route_remove(&mut self, id: &str) -> std::io::Result<bool> {
        match self
            .request(&Request::RouteRemove { id: id.to_string() })
            .await?
        {
            Response::RouteRemoved { ok } => Ok(ok),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::RouteSetEnabled` → whether a route with that id existed.
    pub async fn route_set_enabled(&mut self, id: &str, enabled: bool) -> std::io::Result<bool> {
        match self
            .request(&Request::RouteSetEnabled {
                id: id.to_string(),
                enabled,
            })
            .await?
        {
            Response::RouteUpdated { ok } => Ok(ok),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-84 D1 — `Request::RouteUpdate` → the effective persisted
    /// descriptor. A daemon [`Response::Error`] (unknown id, bad node,
    /// duplicate port, config write failure, or "unknown variant" from a
    /// daemon older than the verb) surfaces its message verbatim as `Err`.
    pub async fn route_update(
        &mut self,
        route: RouteDescriptor,
    ) -> std::io::Result<RouteDescriptor> {
        match self.request(&Request::RouteUpdate { route }).await? {
            Response::RouteReplaced { route } => Ok(route),
            other => Err(unexpected_response(other)),
        }
    }

    /// `Request::SetDeviceName` → the effective (trimmed) name the daemon
    /// persisted. An old daemon that predates the verb answers with a
    /// bad-request [`Response::Error`], which surfaces here as `Err` — callers
    /// with a legacy direct-file path can fall back on that.
    pub async fn set_device_name(&mut self, name: &str) -> std::io::Result<String> {
        match self
            .request(&Request::SetDeviceName {
                name: name.to_string(),
            })
            .await?
        {
            Response::DeviceNameSet { name } => Ok(name),
            other => Err(unexpected_response(other)),
        }
    }

    /// S1b — ask the daemon to archive the stale config copy on a
    /// split-config host. Returns `(ok, detail)`; an older daemon
    /// answers with a clean `Error` (surfaced as `Err`) so callers can
    /// fall back to showing the manual instructions.
    pub async fn config_cleanup_stale(&mut self) -> std::io::Result<(bool, String)> {
        match self.request(&Request::ConfigCleanupStale).await? {
            Response::ConfigCleaned { ok, detail } => Ok((ok, detail)),
            other => Err(unexpected_response(other)),
        }
    }

    /// S2 — fetch the editable config surface (key + current value +
    /// editor metadata). An older daemon answers with a clean `Error`
    /// (surfaced as `Err`) so callers can hide the editor.
    pub async fn config_entries(&mut self) -> std::io::Result<Vec<ConfigEntry>> {
        match self.request(&Request::ConfigGet).await? {
            Response::ConfigEntries(entries) => Ok(entries),
            other => Err(unexpected_response(other)),
        }
    }

    /// S2 — set (`Some(value)`) or clear (`None`) one editable config
    /// key; the daemon validates + persists and echoes the updated entry.
    pub async fn config_set(
        &mut self,
        key: &str,
        value: Option<&str>,
    ) -> std::io::Result<ConfigEntry> {
        match self
            .request(&Request::ConfigSet {
                key: key.to_string(),
                value: value.map(str::to_string),
            })
            .await?
        {
            Response::ConfigUpdated { entry } => Ok(entry),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-52 gate 4 — hand the daemon a plaintext password to register.
    ///
    /// ⚠️ Slow **on purpose**: the daemon derives the record with Argon2id, so
    /// this round trip is the KDF's cost (hundreds of ms, and more on a weak
    /// CPU). A caller must not treat a delay here as a hung daemon.
    pub async fn external_password_set(
        &mut self,
        password: &str,
    ) -> std::io::Result<ExternalPasswordState> {
        match self
            .request(&Request::ExternalPasswordSet {
                password: Secret(password.to_string()),
            })
            .await?
        {
            Response::ExternalPassword(state) => Ok(state),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-52 gate 4 — drop the stored record.
    pub async fn external_password_clear(&mut self) -> std::io::Result<ExternalPasswordState> {
        match self.request(&Request::ExternalPasswordClear).await? {
            Response::ExternalPassword(state) => Ok(state),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-52 — read gates 3 and 4 as the device sees them.
    pub async fn external_password_status(&mut self) -> std::io::Result<ExternalPasswordState> {
        match self.request(&Request::ExternalPasswordStatus).await? {
            Response::ExternalPassword(state) => Ok(state),
            other => Err(unexpected_response(other)),
        }
    }

    /// S2 — tail one of the daemon's log files (`daemon` / `service` /
    /// `panic`). Returns `(path, total_size, content)`; poll `size` to
    /// detect growth. An older daemon answers with a clean `Error`.
    pub async fn tail_log(
        &mut self,
        source: &str,
        max_bytes: Option<u64>,
    ) -> std::io::Result<(String, u64, String)> {
        match self
            .request(&Request::TailLog {
                source: source.to_string(),
                max_bytes,
            })
            .await?
        {
            Response::LogTail {
                path,
                size,
                content,
            } => Ok((path, size, content)),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-85 — start a recording of this device's screen. Answers once the
    /// recorder has begun encoding (the state names the file and encoder) or
    /// refused (an `Err` naming why). Console user only.
    pub async fn record_start(&mut self, opts: RecordStartOpts) -> std::io::Result<RecordingState> {
        match self.request(&Request::RecordStart { opts }).await? {
            Response::Recording(s) => Ok(s),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-85 — stop the active recording. Answers once the file is final
    /// (`last` says how it ended). Console user only.
    pub async fn record_stop(&mut self) -> std::io::Result<RecordingState> {
        match self.request(&Request::RecordStop).await? {
            Response::Recording(s) => Ok(s),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-85 — what the recorder is doing, and how the last recording ended.
    pub async fn record_status(&mut self) -> std::io::Result<RecordingState> {
        match self.request(&Request::RecordStatus).await? {
            Response::Recording(s) => Ok(s),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-92 — keep busy's state on this device.
    pub async fn keep_busy_status(&mut self) -> std::io::Result<KeepBusyInfo> {
        match self.request(&Request::KeepBusyStatus).await? {
            Response::KeepBusy(s) => Ok(s),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-92 — stop keep busy. Answers with the state once the engine has
    /// applied it (or after a short wait — then `on` may still read true).
    pub async fn keep_busy_off(&mut self) -> std::io::Result<KeepBusyInfo> {
        match self.request(&Request::KeepBusyOff).await? {
            Response::KeepBusy(s) => Ok(s),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-92 P10 — turn keep busy on, as the person at this computer.
    /// Answers with the state once the engine has applied it (or refused:
    /// then `on` is false and `reason` says why).
    pub async fn keep_busy_on(&mut self, opts: KeepBusyStartOpts) -> std::io::Result<KeepBusyInfo> {
        match self.request(&Request::KeepBusyOn { opts }).await? {
            Response::KeepBusy(s) => Ok(s),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-85 — the recordings folder, why it is that one, and its recordings.
    pub async fn recordings_list(&mut self) -> std::io::Result<RecordingsListing> {
        match self.request(&Request::RecordingsList).await? {
            Response::Recordings(l) => Ok(l),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-85 — delete one recording (and its sidecar) by file name. Console
    /// user only.
    pub async fn recording_delete(&mut self, name: &str) -> std::io::Result<()> {
        match self
            .request(&Request::RecordingDelete {
                name: name.to_string(),
            })
            .await?
        {
            Response::RecordingDeleted { ok: true, .. } => Ok(()),
            Response::RecordingDeleted { message, .. } => Err(std::io::Error::other(
                message.unwrap_or_else(|| "the recording was not deleted".into()),
            )),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-84 D5b — `Request::Devices` → one page of the devices this device
    /// may see. The error says WHY not, by cause ([`DirectoryError`]): the
    /// server's refusal as the daemon relayed it, a daemon too old to know
    /// the verb, or the pipe itself — each has a different fallback.
    pub async fn devices(
        &mut self,
        org: &str,
        query: &DevicesQuery,
    ) -> Result<DevicesPage, DirectoryError> {
        let req = Request::Devices {
            org: org.to_string(),
            page: query.page,
            per_page: query.per_page,
            q: query.q.clone(),
            sort: query.sort.clone(),
            dir: query.dir.clone(),
        };
        match self.request(&req).await? {
            Response::Devices(page) => Ok(*page),
            other => Err(directory_error(other)),
        }
    }

    /// FR-84 D5b — `Request::Mesh` → the mesh graph for the same set.
    /// `Ok` with `enabled: false` is the server's statistics being off.
    pub async fn mesh(&mut self, org: &str) -> Result<MeshView, DirectoryError> {
        let req = Request::Mesh {
            org: org.to_string(),
        };
        match self.request(&req).await? {
            Response::Mesh(view) => Ok(*view),
            other => Err(directory_error(other)),
        }
    }

    /// FR-84 D3 — ask the daemon to restart itself through its supervisor.
    /// `Err` only when the exchange itself failed; the daemon's decision —
    /// accepted, refused, or "I predate the verb" — is the [`RestartAnswer`].
    /// After `Accepted` the daemon exits: this connection is spent.
    pub async fn restart_daemon(&mut self, reason: &str) -> std::io::Result<RestartAnswer> {
        let resp = self
            .request(&Request::RestartDaemon {
                reason: reason.to_string(),
            })
            .await?;
        Ok(RestartAnswer::from_response(resp))
    }

    /// FR-84 D4 — what this device can encode, from the probe's cached
    /// result. An older daemon answers with a bad-request [`Response::Error`]
    /// (surfaced as `Err`), which a client renders as "update the service".
    pub async fn encoder_caps(&mut self) -> std::io::Result<EncoderCapsSummary> {
        match self.request(&Request::EncoderCaps).await? {
            Response::EncoderCaps(summary) => Ok(summary),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-151 — what live work the daemon serves. A daemon older than FR-151
    /// answers a bad-request [`Response::Error`], surfaced as `Err` with its
    /// message kept, which [`is_unknown_verb`] recognises.
    pub async fn live_work(&mut self) -> std::io::Result<LiveWorkInfo> {
        match self.request(&Request::LiveWork).await? {
            Response::LiveWork(info) => Ok(info),
            other => Err(unexpected_response(other)),
        }
    }

    /// FR-151 — record this person's own ask for an update in their daemon.
    /// A refusal, or an older daemon, is `Err`.
    pub async fn ask_for_update(&mut self) -> std::io::Result<()> {
        match self.request(&Request::AskForUpdate).await? {
            Response::UpdateAskRecorded => Ok(()),
            other => Err(unexpected_response(other)),
        }
    }
}

/// FR-84 D3 — what a daemon said to [`Request::RestartDaemon`], classified
/// once here so the CLI and the companion cannot disagree about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartAnswer {
    /// Accepted: the daemon `leaving` exits with `exit_code`; `restart_by`
    /// says who relaunches it (see [`Response::DaemonRestarting`]).
    Accepted {
        supervisor: String,
        restart_by: String,
        exit_code: i32,
        leaving: DaemonInstance,
        /// #1684 — the supervisor's own bound on how long the relaunch may
        /// take, in seconds; `None` when unknown (an older daemon, or a
        /// non-systemd supervisor). A caller waits at least this long.
        restart_within_s: Option<u64>,
    },
    /// Refused, with the daemon's own reason (shown verbatim).
    Refused(String),
    /// The daemon predates the verb — it cannot parse the request at all.
    Unsupported(String),
}

/// FR-84 D3 — one daemon PROCESS: its pid and when it started. Two answers
/// come from the same process only if both match — a pid alone does not
/// say it, because Windows can give a just-freed PID to the very next
/// process, and after a restart that is the relaunched daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DaemonInstance {
    pub pid: Option<u32>,
    pub started_at_ms: Option<u64>,
}

impl DaemonInstance {
    /// The process a `Status` answer came from.
    pub fn of(status: &NodeStatus) -> Self {
        Self {
            pid: status.pid,
            started_at_ms: status.started_at_ms,
        }
    }

    /// The process a `DaemonRestarting` answer came from (`0` = not
    /// reported).
    pub fn leaving(pid: u32, started_at_ms: u64) -> Self {
        Self {
            pid: (pid != 0).then_some(pid),
            started_at_ms: (started_at_ms != 0).then_some(started_at_ms),
        }
    }
}

/// FR-84 D5b — a non-answer to `Devices` / `Mesh`, classified by cause.
fn directory_error(resp: Response) -> DirectoryError {
    match resp {
        Response::Upstream {
            code,
            message,
            status,
        } => DirectoryError::Upstream {
            code,
            message,
            status,
        },
        Response::Error { message } => DirectoryError::from_daemon_error(message),
        other => DirectoryError::Io(std::io::Error::other(format!(
            "localapi: unexpected response: {other:?}"
        ))),
    }
}

impl RestartAnswer {
    pub fn from_response(resp: Response) -> Self {
        match resp {
            Response::DaemonRestarting {
                supervisor,
                restart_by,
                exit_code,
                pid,
                started_at_ms,
                restart_within_s,
            } => RestartAnswer::Accepted {
                supervisor,
                restart_by,
                exit_code,
                leaving: DaemonInstance::leaving(pid, started_at_ms),
                restart_within_s,
            },
            Response::Error { message } if is_unknown_verb(&message) => {
                RestartAnswer::Unsupported(message)
            }
            Response::Error { message } => RestartAnswer::Refused(message),
            other => RestartAnswer::Refused(format!("unexpected answer: {other:?}")),
        }
    }
}

/// The one reply a daemon gives to a verb it has never heard of: its serde
/// rejects the tag with "unknown variant". Every "this service predates …"
/// message in a client keys on this, and only this.
pub fn is_unknown_verb(message: &str) -> bool {
    message.contains("unknown variant")
}

/// #1684 — margin added to the supervisor's own stop+relaunch bound
/// ([`Response::DaemonRestarting::restart_within_s`]) before a caller gives up:
/// the bound covers `TimeoutStopSec + RestartSec`, after which the relaunched
/// daemon still has to boot and open its LocalAPI. Success returns the instant
/// a new daemon answers, so this only moves the give-up point.
pub const RESTART_WAIT_MARGIN: std::time::Duration = std::time::Duration::from_secs(15);

/// #1684 — the most a caller will ever wait, whatever the supervisor reports: a
/// unit with `TimeoutStopSec=1h` must not turn `roomler restart` into an
/// hour-long hang.
pub const RESTART_WAIT_CAP: std::time::Duration = std::time::Duration::from_secs(600);

/// #1684 — how long a caller should wait for the relaunched daemon: at least
/// `floor` (the historic fixed wait, so a wait never SHORTENS), and at least
/// the supervisor's reported bound plus [`RESTART_WAIT_MARGIN`], capped at
/// [`RESTART_WAIT_CAP`]. `hint` is `Response::DaemonRestarting::restart_within_s`
/// — `None` (an older daemon, or a non-systemd supervisor) keeps `floor`.
pub fn restart_wait(hint: Option<u64>, floor: std::time::Duration) -> std::time::Duration {
    let want = match hint {
        Some(secs) => {
            floor.max(std::time::Duration::from_secs(secs).saturating_add(RESTART_WAIT_MARGIN))
        }
        None => floor,
    };
    want.min(RESTART_WAIT_CAP)
}

/// FR-84 D3 — how often a caller waiting out a restart polls `Status`.
pub const RESTART_POLL: std::time::Duration = std::time::Duration::from_millis(500);
/// FR-84 D3 — the least time between two "start the service" attempts by a
/// caller that owns the relaunch (`restart_by: "caller"`).
pub const RESTART_START_EVERY: std::time::Duration = std::time::Duration::from_secs(3);

/// FR-84 D3 — one poll of a restart in progress, as the waiting caller sees
/// the endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartProbe {
    /// A daemon answered `Status` — this process.
    Up(DaemonInstance),
    /// No daemon at all: the pipe does not exist / nothing listens on the
    /// socket.
    Gone,
    /// The endpoint exists but did not answer — busy, or mid-shutdown.
    Busy,
}

/// FR-84 D3 — what a waiting caller does after one probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartStep {
    /// A NEW daemon answered (its pid, when it reports one).
    Back(Option<u32>),
    /// Keep polling.
    Wait,
    /// Nothing is running and the relaunch is ours: start the service, then
    /// keep polling.
    StartThenWait,
}

/// The waiting caller's decision, pure. The daemon that accepted the restart
/// keeps answering for a moment after it said yes, so "reachable" is not
/// "back" — only a different PROCESS is ([`DaemonInstance`]: pid AND start
/// time, because the relaunched daemon may well get the old one's pid). And a
/// caller that owns the relaunch starts the service whenever NOTHING answers
/// (never while the old process still does), again every
/// [`RESTART_START_EVERY`] until something does: under the Scheduled Task a
/// start that lands while the old instance is still exiting is dropped by its
/// `IgnoreNew` policy, so one attempt is not enough, and every extra one is
/// harmless.
pub fn restart_step(
    probe: RestartProbe,
    leaving: DaemonInstance,
    caller_starts: bool,
    start_due: bool,
) -> RestartStep {
    match probe {
        RestartProbe::Up(answered) if answered == leaving => RestartStep::Wait,
        RestartProbe::Up(answered) => RestartStep::Back(answered.pid),
        RestartProbe::Gone if caller_starts && start_due => RestartStep::StartThenWait,
        RestartProbe::Gone | RestartProbe::Busy => RestartStep::Wait,
    }
}

/// Probe the LocalAPI endpoint once for [`restart_step`].
pub async fn probe_restart() -> RestartProbe {
    match connect().await {
        Ok(mut client) => match client.status().await {
            Ok(status) => RestartProbe::Up(DaemonInstance::of(&status)),
            Err(_) => RestartProbe::Busy,
        },
        // No pipe (Windows), no socket file or nothing listening on it (unix,
        // where an exited daemon can leave the file behind).
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            RestartProbe::Gone
        }
        Err(_) => RestartProbe::Busy,
    }
}

/// FR-84 D3 — the caller's half of a restart the daemon accepted: poll until
/// a daemon process other than `leaving` answers, running `start` along the
/// way when the relaunch is the caller's (`caller_starts`, i.e. `restart_by:
/// "caller"`). `Ok` carries the new daemon's pid; `Err` says what was seen by
/// the deadline (and the last start failure, if any), worded for a person.
pub async fn wait_for_restart<F, Fut>(
    leaving: DaemonInstance,
    caller_starts: bool,
    mut start: F,
    within: std::time::Duration,
) -> Result<Option<u32>, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let begun = tokio::time::Instant::now();
    let mut last_start: Option<tokio::time::Instant> = None;
    let mut start_error: Option<String> = None;
    loop {
        let due = last_start.is_none_or(|t| t.elapsed() >= RESTART_START_EVERY);
        match restart_step(probe_restart().await, leaving, caller_starts, due) {
            RestartStep::Back(pid) => return Ok(pid),
            RestartStep::StartThenWait => {
                last_start = Some(tokio::time::Instant::now());
                start_error = start().await.err();
            }
            RestartStep::Wait => {}
        }
        if begun.elapsed() >= within {
            return Err(match start_error {
                Some(e) => format!(
                    "no new daemon answered within {} s; the last attempt to start it failed: {e}",
                    within.as_secs()
                ),
                None => format!("no new daemon answered within {} s", within.as_secs()),
            });
        }
        tokio::time::sleep(RESTART_POLL).await;
    }
}

/// Map an error / mismatched response to an `io::Error` for the typed helpers.
fn unexpected_response(resp: Response) -> std::io::Error {
    match resp {
        Response::Error { message } => std::io::Error::other(format!("localapi error: {message}")),
        other => std::io::Error::other(format!("localapi: unexpected response: {other:?}")),
    }
}

/// FR-47 — the last time the server REFUSED this node's overlay join, as
/// [`NodeStatus::join_refusal`] reports it.
///
/// The failure this exists for: before the refusal frame, a node that could
/// not be given an address simply waited for a netmap that never arrived, so
/// it was indistinguishable from one that was merely offline — on the host as
/// much as on the dashboard. The daemon log carries the reason now; this puts
/// it where an operator actually looks first.
///
/// ⚠️ Reported even after a LATER join succeeds, with its timestamp, rather
/// than being cleared: "we were refused twenty minutes ago and are fine now"
/// is a different and more useful fact than silence, and it is the only trace
/// left once the log has rotated. `connected` already says whether the node is
/// up right now, so this cannot be mistaken for the current state.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct JoinRefusalStatus {
    /// The enumerated reason, as the wire spelled it
    /// (`address_space_exhausted`, `network_unavailable`, `store_unavailable`,
    /// or `unknown` from a newer server).
    #[serde(default)]
    pub reason: String,
    /// The server's human-readable detail.
    #[serde(default)]
    pub detail: String,
    /// Unix seconds when the refusal arrived.
    #[serde(default)]
    pub at_unix: i64,
    /// Whether another attempt could plausibly succeed. A full block does not
    /// empty on retry; a transient store fault might.
    #[serde(default)]
    pub retryable: bool,
}

/// FR-33 — one captured LAN prefix, as [`NodeStatus::lan_captures`] reports it.
/// Detect-and-report only: the daemon never routes around a capture.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct LanCaptureStatus {
    /// The captured prefix, `a.b.c.d/n`.
    #[serde(default)]
    pub prefix: String,
    /// The interface that owns our address in it (name).
    #[serde(default)]
    pub owner: String,
    /// The interface a packet to a neighbour in the prefix actually leaves by
    /// (ifindex on Windows, device name on Unix).
    #[serde(default)]
    pub via: String,
    /// That interface's name when the daemon could resolve it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via_name: Option<String>,
}

/// #3998 — whether this account's OWN endpoint is gone: the first one
/// [`connect`] tries, the per-user socket, is not there or nothing listens on
/// it. On a Linux system install that socket is the person socket its root
/// daemon serves the person at the seat; on a Mac it is the per-user half's,
/// or a one-row Mac's screen worker's. Each goes with its daemon.
///
/// With it gone, no device service is there for this account, whatever a
/// later endpoint answered. `connect` returns its LAST endpoint's error, and
/// on a Linux system install or a Mac that is the system socket, in a folder
/// only root may enter: a stopped daemon reads there as `PermissionDenied`,
/// exactly as a running one does. `false` with no own endpoint to look at.
#[cfg(unix)]
pub async fn own_endpoint_gone() -> bool {
    match per_user_socket_path() {
        Some(path) => endpoint_gone(&path).await,
        None => false,
    }
}

/// #3998 — on Windows the pipe is [`connect`]'s only endpoint, and its own
/// `NotFound` already says that no service is there.
#[cfg(windows)]
pub async fn own_endpoint_gone() -> bool {
    false
}

/// #3998 — how long [`endpoint_gone`] waits for a connect: a unix socket
/// answers at once, or is there and busy.
#[cfg(unix)]
const ENDPOINT_GONE_WITHIN: std::time::Duration = std::time::Duration::from_millis(500);

/// #3998 — whether nothing a client could reach is at `path`: no socket, or
/// one that nothing listens on (a daemon that stopped and left it behind).
/// A socket that a service listens on is not gone, however busy or silent.
#[cfg(unix)]
pub(crate) async fn endpoint_gone(path: &std::path::Path) -> bool {
    match tokio::time::timeout(ENDPOINT_GONE_WITHIN, tokio::net::UnixStream::connect(path)).await {
        Ok(Err(e)) => matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        ),
        Ok(Ok(_)) | Err(_) => false,
    }
}

/// #4202 — why [`serve_person_listener`] drops a caller that [`person_peer_ok`]
/// refused, from what `peer_cred` answered for it: `None` when it read the
/// caller, else its error. It decides the line the drop is logged with and
/// nothing else: every such caller is dropped before a byte of it is read. On
/// plain facts, so it is tested on every platform.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
#[derive(Debug)]
enum PersonDrop<'e> {
    /// Read, and neither the socket's person nor root: another account. A WARN
    /// that names its uid, as before #4202.
    Stranger,
    /// `ENOTCONN`: the caller closed its end before its credentials were read,
    /// so nobody waits on the connection. A Mac answers so: tokio's `peer_cred`
    /// asks `LOCAL_PEEREPID` first, and the kernel answers that with `ENOTCONN`
    /// once the caller's end is gone, while Linux still reads such a caller from
    /// what it saved at `connect`. The person's own `roomler status` leaves one
    /// whenever the root half is slower than its check
    /// ([`macos_root_half_serves_me`]). A debug line that says the caller left,
    /// where a WARN called it a refused stranger with `peer_uid=None`.
    Gone,
    /// Any other error: a WARN that names it.
    Unread(&'e std::io::Error),
}

#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
impl<'e> PersonDrop<'e> {
    fn of(read_error: Option<&'e std::io::Error>) -> Self {
        match read_error {
            None => Self::Stranger,
            Some(e) if e.kind() == std::io::ErrorKind::NotConnected => Self::Gone,
            Some(e) => Self::Unread(e),
        }
    }

    /// Logs the drop. `peer_uid` is the uid `peer_cred` read, if it read one.
    fn log(self, peer_uid: Option<u32>, owner_uid: u32) {
        match self {
            Self::Stranger => tracing::warn!(
                peer_uid = ?peer_uid, owner_uid,
                "localapi: person socket refused a caller that is neither its person nor root"
            ),
            Self::Gone => tracing::debug!(
                owner_uid,
                "localapi: person socket: a caller closed its connection before it was read; nothing to serve"
            ),
            Self::Unread(e) => tracing::warn!(
                error = %e, owner_uid,
                "localapi: person socket refused a caller whose credentials could not be read"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2531 — how often a test's person socket checks its path.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const CHECK: std::time::Duration = std::time::Duration::from_millis(20);

    /// #2511 — one process behind both sockets is one daemon (a system daemon
    /// older than #3736 also binds a per-user path), and only that case goes
    /// quiet.
    #[cfg(unix)]
    #[test]
    fn one_daemon_behind_both_sockets_is_not_a_second_daemon() {
        assert!(
            !second_daemon(true, true, Some(true)),
            "an older system daemon's per-user bind"
        );
        assert!(second_daemon(true, true, Some(false)), "macOS's two halves");
        assert!(second_daemon(true, true, None), "unknowable: keep the note");
        assert!(
            !second_daemon(true, false, None),
            "only the per-user socket"
        );
        assert!(
            !second_daemon(false, true, Some(false)),
            "only the system socket"
        );
    }

    /// #2511 — the PID the decision compares is the listener's: our own
    /// process, for a listener this test holds.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_peer_pid_of_a_listener_is_its_process() {
        let path = std::env::temp_dir().join(format!("roomler-2511-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).expect("bind a test socket");
        let accept = tokio::spawn(async move { listener.accept().await.map(|_| ()) });
        let pid = socket_peer_pid(&path).await;
        let _ = accept.await;
        let _ = std::fs::remove_file(&path);
        assert_eq!(pid, Some(std::process::id() as tokio::net::unix::pid_t));
        assert_eq!(
            socket_peer_pid(&path).await,
            None,
            "nothing answers a removed socket"
        );
    }

    /// FR-97 P0c-3 — WIRE SHAPE. An OS-TUN exit client's status is
    /// byte-identical to one from before the field existed, and a status from
    /// an older daemon (no key) reads as an OS-TUN node, never as SOCKS-only.
    #[test]
    fn socks5_port_is_absent_on_an_os_tun_node_and_carried_for_netstack() {
        let os_tun = ExitNodeStatus {
            selector: "exit".into(),
            active: true,
            withheld_reason: None,
            v6_active: true,
            v6_withheld_reason: None,
            dns_steered: true,
            socks5_port: None,
        };
        let json = serde_json::to_string(&os_tun).unwrap();
        assert!(!json.contains("socks5_port"), "{json}");
        assert!(!json.contains("v6_withheld_reason"), "{json}");
        let older: ExitNodeStatus = serde_json::from_str(
            r#"{"selector":"exit","active":true,"v6_active":true,"dns_steered":true}"#,
        )
        .unwrap();
        assert_eq!(older, os_tun);
        let netstack = ExitNodeStatus {
            socks5_port: Some(1080),
            v6_active: false,
            dns_steered: false,
            ..os_tun
        };
        let json = serde_json::to_string(&netstack).unwrap();
        assert!(json.contains(r#""socks5_port":1080"#), "{json}");
        assert_eq!(
            serde_json::from_str::<ExitNodeStatus>(&json).unwrap(),
            netstack
        );
    }

    /// WIRE SHAPE. A node that is not serving relay probes must produce
    /// **byte-identical** status JSON to one built before FR-19 existed —
    /// otherwise every older `roomler status` / desktop reader has its shape
    /// changed by a feature it does not have.
    ///
    /// And the `Some` case must carry the counters even when they are zero:
    /// "serving, has answered nothing" is a real and important state, and it
    /// is the one a freshly-restarted relay is in while someone is asking
    /// whether it works.
    #[test]
    fn org_relay_is_absent_when_not_serving_and_explicit_when_it_is() {
        let mut s = Mock.status();
        s.org_relay = None;
        let json = serde_json::to_string(&s).unwrap();
        assert!(
            !json.contains("org_relay"),
            "a non-serving node must not emit the key at all: {json}"
        );

        s.org_relay = Some(OrgRelayStatus {
            listening: "0.0.0.0:3478".into(),
            answered: 0,
            refused_not_shaped: 0,
            refused_not_probe: 0,
            refused_rate_limited: 0,
        });
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""listening":"0.0.0.0:3478""#), "{json}");
        assert!(
            json.contains(r#""answered":0"#),
            "zero counters must be PRESENT, not skipped -- 'serving and idle' \
             is not the same state as 'not serving': {json}"
        );

        // Round trip, so an older field order or a rename is caught here.
        let back: NodeStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(back.org_relay, s.org_relay);
    }

    /// FR-33 — the probe-off state must be distinguishable on the wire from
    /// both "probed, clear" and "old daemon": `lan_capture_probe: false`
    /// travels, and a daemon that predates the field reads as `None` (so the
    /// CLI keeps its old silence rather than inventing a verdict).
    #[test]
    fn lan_capture_probe_flag_is_additive_on_the_wire() {
        let mut s = Mock.status();
        s.lan_captures = None;
        s.lan_capture_probe = Some(false);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""lan_capture_probe":false"#), "{json}");
        assert!(
            !json.contains("lan_captures"),
            "probe off ⇒ no capture list at all, not an empty one: {json}"
        );
        let back: NodeStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(back.lan_capture_probe, Some(false));
        assert_eq!(back.lan_captures, None);

        // An older daemon omits both fields.
        let old: NodeStatus =
            serde_json::from_str(&json.replace(r#","lan_capture_probe":false"#, "")).unwrap();
        assert_eq!(old.lan_capture_probe, None);
        assert_eq!(old.lan_captures, None);
    }

    struct Mock;
    #[async_trait]
    impl LocalApiState for Mock {
        fn status(&self) -> NodeStatus {
            NodeStatus {
                node_id: "n1".into(),
                name: "devbox".into(),
                version: "0.3.0-rc.154".into(),
                mode: DaemonMode::Service,
                privileged: None,
                tenant_id: Some("t1".into()),
                overlay_ip: Some("100.64.0.2".into()),
                overlay_ip6: None,
                network_from: None,
                connected: true,
                power: None,
                ephemeral: false,
                exit_node: None,
                route_offer_withheld: None,
                host_firewall: None,
                config_path: None,
                waiting_for_machine_enrollment: false,
                dns: None,
                srflx: None,
                warm_relay: None,
                lan_captures: None,
                lan_capture_probe: None,
                join_refusal: None,
                orgs: Vec::new(),
                direct_socks: Vec::new(),
                direct_bind_walks: None,
                roam_adoptions: None,
                route_guard: None,
                route_wave_arms: None,
                route_yields: None,
                route_wave_pulls: None,
                disco_answered: None,
                org_relay: None,
                legacy_env_uses: Some(Vec::new()),
                retired_env_present: Some(Vec::new()),
                files_dir: None,
                last_install: None,
                derp_inbound_drops: None,
                netcheck: None,
                pid: None,
                started_at_ms: None,
                macos_grants: None,
                gui_worker: None,
                companion_too_old: None,
                overlay_v4_blocks: Vec::new(),
            }
        }
        fn peers(&self) -> Vec<PeerInfo> {
            vec![
                PeerInfo {
                    node_id: "n2".into(),
                    name: "winhost-a".into(),
                    org: String::new(),
                    overlay_ip: Some("100.64.0.1".into()),
                    overlay_ip6: None,
                    online: true,
                    connection: ConnectionType::Tunnel,
                    upgrading: false,
                    stalled: false,
                    rtt_ms: Some(52),
                    last_seen_ms: Some(1000),
                    agent_id: Some("6a074fe5ef3ba556ab041966".into()),
                    relay_local: Some("94.130.141.74:10850".into()),
                    relay_dst: Some("5.9.157.226:12728".into()),
                    relay_kind: None,
                    relay_transport: None,
                    relay_server: None,
                    why: None,
                    probes: Vec::new(),
                    debug: None,
                    control_down: None,
                },
                PeerInfo {
                    node_id: "n3".into(),
                    name: "home".into(),
                    org: String::new(),
                    overlay_ip: Some("100.64.0.9".into()),
                    overlay_ip6: None,
                    online: true,
                    connection: ConnectionType::Direct,
                    upgrading: false,
                    stalled: false,
                    rtt_ms: Some(3),
                    last_seen_ms: Some(1200),
                    agent_id: None,
                    relay_local: None,
                    relay_dst: None,
                    relay_kind: None,
                    relay_transport: None,
                    relay_server: None,
                    why: None,
                    probes: Vec::new(),
                    debug: None,
                    control_down: None,
                },
            ]
        }
        fn flows(&self) -> Vec<FlowInfo> {
            vec![FlowInfo {
                id: "f1".into(),
                kind: FlowKind::Socks5,
                local_addr: "127.0.0.1:1080".into(),
                target: None,
                node: Some("winhost-a".into()),
                transport: "quic-v1".into(),
                active_flows: 2,
                bytes_in: 4096,
                bytes_out: 8192,
            }]
        }
        /// Whoever asks is at the seat here: the tests that use this mock are
        /// about other gates. The seat check has its own states (`SeatAt`,
        /// `NoSeat`).
        async fn at_the_seat_now(&self, _uid: u32) -> AtTheSeat {
            AtTheSeat::Yes
        }
        fn consent_pending(&self) -> Vec<ConsentRequest> {
            vec![ConsentRequest {
                session_id: "sess-1".into(),
                controller_name: "alice".into(),
                permissions: "view|control".into(),
                timeout_secs: 30,
                kind: "rc".into(),
                detail: String::new(),
                expires_at_ms: 0,
                surface: String::new(),
                org: "Acme".into(),
            }]
        }
        fn consent_decide(&self, session_id: &str, allow: bool) -> bool {
            // Test echo: proves both args crossed the wire (real impl writes a
            // sentinel). Records only a non-empty session that was approved.
            !session_id.is_empty() && allow
        }
        async fn create_forward(
            &self,
            node: &str,
            local: u16,
            _remote: &str,
            _transport: &str,
            _start_transport: &str,
        ) -> Response {
            // Echo the args back as the flow id so the test proves they crossed.
            Response::FlowCreated {
                id: format!("{node}:{local}"),
            }
        }
        async fn create_socks5(&self, node: &str, local: u16, _transport: &str) -> Response {
            Response::FlowCreated {
                id: format!("socks-{node}:{local}"),
            }
        }
        fn kill_flow(&self, id: &str) -> bool {
            id == "f1"
        }
    }

    #[test]
    fn handle_dispatches_each_verb() {
        let s = Mock;
        match handle(&Request::Status, &s) {
            Response::Status(st) => {
                assert_eq!(st.overlay_ip.as_deref(), Some("100.64.0.2"));
                assert_eq!(st.mode, DaemonMode::Service);
            }
            other => panic!("expected Status, got {other:?}"),
        }
        match handle(&Request::Peers, &s) {
            Response::Peers(p) => {
                assert_eq!(p.len(), 2);
                assert_eq!(p[0].connection, ConnectionType::Tunnel);
                assert_eq!(p[1].connection, ConnectionType::Direct);
            }
            other => panic!("expected Peers, got {other:?}"),
        }
        match handle(&Request::Flows, &s) {
            Response::Flows(f) => {
                assert_eq!(f.len(), 1);
                assert_eq!(f[0].kind, FlowKind::Socks5);
                assert!(f[0].target.is_none());
            }
            other => panic!("expected Flows, got {other:?}"),
        }
    }

    #[test]
    fn handle_dispatches_consent_verbs() {
        let s = Mock;
        match handle(&Request::ConsentPending, &s) {
            Response::ConsentPending(v) => {
                assert_eq!(v.len(), 1);
                assert_eq!(v[0].session_id, "sess-1");
                assert_eq!(v[0].permissions, "view|control");
            }
            other => panic!("expected ConsentPending, got {other:?}"),
        }
        // The `allow` bit crosses the wire (Mock echoes it).
        match handle(
            &Request::ConsentDecide {
                session_id: "sess-1".into(),
                allow: true,
            },
            &s,
        ) {
            Response::ConsentDecided { ok } => assert!(ok),
            other => panic!("expected ConsentDecided, got {other:?}"),
        }
        match handle(
            &Request::ConsentDecide {
                session_id: "sess-1".into(),
                allow: false,
            },
            &s,
        ) {
            Response::ConsentDecided { ok } => assert!(!ok),
            other => panic!("expected ConsentDecided, got {other:?}"),
        }
        // Wire shape — locks the discriminators the tray/CLI depend on.
        assert_eq!(
            serde_json::to_string(&Request::ConsentDecide {
                session_id: "s".into(),
                allow: true,
            })
            .unwrap(),
            r#"{"t":"consent_decide","d":{"session_id":"s","allow":true}}"#
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"t":"consent_pending"}"#).unwrap(),
            Request::ConsentPending
        );
    }

    #[tokio::test]
    async fn create_and_kill_flow_verbs_dispatch_and_lock_wire_shape() {
        let s = Mock;
        // KillFlow is sync — through `handle`.
        assert!(matches!(
            handle(&Request::KillFlow { id: "f1".into() }, &s),
            Response::FlowKilled { ok: true }
        ));
        assert!(matches!(
            handle(&Request::KillFlow { id: "nope".into() }, &s),
            Response::FlowKilled { ok: false }
        ));
        // CreateForward / CreateSocks5 are async — awaited on the trait (the
        // `handle` sync arm returns the async-path Error, also asserted).
        match s.create_forward("aid", 5432, "db:5432", "auto", "").await {
            Response::FlowCreated { id } => assert_eq!(id, "aid:5432"),
            other => panic!("expected FlowCreated, got {other:?}"),
        }
        match s.create_socks5("aid", 1080, "quic").await {
            Response::FlowCreated { id } => assert_eq!(id, "socks-aid:1080"),
            other => panic!("expected FlowCreated, got {other:?}"),
        }
        assert!(matches!(
            handle(
                &Request::CreateForward {
                    node: "a".into(),
                    local: 1,
                    remote: "h:2".into(),
                    transport: String::new(),
                    start_transport: String::new()
                },
                &s
            ),
            Response::Error { .. }
        ));

        // Wire shape — locks the discriminators the CLI depends on. An empty
        // `start_transport` (FR-86 P2) is `skip`ped, so the wire is unchanged
        // for a client that doesn't use the lever.
        assert_eq!(
            serde_json::to_string(&Request::CreateForward {
                node: "aid".into(),
                local: 5432,
                remote: "db:5432".into(),
                transport: "auto".into(),
                start_transport: String::new(),
            })
            .unwrap(),
            r#"{"t":"create_forward","d":{"node":"aid","local":5432,"remote":"db:5432","transport":"auto"}}"#
        );
        // A non-empty `start_transport` DOES ride the wire (the test lever).
        assert_eq!(
            serde_json::to_string(&Request::CreateForward {
                node: "aid".into(),
                local: 5432,
                remote: "db:5432".into(),
                transport: "auto".into(),
                start_transport: "webrtc".into(),
            })
            .unwrap(),
            r#"{"t":"create_forward","d":{"node":"aid","local":5432,"remote":"db:5432","transport":"auto","start_transport":"webrtc"}}"#
        );
        // An old client's payload (no `start_transport`) still deserialises.
        assert_eq!(
            serde_json::from_str::<Request>(
                r#"{"t":"create_forward","d":{"node":"aid","local":5432,"remote":"db:5432","transport":"auto"}}"#
            )
            .unwrap(),
            Request::CreateForward {
                node: "aid".into(),
                local: 5432,
                remote: "db:5432".into(),
                transport: "auto".into(),
                start_transport: String::new(),
            }
        );
        assert_eq!(
            serde_json::to_string(&Request::KillFlow { id: "f1".into() }).unwrap(),
            r#"{"t":"kill_flow","d":{"id":"f1"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::FlowCreated { id: "f1".into() }).unwrap(),
            r#"{"t":"flow_created","d":{"id":"f1"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::FlowKilled { ok: true }).unwrap(),
            r#"{"t":"flow_killed","d":{"ok":true}}"#
        );
        // `transport` defaults when omitted (older CLI / minimal request).
        assert_eq!(
            serde_json::from_str::<Request>(
                r#"{"t":"create_socks5","d":{"node":"aid","local":1080}}"#
            )
            .unwrap(),
            Request::CreateSocks5 {
                node: "aid".into(),
                local: 1080,
                transport: String::new(),
            }
        );
    }

    #[test]
    fn request_wire_shape_is_stable() {
        assert_eq!(
            serde_json::to_string(&Request::Status).unwrap(),
            r#"{"t":"status"}"#
        );
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"t":"peers"}"#).unwrap(),
            Request::Peers
        );
    }

    /// #2089 — `available` is additive in both directions: an old daemon's
    /// row decodes to `None` (unknown, never "unavailable"), `None` is not
    /// sent, and `Some(false)` survives the trip.
    #[test]
    fn tier_why_available_wire_compat() {
        let old =
            r#"{"tier":"public","eligible":true,"base":330.0,"q":0.0,"penalty":0.0,"score":330.0}"#;
        let t: TierWhy = serde_json::from_str(old).unwrap();
        assert_eq!(t.available, None, "absent must read as unknown");
        assert!(
            !serde_json::to_string(&t).unwrap().contains("available"),
            "None is not sent"
        );
        let unavailable = TierWhy {
            available: Some(false),
            ..t
        };
        let wire = serde_json::to_string(&unavailable).unwrap();
        assert!(wire.contains(r#""available":false"#), "{wire}");
        let round: TierWhy = serde_json::from_str(&wire).unwrap();
        assert_eq!(round, unavailable);
    }

    /// F/A — `why` and `probes` are wire-compatible in BOTH directions, which
    /// is the property a mixed fleet actually depends on: an old daemon sends
    /// neither field (a current CLI must read that as "unknown", not as "no
    /// hold-down and a clean path"), and an old CLI must not choke on a
    /// current daemon that sends both.
    #[test]
    fn peer_info_why_and_probes_wire_compat() {
        // An old daemon's payload: both fields absent.
        let old = r#"{"node_id":"n1","name":"pc","online":true,"connection":"relay"}"#;
        let p: PeerInfo = serde_json::from_str(old).unwrap();
        assert!(
            p.why.is_none(),
            "absent must be UNKNOWN, not 'nothing wrong'"
        );
        assert!(p.probes.is_empty());

        let mut p2 = p.clone();
        p2.why = Some(PeerWhy {
            tiers: vec![TierWhy {
                tier: "lan".into(),
                eligible: false,
                blocked_by: Some("peer-relays-instead".into()),
                available: Some(true),
                base: 400.0,
                q: 0.0,
                penalty: 0.0,
                score: 400.0,
                fails: 0,
            }],
            relayed_instead_s: Some(174),
            relayed_instead_strikes: 3,
            forced_derp_s: None,
            probing: None,
        });
        p2.probes = vec![PathProbe {
            dst: "192.168.68.129:43881".into(),
            loss: Some(0.0),
            rtt_ms: Some(7.8),
            rtt_p95_ms: Some(98.0),
            rtt_max_ms: Some(169.0),
        }];
        let round: PeerInfo = serde_json::from_str(&serde_json::to_string(&p2).unwrap()).unwrap();
        assert_eq!(round, p2);

        // An OLD reader (no such fields) must still parse a current payload.
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct OldPeerInfo {
            node_id: String,
            name: String,
            online: bool,
        }
        let as_old: OldPeerInfo = serde_json::from_str(&serde_json::to_string(&p2).unwrap())
            .expect("a current payload must not choke an older reader");
        assert_eq!(as_old.node_id, "n1");

        // A zero strike count and an empty probe list stay OFF the wire, so a
        // healthy fleet's `peers --json` is unchanged by this feature.
        let mut quiet = p.clone();
        quiet.why = Some(PeerWhy {
            tiers: vec![],
            relayed_instead_s: None,
            relayed_instead_strikes: 0,
            forced_derp_s: None,
            probing: None,
        });
        let json = serde_json::to_string(&quiet).unwrap();
        assert!(!json.contains("relayed_instead_strikes"), "{json}");
        assert!(!json.contains("probes"), "{json}");
    }
    /// rc.276 — `PeerInfo.debug` is wire-compatible: absent (pre-rc.276
    /// daemon) ⇒ `None`; a populated snapshot round-trips.
    #[test]
    fn peer_info_debug_wire_compat() {
        let old = r#"{"node_id":"n1","name":"pc","online":true,"connection":"relay"}"#;
        let p: PeerInfo = serde_json::from_str(old).unwrap();
        assert!(p.debug.is_none());
        let mut p2 = p.clone();
        p2.debug = Some(PeerCarrierDebug {
            tier: "relay".into(),
            initiated: true,
            hs_done: false,
            local: Some("94.130.141.74:10850".into()),
            dst: Some("5.9.157.226:12728".into()),
            tx: 42,
            rx: 0,
            last_rx_age_s: 7,
            relay_kind: Some("turn".into()),
            rx_denied: 0,
            rx_denied_noroute: 0,
        });
        let s = serde_json::to_string(&p2).unwrap();
        assert!(s.contains(r#""tier":"relay""#) && s.contains(r#""tx":42"#));
        // P4 — a clean peer omits the counter entirely, so a healthy fleet's
        // `peers --json` is byte-identical to pre-P4.
        assert!(!s.contains("rx_denied"));
        let back: PeerInfo = serde_json::from_str(&s).unwrap();
        assert_eq!(back.debug, p2.debug);

        // …and a peer the ingress ACL refused surfaces the count, with the
        // NoRoute subset beside it (omitted when 0, absent-tolerant on read).
        let mut p3 = p2.clone();
        if let Some(d) = p3.debug.as_mut() {
            d.rx_denied = 17;
            d.rx_denied_noroute = 5;
        }
        let s3 = serde_json::to_string(&p3).unwrap();
        assert!(s3.contains(r#""rx_denied":17"#));
        assert!(s3.contains(r#""rx_denied_noroute":5"#));
        let back3: PeerInfo = serde_json::from_str(&s3).unwrap();
        let d3 = back3.debug.unwrap();
        assert_eq!(d3.rx_denied, 17);
        assert_eq!(d3.rx_denied_noroute, 5);
    }

    /// rc.275 — `PeerInfo.stalled` is wire-compatible in both directions: a
    /// pre-rc.275 daemon's JSON (no `stalled` key) deserialises to `false`,
    /// and a set flag round-trips.
    #[test]
    fn peer_info_stalled_wire_compat() {
        // Absent → default false (an old daemon talking to a new CLI).
        let old = r#"{"node_id":"n1","name":"pc","overlay_ip":null,"overlay_ip6":null,
                      "online":true,"connection":"relay","upgrading":false}"#;
        let p: PeerInfo = serde_json::from_str(old).unwrap();
        assert!(!p.stalled);
        // Set → survives a round-trip.
        let mut p2 = p.clone();
        p2.stalled = true;
        let s = serde_json::to_string(&p2).unwrap();
        assert!(s.contains(r#""stalled":true"#));
        assert!(serde_json::from_str::<PeerInfo>(&s).unwrap().stalled);
    }

    /// #4367 — `PeerInfo.control_down` is additive in both directions: an
    /// older daemon's payload (no key) reads as no mark, an unset mark stays
    /// off the wire, a set one round-trips with its time, a mark without a
    /// time is still a mark, and an older reader parses a payload carrying it.
    #[test]
    fn peer_info_control_down_wire_compat() {
        // Absent → None (an older daemon talking to a newer CLI).
        let old = r#"{"node_id":"n1","name":"pc","online":true,"connection":"direct"}"#;
        let p: PeerInfo = serde_json::from_str(old).unwrap();
        assert_eq!(p.control_down, None);
        // Unset → off the wire: a connected daemon's `peers --json` is unchanged.
        assert!(!serde_json::to_string(&p).unwrap().contains("control_down"));
        // Set → round-trips with its time.
        let mut kept = p.clone();
        kept.control_down = Some(ControlDown {
            since_ms: Some(1_764_000_000_000),
        });
        let s = serde_json::to_string(&kept).unwrap();
        assert!(
            s.contains(r#""control_down":{"since_ms":1764000000000}"#),
            "{s}"
        );
        assert_eq!(serde_json::from_str::<PeerInfo>(&s).unwrap(), kept);
        // A mark the daemon cannot time is still a mark.
        let bare: PeerInfo = serde_json::from_str(
            r#"{"node_id":"n1","name":"pc","online":true,"connection":"direct","control_down":{}}"#,
        )
        .unwrap();
        assert_eq!(bare.control_down, Some(ControlDown { since_ms: None }));
        // An OLDER reader (no such field) still parses the newer payload.
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct OldPeerInfo {
            node_id: String,
            name: String,
            online: bool,
        }
        let as_old: OldPeerInfo =
            serde_json::from_str(&s).expect("a newer payload must not choke an older reader");
        assert_eq!((as_old.node_id.as_str(), as_old.online), ("n1", true));
    }

    #[tokio::test]
    async fn set_device_name_wire_shape_and_default_unsupported() {
        // Wire lock: adjacently tagged, snake_case.
        assert_eq!(
            serde_json::to_string(&Request::SetDeviceName { name: "neo".into() }).unwrap(),
            r#"{"t":"set_device_name","d":{"name":"neo"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::DeviceNameSet { name: "neo".into() }).unwrap(),
            r#"{"t":"device_name_set","d":{"name":"neo"}}"#
        );
        // Trait default: unsupported — a node without a config writer (mocks,
        // non-daemon impls) answers with a clean Error, and the sync `handle`
        // path refuses it (async-only verb).
        let s = Mock;
        assert!(matches!(
            s.set_device_name("neo").await,
            Response::Error { .. }
        ));
        assert!(matches!(
            handle(&Request::SetDeviceName { name: "neo".into() }, &s),
            Response::Error { .. }
        ));
    }

    /// FR-84 D3 — the restart verb's wire shape, locked as JSON TEXT so the
    /// test also compiles against a daemon that predates the verb and is RED
    /// there: its serde answers `unknown variant`, which is the exact phrase
    /// a newer client turns into "this service predates Apply now" — so the
    /// phrase is pinned here too, on a spelling no build will ever accept.
    #[test]
    fn restart_daemon_verb_is_on_the_wire() {
        let req: Result<Request, _> =
            serde_json::from_str(r#"{"t":"restart_daemon","d":{"reason":"settings"}}"#);
        assert!(req.is_ok(), "restart_daemon must parse: {req:?}");
        let resp: Result<Response, _> = serde_json::from_str(
            r#"{"t":"daemon_restarting","d":{"supervisor":"scm","restart_by":"supervisor","exit_code":0}}"#,
        );
        assert!(resp.is_ok(), "daemon_restarting must parse: {resp:?}");
        let old = serde_json::from_str::<Request>(r#"{"t":"restart_daemon_v0"}"#)
            .unwrap_err()
            .to_string();
        assert!(old.contains("unknown variant"), "{old}");
    }

    /// FR-84 D3 — the rest of the wire: a bare request (no reason) parses,
    /// the answer carries the pid the caller waits out, an answer from a
    /// build before `pid` still parses, and a node that cannot restart says
    /// so on both dispatch paths.
    #[tokio::test]
    async fn restart_verbs_round_trip_and_default_refuses() {
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"t":"restart_daemon","d":{}}"#).unwrap(),
            Request::RestartDaemon {
                reason: String::new()
            }
        );
        let req = Request::RestartDaemon {
            reason: "settings: overlay_enabled".into(),
        };
        let wire = serde_json::to_string(&req).unwrap();
        assert_eq!(
            wire,
            r#"{"t":"restart_daemon","d":{"reason":"settings: overlay_enabled"}}"#
        );
        assert_eq!(serde_json::from_str::<Request>(&wire).unwrap(), req);

        let resp = Response::DaemonRestarting {
            supervisor: "systemd".into(),
            restart_by: "supervisor".into(),
            exit_code: 9,
            pid: 4242,
            started_at_ms: 1_700_000_000_000,
            restart_within_s: None,
        };
        let wire = serde_json::to_string(&resp).unwrap();
        // #1684 — `restart_within_s` is additive: absent (skipped) when `None`,
        // so the wire an older client parses is byte-identical.
        assert_eq!(
            wire,
            r#"{"t":"daemon_restarting","d":{"supervisor":"systemd","restart_by":"supervisor","exit_code":9,"pid":4242,"started_at_ms":1700000000000}}"#
        );
        assert_eq!(serde_json::from_str::<Response>(&wire).unwrap(), resp);
        // Present when known, and it round-trips. (Built explicitly — `..base`
        // record-update syntax is not allowed on an enum variant.)
        let with_hint = Response::DaemonRestarting {
            supervisor: "systemd".into(),
            restart_by: "supervisor".into(),
            exit_code: 9,
            pid: 4242,
            started_at_ms: 1_700_000_000_000,
            restart_within_s: Some(95),
        };
        let wire_hint = serde_json::to_string(&with_hint).unwrap();
        assert!(
            wire_hint.contains(r#""restart_within_s":95"#),
            "{wire_hint}"
        );
        assert_eq!(
            serde_json::from_str::<Response>(&wire_hint).unwrap(),
            with_hint
        );
        assert!(matches!(
            serde_json::from_str::<Response>(
                r#"{"t":"daemon_restarting","d":{"supervisor":"scm","restart_by":"supervisor","exit_code":0}}"#
            )
            .unwrap(),
            Response::DaemonRestarting {
                pid: 0,
                started_at_ms: 0,
                restart_within_s: None,
                ..
            }
        ));
        // `NodeStatus::{pid, started_at_ms}` are additive: absent from an
        // older daemon.
        let s = Mock.status();
        let old_wire = serde_json::to_string(&s).unwrap();
        assert!(!old_wire.contains("\"pid\"") && !old_wire.contains("started_at_ms"));
        let with_instance = NodeStatus {
            pid: Some(7),
            started_at_ms: Some(1_700_000_000_000),
            ..s
        };
        let back: NodeStatus =
            serde_json::from_str(&serde_json::to_string(&with_instance).unwrap()).unwrap();
        assert_eq!(
            DaemonInstance::of(&back),
            DaemonInstance::leaving(7, 1_700_000_000_000)
        );

        assert!(matches!(
            Mock.restart_daemon("x").await,
            Response::Error { .. }
        ));
        assert!(matches!(
            handle(&Request::RestartDaemon { reason: "x".into() }, &Mock),
            Response::Error { .. }
        ));
    }

    /// One classification for every client: accepted, refused (verbatim),
    /// and the exact reply an OLD daemon gives to a verb it cannot parse.
    #[test]
    fn restart_answer_classifies_accept_refuse_and_old_daemon() {
        assert_eq!(
            RestartAnswer::from_response(Response::DaemonRestarting {
                supervisor: "systemd".into(),
                restart_by: "supervisor".into(),
                exit_code: 9,
                pid: 11,
                started_at_ms: 22,
                restart_within_s: Some(95),
            }),
            RestartAnswer::Accepted {
                supervisor: "systemd".into(),
                restart_by: "supervisor".into(),
                exit_code: 9,
                leaving: DaemonInstance {
                    pid: Some(11),
                    started_at_ms: Some(22),
                },
                restart_within_s: Some(95),
            }
        );
        // A non-systemd (or older) daemon carries no bound; the caller keeps
        // its floor.
        assert_eq!(
            RestartAnswer::from_response(Response::DaemonRestarting {
                supervisor: "task".into(),
                restart_by: "caller".into(),
                exit_code: 9,
                pid: 11,
                started_at_ms: 22,
                restart_within_s: None,
            }),
            RestartAnswer::Accepted {
                supervisor: "task".into(),
                restart_by: "caller".into(),
                exit_code: 9,
                leaving: DaemonInstance {
                    pid: Some(11),
                    started_at_ms: Some(22),
                },
                restart_within_s: None,
            }
        );
        // The wait follows the bound, and never shortens below the floor.
        let floor = std::time::Duration::from_secs(60);
        assert_eq!(restart_wait(None, floor), floor);
        assert_eq!(restart_wait(Some(10), floor), floor); // 10+15 < 60
        assert_eq!(
            restart_wait(Some(95), floor),
            std::time::Duration::from_secs(95) + RESTART_WAIT_MARGIN
        );
        // …and never past the cap: a unit with TimeoutStopSec=1h must not turn
        // `roomler restart` into an hour-long hang.
        assert!(RESTART_WAIT_CAP > std::time::Duration::from_secs(95) + RESTART_WAIT_MARGIN);
        assert_eq!(restart_wait(Some(3600), floor), RESTART_WAIT_CAP);
        assert_eq!(restart_wait(Some(u64::MAX), floor), RESTART_WAIT_CAP);
        let refusal = "restarting from this device is turned off (local_restart_enabled = false)";
        assert_eq!(
            RestartAnswer::from_response(Response::Error {
                message: refusal.into()
            }),
            RestartAnswer::Refused(refusal.into())
        );
        // What `serve_connection_as` sends for a line it cannot parse — the
        // real serde error, not a hand-typed imitation of it.
        let e = serde_json::from_str::<Request>(r#"{"t":"restart_daemon_v0","d":{}}"#).unwrap_err();
        let old = format!("bad request: {e}");
        assert!(matches!(
            RestartAnswer::from_response(Response::Error { message: old }),
            RestartAnswer::Unsupported(_)
        ));
    }

    /// FR-84 D3 — the waiting caller: reachable is not "back" (the old
    /// process answers for a moment after it said yes), only another PROCESS
    /// is — and a relaunched daemon that got the old one's pid (Windows
    /// reuses a just-freed PID) is still another process; and only a caller
    /// that owns the relaunch ever starts anything, only when NOTHING answers,
    /// and only when a start is due.
    #[test]
    fn restart_wait_steps() {
        use RestartProbe::*;
        use RestartStep::*;
        let old = DaemonInstance::leaving(100, 1_000);
        // The old process, still answering: wait — whoever relaunches.
        for caller in [true, false] {
            assert_eq!(restart_step(Up(old), old, caller, true), Wait);
        }
        // A new pid: back.
        let new = DaemonInstance::leaving(101, 5_000);
        assert_eq!(restart_step(Up(new), old, true, true), Back(Some(101)));
        assert_eq!(restart_step(Up(new), old, false, false), Back(Some(101)));
        // The SAME pid, started later: the relaunched daemon, not the old
        // one — pid alone would wait here until the deadline.
        let reused = DaemonInstance::leaving(100, 5_000);
        assert_eq!(restart_step(Up(reused), old, true, true), Back(Some(100)));
        // A daemon that reports neither is not the one that accepted (that one
        // always reports both): back.
        let older_build = DaemonInstance {
            pid: None,
            started_at_ms: None,
        };
        assert_eq!(restart_step(Up(older_build), old, false, true), Back(None));
        // Nothing at all: the caller that owns the relaunch starts it — when
        // due — and a supervisor-owned relaunch is only ever waited for.
        assert_eq!(restart_step(Gone, old, true, true), StartThenWait);
        assert_eq!(restart_step(Gone, old, true, false), Wait);
        assert_eq!(restart_step(Gone, old, false, true), Wait);
        // Busy / mid-shutdown: the old process may still hold the task
        // instance, so a start now would be dropped — wait.
        assert_eq!(restart_step(Busy, old, true, true), Wait);
        // The cadence the caller re-asks at is bounded, never a hot loop.
        assert!(RESTART_START_EVERY >= RESTART_POLL * 2);
    }

    /// A stream whose reads come from a script and whose writes land in a
    /// buffer the state can inspect — so a test can ask what the client had
    /// been SENT at the moment something happened.
    struct Scripted {
        input: std::io::Cursor<Vec<u8>>,
        output: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl tokio::io::AsyncRead for Scripted {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let n = std::io::Read::read(&mut self.input, buf.initialize_unfilled())?;
            buf.advance(n);
            std::task::Poll::Ready(Ok(()))
        }
    }

    impl tokio::io::AsyncWrite for Scripted {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            data: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.output.lock().unwrap().extend_from_slice(data);
            std::task::Poll::Ready(Ok(data.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Accepts or refuses every restart, and records what the client had
    /// been sent each time the loop committed one.
    struct RestartMock {
        accept: bool,
        output: Arc<std::sync::Mutex<Vec<u8>>>,
        commits: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl LocalApiState for RestartMock {
        fn status(&self) -> NodeStatus {
            Mock.status()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Vec::new()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Vec::new()
        }
        async fn restart_daemon(&self, _reason: &str) -> Response {
            if self.accept {
                Response::DaemonRestarting {
                    supervisor: "scm".into(),
                    restart_by: "supervisor".into(),
                    exit_code: 0,
                    pid: 1,
                    started_at_ms: 2,
                    restart_within_s: None,
                }
            } else {
                Response::Error {
                    message: "refused".into(),
                }
            }
        }
        fn restart_commit(&self) {
            let sent = String::from_utf8_lossy(&self.output.lock().unwrap()).to_string();
            self.commits.lock().unwrap().push(sent);
        }
    }

    /// FR-84 D3 — the shutdown may start only once the client has its
    /// answer: `restart_commit` runs after the `daemon_restarting` line is
    /// written, exactly once, and never for a refusal or any other verb.
    #[tokio::test]
    async fn restart_commit_runs_only_after_the_answer_is_written() {
        for accept in [true, false] {
            let output = Arc::new(std::sync::Mutex::new(Vec::new()));
            let state = RestartMock {
                accept,
                output: output.clone(),
                commits: std::sync::Mutex::new(Vec::new()),
            };
            let script =
                b"{\"t\":\"status\"}\n{\"t\":\"restart_daemon\",\"d\":{\"reason\":\"x\"}}\n";
            let stream = Scripted {
                input: std::io::Cursor::new(script.to_vec()),
                output: output.clone(),
            };
            serve_connection_as(stream, &state, ClientPeer::UNKNOWN)
                .await
                .unwrap();
            let commits = state.commits.lock().unwrap().clone();
            if accept {
                assert_eq!(commits.len(), 1, "exactly one commit: {commits:?}");
                assert!(
                    commits[0].contains(r#""t":"daemon_restarting""#),
                    "the answer must already be on the wire when the shutdown starts: {:?}",
                    commits[0]
                );
            } else {
                assert!(commits.is_empty(), "a refusal never starts a shutdown");
            }
        }
    }

    #[tokio::test]
    async fn config_verbs_wire_shape_and_default_unsupported() {
        // Wire lock: adjacently tagged, snake_case; unset `value` is
        // omitted on the wire (both directions), a set value is a plain
        // string.
        assert_eq!(
            serde_json::to_string(&Request::ConfigGet).unwrap(),
            r#"{"t":"config_get"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::ConfigSet {
                key: "overlay_quic".into(),
                value: Some("true".into()),
            })
            .unwrap(),
            r#"{"t":"config_set","d":{"key":"overlay_quic","value":"true"}}"#
        );
        // Clearing a key: `value` may be omitted entirely by old/terse
        // clients — serde(default) maps that to None.
        assert_eq!(
            serde_json::from_str::<Request>(r#"{"t":"config_set","d":{"key":"overlay_quic"}}"#)
                .unwrap(),
            Request::ConfigSet {
                key: "overlay_quic".into(),
                value: None,
            }
        );
        let entry = ConfigEntry {
            key: "overlay_quic".into(),
            value: None,
            kind: "tribool".into(),
            restart_required: true,
            description: "d".into(),
            group: String::new(),
            group_label: String::new(),
            tier: String::new(),
            default: None,
            read_only: None,
        };
        // The pre-D2 shape: the four FR-84 D2 fields are omitted while
        // empty, so an entry a D2 daemon has not classified is byte-for-byte
        // what it always was.
        assert_eq!(
            serde_json::to_string(&Response::ConfigUpdated {
                entry: entry.clone()
            })
            .unwrap(),
            r#"{"t":"config_updated","d":{"entry":{"key":"overlay_quic","kind":"tribool","restart_required":true,"description":"d"}}}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::ConfigEntries(vec![])).unwrap(),
            r#"{"t":"config_entries","d":[]}"#
        );
        // Trait defaults: unsupported on non-daemon impls; the sync
        // `handle` path refuses both (async-only verbs).
        let s = Mock;
        assert!(matches!(s.config_entries().await, Response::Error { .. }));
        assert!(matches!(
            s.config_set("overlay_quic", None).await,
            Response::Error { .. }
        ));
        assert!(matches!(
            handle(&Request::ConfigGet, &s),
            Response::Error { .. }
        ));
    }

    /// FR-84 D2 — the Settings metadata on a `ConfigEntry` is ADDITIVE in
    /// both directions: an entry a pre-D2 daemon sends (no `group`,
    /// `group_label`, `tier`, `default`) still parses, with the fields empty
    /// — which is exactly the cue the desktop uses to fall back to the flat
    /// list — and a classified entry round-trips with every field intact.
    #[test]
    fn config_entry_settings_metadata_is_additive() {
        // An OLD daemon's entry, exactly as it was serialised before D2.
        let old: ConfigEntry = serde_json::from_str(
            r#"{"key":"overlay_quic","kind":"tribool","restart_required":true,"description":"d"}"#,
        )
        .unwrap();
        assert_eq!(old.group, "");
        assert_eq!(old.group_label, "");
        assert_eq!(old.tier, "");
        assert_eq!(old.default, None);
        assert!(old.restart_required);

        // A NEW daemon's entry: every field survives a round-trip, and the
        // wire spellings of the metadata are plain strings a client can
        // switch on without a table of its own.
        let full = ConfigEntry {
            key: "exec_enabled".into(),
            value: Some("false".into()),
            kind: "bool".into(),
            restart_required: false,
            description: "d".into(),
            group: "access".into(),
            group_label: "Access & consent".into(),
            tier: "essential".into(),
            default: Some("false".into()),
            read_only: None,
        };
        let json = serde_json::to_string(&full).unwrap();
        assert_eq!(
            json,
            r#"{"key":"exec_enabled","value":"false","kind":"bool","restart_required":false,"description":"d","group":"access","group_label":"Access & consent","tier":"essential","default":"false"}"#
        );
        let back: ConfigEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back, full);
        // #2871 — `read_only` is additive: absent while unset (the line above
        // is byte-for-byte the pre-#2871 shape), carried when the person
        // socket marks a key, and tolerated by a reader that predates it.
        let marked = ConfigEntry {
            read_only: Some(READ_ONLY_ROOT_ONLY.into()),
            ..full.clone()
        };
        let json = serde_json::to_string(&marked).unwrap();
        assert!(json.ends_with(r#","read_only":"root_only"}"#), "{json}");
        assert_eq!(serde_json::from_str::<ConfigEntry>(&json).unwrap(), marked);

        // A classified key whose built-in default is UNSET (a tribool) omits
        // `default` rather than sending `null`, so "unset by default" and
        // "an old daemon" look the same on that one field — `group` is the
        // discriminator, never `default`.
        let unset = ConfigEntry {
            default: None,
            group: "network_carriers".into(),
            ..full.clone()
        };
        let json = serde_json::to_string(&unset).unwrap();
        assert!(!json.contains("\"default\""), "{json}");
        assert!(json.contains("\"group\":\"network_carriers\""), "{json}");
    }

    /// FR-84 D4 — the encoder-caps verb: wire shape locked (the desktop and
    /// `roomler` depend on the discriminators), every summary field
    /// additive (absent when default, so an old reader sees nothing new and
    /// a new reader of an old daemon fills in defaults), and the trait
    /// default is a clean Error — a mock is not an encoder host.
    #[tokio::test]
    async fn encoder_caps_wire_shape_round_trip_and_default_unsupported() {
        assert_eq!(
            serde_json::to_string(&Request::EncoderCaps).unwrap(),
            r#"{"t":"encoder_caps"}"#
        );
        // A `not_probed` answer is exactly one field: nothing else is known
        // yet, and nothing else is sent.
        let pending = EncoderCapsSummary {
            state: "not_probed".into(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&Response::EncoderCaps(pending.clone())).unwrap(),
            r#"{"t":"encoder_caps","d":{"state":"not_probed"}}"#
        );
        let full = EncoderCapsSummary {
            state: "ready".into(),
            cells: vec![
                EncoderCell {
                    codec: "hevc".into(),
                    backend: "nvenc".into(),
                    chroma: vec!["yuv420".into(), "yuv444".into()],
                    hardware: true,
                },
                EncoderCell {
                    codec: "h264".into(),
                    backend: "openh264".into(),
                    chroma: vec!["yuv420".into()],
                    hardware: false,
                },
            ],
            hw_encoders: vec!["ffmpeg-hevc_nvenc".into(), "openh264-sw".into()],
            codecs: vec!["h264".into(), "h265".into()],
            probe_ms: Some(812),
            probe_cached: true,
            denied: vec!["hevc_qsv:yuv444".into()],
            encoder_preference: Some("auto".into()),
        };
        let s = serde_json::to_string(&Response::EncoderCaps(full.clone())).unwrap();
        assert!(s.starts_with(r#"{"t":"encoder_caps","d":{"state":"ready","cells":[{"codec":"hevc","backend":"nvenc","chroma":["yuv420","yuv444"],"hardware":true},{"codec":"h264","backend":"openh264","chroma":["yuv420"]}]"#), "{s}");
        assert!(s.contains(r#""probe_ms":812,"probe_cached":true,"denied":["hevc_qsv:yuv444"],"encoder_preference":"auto"}"#), "{s}");
        // A software cell omits `hardware` (false is the default).
        assert!(!s.contains(r#""hardware":false"#), "{s}");
        match serde_json::from_str::<Response>(&s).unwrap() {
            Response::EncoderCaps(back) => assert_eq!(back, full),
            other => panic!("unexpected: {other:?}"),
        }
        // A newer daemon's extra field is ignored; a missing one defaults.
        let newer: EncoderCapsSummary =
            serde_json::from_str(r#"{"state":"ready","future":1}"#).unwrap();
        assert_eq!(newer.state, "ready");
        assert!(newer.cells.is_empty() && !newer.probe_cached);

        // Trait default: a mock reports no encoder caps — the sync dispatch
        // turns that into a clean Error rather than an empty matrix that
        // would read as "this host has no encoders".
        let s = Mock;
        assert!(s.encoder_caps().is_none());
        assert!(matches!(
            handle(&Request::EncoderCaps, &s),
            Response::Error { .. }
        ));
    }

    /// FR-84 D4 — `NodeStatus.files_dir` is additive: absent when the
    /// daemon has none to report, and an old status line without it still
    /// parses.
    #[test]
    fn node_status_files_dir_is_additive() {
        let mut st = Mock.status();
        let without = serde_json::to_string(&st).unwrap();
        assert!(!without.contains("files_dir"));
        st.files_dir = Some(r"C:\Users\alice\Downloads".into());
        let with = serde_json::to_string(&st).unwrap();
        assert!(
            with.contains(r#""files_dir":"C:\\Users\\alice\\Downloads""#),
            "{with}"
        );
        let back: NodeStatus = serde_json::from_str(&without).unwrap();
        assert_eq!(back.files_dir, None);
    }

    /// #3164 — `NodeStatus.macos_grants` is additive both ways: an older
    /// daemon's status (and every non-Mac one) parses to `None`, the field is
    /// left out when there is nothing to say, and a Mac's per-user half's two
    /// grants round-trip as written.
    #[test]
    fn node_status_macos_grants_is_additive() {
        let mut st = Mock.status();
        let without = serde_json::to_string(&st).unwrap();
        assert!(!without.contains("macos_grants"), "{without}");
        assert_eq!(
            serde_json::from_str::<NodeStatus>(&without)
                .unwrap()
                .macos_grants,
            None
        );
        st.macos_grants = Some(MacosGrants {
            screen_recording: false,
            accessibility: true,
        });
        let with = serde_json::to_string(&st).unwrap();
        assert!(
            with.contains(r#""macos_grants":{"screen_recording":false,"accessibility":true}"#),
            "{with}"
        );
        let back: NodeStatus = serde_json::from_str(&with).unwrap();
        assert_eq!(back.macos_grants, st.macos_grants);
    }

    /// FR-67 P3 — `NodeStatus.last_install` is additive, and the three states
    /// it must keep apart survive the wire: no key (a daemon that predates it)
    /// parses to `None`; `Absent` and `InProgress` are two different words
    /// that round-trip as themselves.
    #[test]
    fn node_status_last_install_is_additive_and_keeps_absent_from_in_progress() {
        let mut st = Mock.status();
        let without = serde_json::to_string(&st).unwrap();
        assert!(!without.contains("last_install"), "{without}");
        let back: NodeStatus = serde_json::from_str(&without).unwrap();
        assert_eq!(back.last_install, None, "no key = a daemon that cannot say");

        let absent = LastInstallStatus {
            status: LastInstallStatus::ABSENT.into(),
            expected_version: None,
            new_binary_version: None,
            started_unix: None,
            finished_unix: None,
            installer_exit_code: None,
            note: None,
            path: Some("/root/.local/share/roomler/logs/last-install.json".into()),
            daemon: None,
        };
        st.last_install = Some(absent.clone());
        let with = serde_json::to_string(&st).unwrap();
        assert!(
            with.contains(r#""last_install":{"status":"Absent""#),
            "{with}"
        );
        let back: NodeStatus = serde_json::from_str(&with).unwrap();
        assert_eq!(back.last_install.as_ref(), Some(&absent));
        assert!(!absent.in_progress());
        assert!(
            !absent.never_reported(u64::MAX),
            "absent is not a record that never reported"
        );

        let frozen = LastInstallStatus {
            status: LastInstallStatus::IN_PROGRESS.into(),
            expected_version: Some("agent-v0.4.16".into()),
            started_unix: Some(1_756_475_398),
            ..absent.clone()
        };
        let back: LastInstallStatus =
            serde_json::from_str(&serde_json::to_string(&frozen).unwrap()).unwrap();
        assert_eq!(back, frozen);
        assert_ne!(back.status, absent.status, "the two words never collapse");
    }

    /// FR-150 P1b — `daemon` is additive: a record without it parses and
    /// writes no key, and one with it round-trips, its rungs in order.
    #[test]
    fn last_install_daemon_is_additive_and_round_trips() {
        let old = r#"{"status":"SucceededVerified","expected_version":"agent-v0.4.228"}"#;
        let back: LastInstallStatus = serde_json::from_str(old).unwrap();
        assert_eq!(back.daemon, None);
        assert!(!serde_json::to_string(&back).unwrap().contains("daemon"));

        let with = LastInstallStatus {
            daemon: Some(InstallDaemon {
                running: true,
                how: Some(InstallDaemon::STARTED_THROUGH_THE_TASK.into()),
                rungs: vec![
                    "not up 120 s after the install".into(),
                    "service start: asked".into(),
                ],
            }),
            ..back
        };
        let json = serde_json::to_string(&with).unwrap();
        assert!(
            json.contains(
                r#""daemon":{"running":true,"how":"started through the task","rungs":["not up"#
            ),
            "{json}"
        );
        let again: LastInstallStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(again, with);

        let came_back_by_itself: InstallDaemon =
            serde_json::from_str(r#"{"running":true}"#).unwrap();
        assert_eq!(came_back_by_itself.how, None);
        assert!(came_back_by_itself.rungs.is_empty());
    }

    /// FR-67 P3 — `InProgress` is a verdict still being written only while
    /// the watcher can still be alive; past its whole budget it is an install
    /// that never reported, and a record with no start time cannot be fresh.
    #[test]
    fn last_install_in_progress_is_never_reported_only_once_stale() {
        let started = 1_792_967_937u64;
        let mut li = LastInstallStatus {
            status: LastInstallStatus::IN_PROGRESS.into(),
            expected_version: Some("agent-v0.4.172".into()),
            new_binary_version: None,
            started_unix: Some(started),
            finished_unix: None,
            installer_exit_code: None,
            note: None,
            path: None,
            daemon: None,
        };
        assert!(li.in_progress());
        assert!(
            !li.never_reported(started + 17),
            "17 s in, the Windows watcher is still waiting on msiexec"
        );
        assert!(
            !li.never_reported(started + LastInstallStatus::STALE_AFTER_SECS - 1),
            "inside the budget it is still a watcher at work"
        );
        assert!(li.never_reported(started + LastInstallStatus::STALE_AFTER_SECS));
        assert!(li.never_reported(started + 86_400 * 7));
        li.started_unix = None;
        assert!(
            li.never_reported(started),
            "no start time = no claim to freshness"
        );
        li.status = LastInstallStatus::SUCCEEDED_VERIFIED.into();
        assert!(
            !li.never_reported(u64::MAX),
            "a verdict is never 'never reported'"
        );
        assert!(li.is_verified_success());
    }

    #[tokio::test]
    async fn route_verbs_dispatch_and_lock_wire_shape() {
        let s = Mock;
        // RouteList is sync — through `handle`; the Mock has no reconciler,
        // so the default-impl empty list comes back.
        assert!(matches!(
            handle(&Request::RouteList, &s),
            Response::Routes(ref v) if v.is_empty()
        ));
        // The mutating Route* verbs are async-path only; the sync arm errors.
        assert!(matches!(
            handle(&Request::RouteRemove { id: "r".into() }, &s),
            Response::Error { .. }
        ));
        // Default trait impls report unsupported.
        assert!(matches!(s.route_remove("r").await, Response::Error { .. }));

        // Wire shape — locks the discriminators the CLI + desktop depend on.
        let route = RouteDescriptor {
            id: "pg-buildhost".into(),
            kind: FlowKind::Forward,
            node: "aabbcc".into(),
            local: 15432,
            remote: Some("db:5432".into()),
            transport: "auto".into(),
            enabled: true,
            org: None,
        };
        assert_eq!(
            serde_json::to_string(&Request::RouteAdd {
                route: route.clone()
            })
            .unwrap(),
            r#"{"t":"route_add","d":{"route":{"id":"pg-buildhost","kind":"forward","node":"aabbcc","local":15432,"remote":"db:5432","transport":"auto","enabled":true}}}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::RouteSetEnabled {
                id: "pg-buildhost".into(),
                enabled: false,
            })
            .unwrap(),
            r#"{"t":"route_set_enabled","d":{"id":"pg-buildhost","enabled":false}}"#
        );
        // FR-84 D1 — the atomic replace, keyed by the descriptor's own id.
        assert_eq!(
            serde_json::to_string(&Request::RouteUpdate {
                route: route.clone()
            })
            .unwrap(),
            r#"{"t":"route_update","d":{"route":{"id":"pg-buildhost","kind":"forward","node":"aabbcc","local":15432,"remote":"db:5432","transport":"auto","enabled":true}}}"#
        );
        assert_eq!(
            serde_json::to_string(&Response::RouteReplaced {
                route: route.clone()
            })
            .unwrap(),
            r#"{"t":"route_replaced","d":{"route":{"id":"pg-buildhost","kind":"forward","node":"aabbcc","local":15432,"remote":"db:5432","transport":"auto","enabled":true}}}"#
        );
        assert!(matches!(
            handle(
                &Request::RouteUpdate {
                    route: route.clone()
                },
                &s
            ),
            Response::Error { .. }
        ));
        assert!(matches!(
            s.route_update(route.clone()).await,
            Response::Error { .. }
        ));
        // A daemon older than the verb answers the request line with a
        // bad-request error — the reply a client must render as "this
        // service predates route editing", never as an empty page.
        let old_daemon: Response = serde_json::from_str(
            r#"{"t":"error","d":{"message":"bad request: unknown variant `route_update`"}}"#,
        )
        .unwrap();
        assert!(
            matches!(old_daemon, Response::Error { ref message } if message.contains("unknown variant"))
        );
        assert_eq!(
            serde_json::to_string(&Response::RouteAdded {
                route: route.clone()
            })
            .unwrap(),
            r#"{"t":"route_added","d":{"route":{"id":"pg-buildhost","kind":"forward","node":"aabbcc","local":15432,"remote":"db:5432","transport":"auto","enabled":true}}}"#
        );
        let info = RouteInfo {
            route,
            state: RouteState::Backoff {
                next_retry_secs: 30,
                last_error: "bind: in use".into(),
                flow_id: None,
                attempts: 0,
            },
        };
        let s = serde_json::to_string(&Response::Routes(vec![info.clone()])).unwrap();
        assert!(
            s.contains(
                r#""state":{"state":"backoff","next_retry_secs":30,"last_error":"bind: in use"}"#
            ),
            "the pre-#1685 backoff shape is byte-identical: {s}"
        );
        assert_eq!(
            serde_json::from_str::<Response>(&s).unwrap(),
            Response::Routes(vec![info])
        );
        // A minimal hand-written config-style descriptor: id/remote/transport
        // omitted, enabled defaults TRUE (a bare [[tunnel_routes]] entry is
        // live), socks5 needs no remote.
        assert_eq!(
            serde_json::from_str::<RouteDescriptor>(
                r#"{"kind":"socks5","node":"aabbcc","local":1080}"#
            )
            .unwrap(),
            RouteDescriptor {
                id: String::new(),
                kind: FlowKind::Socks5,
                node: "aabbcc".into(),
                local: 1080,
                remote: None,
                transport: String::new(),
                enabled: true,
                org: None,
            }
        );
        // Terminal-state wire shape (the pane's re-enable affordance keys on
        // "failed").
        assert_eq!(
            serde_json::to_string(&RouteState::Failed {
                reason: "revoked".into()
            })
            .unwrap(),
            r#"{"state":"failed","reason":"revoked"}"#
        );
    }

    /// #1685 — the route-state wire is ADDITIVE in both directions. The tag
    /// set is unchanged and the new fields are skipped when empty, so a
    /// reader that predates them (the pre-#1685 enum, reproduced here as a
    /// pre-#1685 companion / CLI would compile it) parses everything a new
    /// daemon emits and renders a dialing or retrying route as `pending` /
    /// `backoff … <error>` — true, never a false `active`. A reader from this
    /// version on maps a tag it does not know to `Unknown` instead of failing
    /// the whole `RouteList` reply.
    #[test]
    fn route_state_wire_is_additive_and_an_older_reader_still_parses_it() {
        /// `RouteState` exactly as shipped before #1685.
        #[derive(Deserialize, Debug, PartialEq)]
        #[serde(tag = "state", rename_all = "snake_case")]
        enum OldRouteState {
            Disabled,
            Pending,
            Active {
                flow_id: String,
            },
            Backoff {
                next_retry_secs: u64,
                last_error: String,
            },
            Failed {
                reason: String,
            },
        }

        // Byte-identical to the old wire when the new fields are empty.
        assert_eq!(
            serde_json::to_string(&RouteState::Pending { flow_id: None }).unwrap(),
            r#"{"state":"pending"}"#
        );
        // The new daemon's "connecting" and "retrying" shapes…
        let connecting = RouteState::Pending {
            flow_id: Some("fl-2".into()),
        };
        let retrying = RouteState::Backoff {
            next_retry_secs: 4,
            last_error: "server error during tunnel.open: agent_unavailable: agent is offline"
                .into(),
            flow_id: Some("fl-2".into()),
            attempts: 3,
        };
        let connecting_json = serde_json::to_string(&connecting).unwrap();
        let retrying_json = serde_json::to_string(&retrying).unwrap();
        assert_eq!(connecting_json, r#"{"state":"pending","flow_id":"fl-2"}"#);
        assert_eq!(
            retrying_json,
            r#"{"state":"backoff","next_retry_secs":4,"last_error":"server error during tunnel.open: agent_unavailable: agent is offline","flow_id":"fl-2","attempts":3}"#
        );
        // …round-trip on this version…
        assert_eq!(
            serde_json::from_str::<RouteState>(&connecting_json).unwrap(),
            connecting
        );
        assert_eq!(
            serde_json::from_str::<RouteState>(&retrying_json).unwrap(),
            retrying
        );
        // …and an OLDER reader parses them too, as true (if less specific)
        // statements — never `active`.
        assert_eq!(
            serde_json::from_str::<OldRouteState>(&connecting_json).unwrap(),
            OldRouteState::Pending
        );
        assert_eq!(
            serde_json::from_str::<OldRouteState>(&retrying_json).unwrap(),
            OldRouteState::Backoff {
                next_retry_secs: 4,
                last_error: "server error during tunnel.open: agent_unavailable: agent is offline"
                    .into(),
            }
        );
        // An OLDER daemon's rows parse on this version with the new fields
        // at their defaults.
        assert_eq!(
            serde_json::from_str::<RouteState>(r#"{"state":"pending"}"#).unwrap(),
            RouteState::Pending { flow_id: None }
        );
        assert_eq!(
            serde_json::from_str::<RouteState>(
                r#"{"state":"backoff","next_retry_secs":30,"last_error":"bind: in use"}"#
            )
            .unwrap(),
            RouteState::Backoff {
                next_retry_secs: 30,
                last_error: "bind: in use".into(),
                flow_id: None,
                attempts: 0,
            }
        );
        assert_eq!(
            RouteState::Active {
                flow_id: "fl-1".into()
            }
            .flow_id(),
            Some("fl-1")
        );
        assert_eq!(retrying.flow_id(), Some("fl-2"));
        assert_eq!(RouteState::Disabled.flow_id(), None);

        // A tag from a daemon NEWER than this reader: the row survives as
        // `Unknown`, and so does the rest of the reply.
        let newer: Response = serde_json::from_str(
            r#"{"t":"routes","d":[
                {"route":{"id":"a","kind":"socks5","node":"aabbcc","local":1081},"state":{"state":"draining","flow_id":"fl-9","reason":"x"}},
                {"route":{"id":"b","kind":"socks5","node":"aabbcc","local":1082},"state":{"state":"active","flow_id":"fl-3"}}
            ]}"#,
        )
        .unwrap();
        match newer {
            Response::Routes(rows) => {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].state, RouteState::Unknown);
                assert_eq!(rows[0].state.flow_id(), None);
                assert_eq!(
                    rows[1].state,
                    RouteState::Active {
                        flow_id: "fl-3".into()
                    }
                );
            }
            other => panic!("expected routes: {other:?}"),
        }
        // …whereas the OLD reader could not: a new tag failed its whole reply.
        // (That is why #1685 kept the tag set and added fields instead.)
        assert!(
            serde_json::from_str::<OldRouteState>(r#"{"state":"connecting","flow_id":"fl-2"}"#)
                .is_err()
        );
    }

    #[test]
    fn org_status_wire_shape_and_omissions() {
        // Multi-org P1 — lock the OrgStatus row shape + the NodeStatus.orgs
        // omission rules (single-org daemons stay byte-identical on the wire;
        // zero counters and absent errors are skipped).
        let row = OrgStatus {
            label: "acme".into(),
            server_url: "https://acme.invalid".into(),
            tenant_id: Some("aabbccddeeff001122334455".into()),
            agent_id: Some("554433221100ffeeddccbbaa".into()),
            primary: false,
            enabled: true,
            connected: false,
            terminal_error: None,
            updates_ignored: 0,
            overlay_mode: String::new(),
            token_expires_at: None,
            credentials: None,
        };
        assert_eq!(
            serde_json::to_string(&row).unwrap(),
            r#"{"label":"acme","server_url":"https://acme.invalid","tenant_id":"aabbccddeeff001122334455","agent_id":"554433221100ffeeddccbbaa","primary":false,"enabled":true,"connected":false}"#
        );
        // Old-daemon JSON (no orgs field) parses to an empty list; a
        // populated one round-trips.
        let old = r#"{"node_id":"n","name":"h","version":"v","mode":"service","connected":true}"#;
        let st: NodeStatus = serde_json::from_str(old).unwrap();
        assert!(st.orgs.is_empty());
        let mut with = st.clone();
        with.orgs = vec![OrgStatus {
            terminal_error: Some("server goodbye".into()),
            updates_ignored: 2,
            ..row
        }];
        let s = serde_json::to_string(&with).unwrap();
        assert!(
            s.contains(r#""terminal_error":"server goodbye""#),
            "got {s}"
        );
        assert!(s.contains(r#""updates_ignored":2"#), "got {s}");
        assert_eq!(serde_json::from_str::<NodeStatus>(&s).unwrap(), with);
        // Empty orgs is omitted entirely (old-CLI-identical wire).
        assert!(!serde_json::to_string(&st).unwrap().contains("orgs"));
    }

    /// FR-155 P3-2 (M15) — `OrgStatus.credentials` round-trips each word a
    /// daemon sends; an older daemon's row, with no such key, reads as "not
    /// reported", and "not reported" is never written.
    #[test]
    fn status_carries_each_enrollments_credentials_state() {
        let row = OrgStatus {
            label: "contoso".into(),
            server_url: "https://contoso.invalid".into(),
            tenant_id: None,
            agent_id: None,
            primary: false,
            enabled: true,
            connected: true,
            terminal_error: None,
            updates_ignored: 0,
            overlay_mode: "off".into(),
            token_expires_at: None,
            credentials: None,
        };
        let text = serde_json::to_string(&row).unwrap();
        assert!(!text.contains("credentials"), "never written: {text}");
        let older = serde_json::from_str::<OrgStatus>(&text).unwrap();
        assert_eq!(older.credentials, None, "an older daemon's row");
        assert_eq!(older, row);
        for (state, word) in [
            (Credentials::Current, "current"),
            (Credentials::RekeyPending, "rekey_pending"),
            (Credentials::RekeyRefused, "rekey_refused"),
        ] {
            let with = OrgStatus {
                credentials: Some(state),
                ..row.clone()
            };
            let text = serde_json::to_string(&with).unwrap();
            assert!(
                text.contains(&format!(r#""credentials":"{word}""#)),
                "{text}"
            );
            assert_eq!(serde_json::from_str::<OrgStatus>(&text).unwrap(), with);
        }
    }

    /// FR-155 P3-2 — a `credentials` word a newer daemon sends, which this
    /// reader does not know, reads as `Unknown`, and the rest of its row
    /// still parses.
    #[test]
    fn a_credentials_word_this_release_does_not_know_reads_as_unknown() {
        let newer = r#"{"label":"contoso","server_url":"https://contoso.invalid","primary":false,"enabled":true,"connected":true,"credentials":"rekey_later"}"#;
        let row: OrgStatus = serde_json::from_str(newer).unwrap();
        assert_eq!(row.credentials, Some(Credentials::Unknown));
        assert_eq!(row.label, "contoso");
        assert!(row.connected);
    }

    /// `privileged` is additive both ways, and independent of `mode`. An older
    /// daemon sends no such key, which parses as `None`: a new CLI then names
    /// no account rather than guessing one. `None` is never written. Both
    /// values round-trip with `mode` untouched, because a per-user daemon is
    /// still a `Service` node.
    /// #3387 — `waiting_for_machine_enrollment` is additive: absent from an
    /// older daemon and from one that is not waiting (its JSON is unchanged),
    /// and round-tripped when a machine-wide service runs the person's own
    /// enrollment as the person.
    #[test]
    fn waiting_for_machine_enrollment_is_additive() {
        let old = r#"{"node_id":"n","name":"h","version":"v","mode":"service","connected":true}"#;
        let st: NodeStatus = serde_json::from_str(old).unwrap();
        assert!(!st.waiting_for_machine_enrollment);
        assert!(
            !serde_json::to_string(&st)
                .unwrap()
                .contains("waiting_for_machine_enrollment")
        );
        let waiting = NodeStatus {
            privileged: Some(false),
            waiting_for_machine_enrollment: true,
            ..st
        };
        let wire = serde_json::to_string(&waiting).unwrap();
        assert!(
            wire.contains(r#""waiting_for_machine_enrollment":true"#),
            "{wire}"
        );
        let back: NodeStatus = serde_json::from_str(&wire).unwrap();
        assert!(back.waiting_for_machine_enrollment);
    }

    /// #3781 — `companion_too_old` is additive both ways: absent from an older
    /// daemon and from one whose tray connects (its JSON is unchanged), a tray
    /// of unknown version round-trips with no `installed`, and a status that
    /// carries the field still parses for a reader that predates it.
    #[test]
    fn companion_too_old_is_additive_both_ways() {
        let old = r#"{"node_id":"n","name":"h","version":"v","mode":"service","connected":true}"#;
        let st: NodeStatus = serde_json::from_str(old).unwrap();
        assert_eq!(st.companion_too_old, None);
        let fine = serde_json::to_string(&st).unwrap();
        assert!(!fine.contains("companion_too_old"), "{fine}");

        let too_old = NodeStatus {
            companion_too_old: Some(CompanionTooOld {
                installed: Some("0.4.212".into()),
                minimum: "0.4.216".into(),
                by_service: true,
                retry_off: false,
            }),
            ..st.clone()
        };
        let wire = serde_json::to_string(&too_old).unwrap();
        assert!(
            wire.contains(
                r#""companion_too_old":{"installed":"0.4.212","minimum":"0.4.216","by_service":true}"#
            ),
            "{wire}"
        );
        let back: NodeStatus = serde_json::from_str(&wire).unwrap();
        assert_eq!(back.companion_too_old, too_old.companion_too_old);

        let unknown = CompanionTooOld {
            installed: None,
            minimum: "0.4.216".into(),
            by_service: false,
            retry_off: false,
        };
        let json = serde_json::to_string(&unknown).unwrap();
        assert_eq!(json, r#"{"minimum":"0.4.216"}"#);
        assert_eq!(
            serde_json::from_str::<CompanionTooOld>(&json).unwrap(),
            unknown
        );

        /// `NodeStatus` as a CLI from before the field reads it.
        #[derive(Deserialize)]
        struct OlderReader {
            name: String,
            connected: bool,
        }
        let older: OlderReader = serde_json::from_str(&wire).unwrap();
        assert_eq!((older.name.as_str(), older.connected), ("h", true));
    }

    /// FR-157 P1 (D5) — the worker's `state` and `reason` are additive both
    /// ways. A daemon older than P1 sends neither, and a new CLI reads `None`
    /// for each; a daemon that cannot say leaves both keys out, so its status
    /// is what such a daemon sends; and a CLI from before P1 parses a status
    /// that carries them, with FR-43's three fields as they were.
    #[test]
    fn gui_worker_state_and_reason_are_additive_both_ways() {
        // As 0.4.239's root daemon sends it on a healthy two-row Mac.
        let before = r#"{"attached":false,"one_row":false}"#;
        let read: GuiWorkerStatus = serde_json::from_str(before).unwrap();
        assert_eq!(
            (read.state.as_deref(), read.reason.as_deref()),
            (None, None)
        );
        assert_eq!(serde_json::to_string(&read).unwrap(), before);

        let gave_up = GuiWorkerStatus {
            attached: false,
            permissions: None,
            one_row: true,
            state: Some("not-attached".into()),
            reason: Some("gave-up".into()),
        };
        let wire = serde_json::to_string(&gave_up).unwrap();
        assert_eq!(
            wire,
            r#"{"attached":false,"one_row":true,"state":"not-attached","reason":"gave-up"}"#
        );
        assert_eq!(
            serde_json::from_str::<GuiWorkerStatus>(&wire).unwrap(),
            gave_up
        );
        let unsupervised = GuiWorkerStatus {
            state: Some("unsupervised".into()),
            reason: None,
            ..read.clone()
        };
        assert_eq!(
            serde_json::to_string(&unsupervised).unwrap(),
            r#"{"attached":false,"one_row":false,"state":"unsupervised"}"#,
            "no reason, no key"
        );

        /// `GuiWorkerStatus` as a CLI from before P1 reads it: FR-43's verify
        /// reads these three.
        #[derive(Deserialize)]
        struct OlderWorker {
            attached: bool,
            #[serde(default)]
            permissions: Option<Vec<String>>,
            #[serde(default)]
            one_row: bool,
        }
        /// And `NodeStatus` as that CLI reads it.
        #[derive(Deserialize)]
        struct OlderStatus {
            name: String,
            #[serde(default)]
            gui_worker: Option<OlderWorker>,
        }
        let old_node: NodeStatus = serde_json::from_str(
            r#"{"node_id":"n","name":"h","version":"v","mode":"service","connected":true}"#,
        )
        .unwrap();
        let status = NodeStatus {
            gui_worker: Some(GuiWorkerStatus {
                permissions: Some(vec!["screen-capture".into(), "input".into()]),
                ..gave_up.clone()
            }),
            ..old_node
        };
        let older: OlderStatus = serde_json::from_str(&serde_json::to_string(&status).unwrap())
            .expect("an older CLI parses the new status");
        assert_eq!(older.name, "h");
        let worker = older.gui_worker.expect("and the worker in it");
        assert!(!worker.attached);
        assert!(worker.one_row);
        assert_eq!(
            worker.permissions,
            Some(vec!["screen-capture".to_string(), "input".to_string()])
        );
    }

    /// #3814 — `retry_off` is additive both ways. `false` is left out, so a
    /// status without the switch is what 0.4.218 sends; absent reads as
    /// `false`; `true` round-trips; and a reader from before the field (a
    /// 0.4.218 CLI's `CompanionTooOld`, or a `NodeStatus` from before
    /// `companion_too_old`, as tunnel-v0.4.215's) parses a status that
    /// carries it.
    #[test]
    fn companion_too_old_retry_off_is_additive_both_ways() {
        let before = r#"{"installed":"0.4.212","minimum":"0.4.216","by_service":true}"#;
        let read: CompanionTooOld = serde_json::from_str(before).unwrap();
        assert!(!read.retry_off, "absent reads as the retry on");
        assert_eq!(serde_json::to_string(&read).unwrap(), before);

        let off = CompanionTooOld {
            retry_off: true,
            ..read
        };
        let json = serde_json::to_string(&off).unwrap();
        assert_eq!(
            json,
            r#"{"installed":"0.4.212","minimum":"0.4.216","by_service":true,"retry_off":true}"#
        );
        assert_eq!(serde_json::from_str::<CompanionTooOld>(&json).unwrap(), off);

        /// `CompanionTooOld` as a 0.4.218 CLI reads it.
        #[derive(Deserialize)]
        struct Before3814 {
            installed: Option<String>,
            minimum: String,
            #[serde(default)]
            by_service: bool,
        }
        let b: Before3814 = serde_json::from_str(&json).unwrap();
        assert_eq!(
            (b.installed.as_deref(), b.minimum.as_str(), b.by_service),
            (Some("0.4.212"), "0.4.216", true)
        );

        let old = r#"{"node_id":"n","name":"h","version":"v","mode":"service","connected":true}"#;
        let status = NodeStatus {
            companion_too_old: Some(off.clone()),
            ..serde_json::from_str::<NodeStatus>(old).unwrap()
        };
        let wire = serde_json::to_string(&status).unwrap();
        assert!(wire.contains(r#""retry_off":true"#), "{wire}");
        assert_eq!(
            serde_json::from_str::<NodeStatus>(&wire)
                .unwrap()
                .companion_too_old,
            Some(off)
        );
        /// `NodeStatus` as a CLI from before `companion_too_old` reads it.
        #[derive(Deserialize)]
        struct Before3781 {
            name: String,
            connected: bool,
        }
        let older: Before3781 = serde_json::from_str(&wire).unwrap();
        assert_eq!((older.name.as_str(), older.connected), ("h", true));
    }

    #[test]
    fn privileged_is_additive_and_independent_of_mode() {
        let old = r#"{"node_id":"n","name":"h","version":"v","mode":"service","connected":true}"#;
        let st: NodeStatus = serde_json::from_str(old).unwrap();
        assert_eq!(st.privileged, None);
        assert!(!serde_json::to_string(&st).unwrap().contains("privileged"));
        for p in [true, false] {
            let with = NodeStatus {
                privileged: Some(p),
                ..st.clone()
            };
            let wire = serde_json::to_string(&with).unwrap();
            assert!(wire.contains(&format!(r#""privileged":{p}"#)), "{wire}");
            let back: NodeStatus = serde_json::from_str(&wire).unwrap();
            assert_eq!(back.privileged, Some(p));
            assert_eq!(back.mode, DaemonMode::Service);
        }
    }

    /// #2892 — `network_from` is additive and says only what the daemon did:
    /// absent from an older daemon (⇒ `None`), never written by a daemon
    /// whose network fields are its own (its JSON is byte-identical to
    /// before), and round-tripped when a Mac's per-user half borrowed them
    /// from its root half.
    #[test]
    fn network_from_is_additive_and_absent_unless_borrowed() {
        let old = r#"{"node_id":"n","name":"h","version":"v","mode":"service","connected":true,"overlay_ip":"100.64.0.9"}"#;
        let st: NodeStatus = serde_json::from_str(old).unwrap();
        assert_eq!(st.network_from, None);
        assert!(!serde_json::to_string(&st).unwrap().contains("network_from"));
        let lent = NodeStatus {
            network_from: Some(NetworkOrigin {
                node_id: "d".into(),
                name: "mac-d".into(),
            }),
            ..st
        };
        let wire = serde_json::to_string(&lent).unwrap();
        assert!(
            wire.contains(r#""network_from":{"node_id":"d","name":"mac-d"}"#),
            "{wire}"
        );
        let back: NodeStatus = serde_json::from_str(&wire).unwrap();
        assert_eq!(
            back.network_from.as_ref().map(|o| o.name.as_str()),
            Some("mac-d")
        );
    }

    /// FR-49 — an OLDER daemon reports no `overlay_mode`, and that must parse
    /// as "unknown", never as `off`. The two are opposite claims: `off` says
    /// the operator's device is not on that org's mesh; absent says nobody
    /// asked. Collapsing them would rebuild the exact ambiguity this field was
    /// added to remove.
    #[test]
    fn an_absent_overlay_mode_is_not_off() {
        let old = r#"{"label":"acme","server_url":"https://acme.invalid","primary":false,"enabled":true,"connected":true}"#;
        let row: OrgStatus = serde_json::from_str(old).unwrap();
        assert_eq!(row.overlay_mode, "", "absent stays empty, not \"off\"");
        assert_ne!(row.overlay_mode, "off");

        // And a reporting daemon's `off` is carried verbatim, so the two are
        // distinguishable downstream.
        let reported = r#"{"label":"acme","server_url":"https://acme.invalid","primary":false,"enabled":true,"connected":true,"overlay_mode":"off"}"#;
        let row: OrgStatus = serde_json::from_str(reported).unwrap();
        assert_eq!(row.overlay_mode, "off");
    }

    #[test]
    fn response_round_trips_struct_and_sequence_payloads() {
        // Adjacently-tagged so a sequence payload (Peers) is legal where an
        // internally-tagged enum would reject it — locks that choice.
        let peers = handle(&Request::Peers, &Mock);
        let s = serde_json::to_string(&peers).unwrap();
        assert!(s.starts_with(r#"{"t":"peers","d":["#), "got {s}");
        assert_eq!(serde_json::from_str::<Response>(&s).unwrap(), peers);

        let status = handle(&Request::Status, &Mock);
        let s = serde_json::to_string(&status).unwrap();
        assert!(s.contains(r#""t":"status""#));
        assert_eq!(serde_json::from_str::<Response>(&s).unwrap(), status);

        let err = Response::Error {
            message: "nope".into(),
        };
        assert_eq!(
            serde_json::to_string(&err).unwrap(),
            r#"{"t":"error","d":{"message":"nope"}}"#
        );

        // Connection types serialise snake_case (UI + wire contract).
        assert_eq!(
            serde_json::to_string(&ConnectionType::Tunnel).unwrap(),
            r#""tunnel""#
        );
    }

    #[tokio::test]
    async fn serve_connection_round_trips_and_recovers_from_garbage() {
        // In-memory duplex stands in for the named pipe / unix socket, so the
        // dispatch loop is transport-independently tested.
        let (client, server) = tokio::io::duplex(4096);
        let srv = tokio::spawn(async move {
            let state = Mock;
            serve_connection(server, &state).await
        });
        let (crd, mut cwr) = tokio::io::split(client);
        let mut clines = tokio::io::BufReader::new(crd).lines();

        cwr.write_all(b"{\"t\":\"status\"}\n").await.unwrap();
        let r = clines.next_line().await.unwrap().unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&r).unwrap(),
            Response::Status(_)
        ));

        cwr.write_all(b"{\"t\":\"peers\"}\n").await.unwrap();
        let r = clines.next_line().await.unwrap().unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&r).unwrap(),
            Response::Peers(p) if p.len() == 2
        ));

        // Garbage line → Error response, and the connection survives for the
        // next request (recoverable, not a frame break).
        cwr.write_all(b"not json\n").await.unwrap();
        let r = clines.next_line().await.unwrap().unwrap();
        assert!(matches!(
            serde_json::from_str::<Response>(&r).unwrap(),
            Response::Error { .. }
        ));

        // Client closes the stream → serve_connection returns Ok(()).
        drop(cwr);
        drop(clines);
        srv.await.unwrap().unwrap();
    }

    // ── FR-85 — the recording verbs and the console-user gate ───────────────

    #[test]
    fn the_console_user_decision_table() {
        let win = |s| ClientPeer {
            session_id: Some(s),
            uid: None,
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        let unix = |u| ClientPeer {
            session_id: None,
            uid: Some(u),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        // Windows, a worker in the console session (1): the peer's session
        // must be that session.
        assert!(peer_is_console_user(&win(1), Some(1), Some(1), None));
        assert!(
            !peer_is_console_user(&win(2), Some(1), Some(1), None),
            "an RDP session"
        );
        assert!(
            !peer_is_console_user(&win(1), None, Some(0), None),
            "no console session at all"
        );
        // Unix: the daemon's own uid, or root.
        assert!(peer_is_console_user(&unix(1000), None, None, Some(1000)));
        assert!(peer_is_console_user(&unix(0), None, None, Some(1000)));
        assert!(!peer_is_console_user(&unix(1001), None, None, Some(1000)));
        // Fail-closed on anything unknown.
        assert!(!peer_is_console_user(
            &ClientPeer::UNKNOWN,
            Some(1),
            Some(1),
            Some(1000)
        ));
        assert!(!ClientPeer::UNKNOWN.is_console_user());
    }

    /// A Windows person's process, as the pipe reads it at accept: its
    /// session, and from its token a person's account, not elevated.
    fn person_in_session(s: u32) -> ClientPeer {
        ClientPeer {
            session_id: Some(s),
            system_account: Some(false),
            sid: Some("S-1-5-21-1-2-3-1001".into()),
            elevated: Some(false),
            ..ClientPeer::UNKNOWN
        }
    }

    /// One console person's gate on the daemon's own endpoint, as a function
    /// of the peer, the console session and the daemon's own session.
    type ScreenGate = fn(&ClientPeer, Option<u32>, Option<u32>) -> bool;

    /// The console person's gates on the daemon's own endpoint: a console
    /// person's `ConfigSet` key, the recording verbs, keep busy on, and
    /// `is_console_user`, the external-access password's gate.
    const CONSOLE_PERSON_GATES: [(&str, ScreenGate); 4] = [
        (
            "is_console_user (the external-access password)",
            |p, c, o| peer_is_console_user(p, c, o, None),
        ),
        ("a console person's key", |p, c, o| {
            peer_may_set_console_key(p, Scope::Full, c, o, None)
        }),
        ("the recording verbs", |p, c, o| {
            peer_may_record(p, Scope::Full, c, o, None)
        }),
        ("keep busy on", |p, c, o| {
            peer_may_start_keep_busy(p, Scope::Full, c, o, None)
        }),
    ];

    /// On Windows the console person's gates take the person at the screen
    /// this daemon shows ([`screen_session`]), as a consent answer does: a
    /// per-user daemon in an RDP session takes that session's person and
    /// refuses the console's; a worker in the console session and a daemon in
    /// session 0 take the console's; with neither session known nobody passes
    /// by session. A table per gate; every wrong row is named.
    #[test]
    fn the_console_persons_gates_follow_the_screens_session() {
        // (the daemon, the console session, its own session, the one taken)
        let rows = [
            (
                "a per-user daemon in RDP session 3",
                Some(1),
                Some(3),
                Some(3),
            ),
            (
                "a per-user daemon in RDP session 3, no console session",
                None,
                Some(3),
                Some(3),
            ),
            ("a worker in the console session", Some(1), Some(1), Some(1)),
            ("a worker in console session 2", Some(2), Some(2), Some(2)),
            ("a daemon in session 0", Some(1), Some(0), Some(1)),
            (
                "a daemon in session 0, no console session",
                None,
                Some(0),
                None,
            ),
            (
                "a daemon whose own session is unreadable",
                Some(1),
                None,
                None,
            ),
            ("no session known", None, None, None),
        ];
        let mut wrong = Vec::new();
        for (gate, may) in CONSOLE_PERSON_GATES {
            for (daemon, console, own, taken) in rows {
                for s in 0..=4 {
                    let want = Some(s) == taken;
                    if may(&person_in_session(s), console, own) != want {
                        wrong.push(format!(
                            "{gate}: {daemon}: the person in session {s} must be {}",
                            if want { "taken" } else { "refused" }
                        ));
                    }
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} rows wrong:\n{}",
            wrong.len(),
            wrong.join("\n")
        );

        // Each gate's other conditions stay as they were, in the screen's
        // session too: keep busy on takes a person's account only, never
        // SYSTEM nor an account that could not be read, and elevation is no
        // pass to any of these gates.
        let (console, own) = (Some(1), Some(3));
        let system = ClientPeer {
            system_account: Some(true),
            sid: Some(SYSTEM_SID.into()),
            elevated: Some(true),
            ..person_in_session(3)
        };
        let unread = ClientPeer {
            system_account: None,
            sid: None,
            elevated: None,
            ..person_in_session(3)
        };
        assert!(!peer_may_start_keep_busy(
            &system,
            Scope::Full,
            console,
            own,
            None
        ));
        assert!(!peer_may_start_keep_busy(
            &unread,
            Scope::Full,
            console,
            own,
            None
        ));
        assert!(
            peer_is_console_user(&system, console, own, None),
            "the gate keep busy tightens"
        );
        let elevated_at_the_console = ClientPeer {
            sid: Some("S-1-5-21-1-2-3-500".into()),
            elevated: Some(true),
            ..person_in_session(1)
        };
        for (gate, may) in CONSOLE_PERSON_GATES {
            assert!(!may(&elevated_at_the_console, console, own), "{gate}");
        }

        // Unix reads no session (both `None`), so each gate decides by the
        // uid, as it always has: a per-user daemon's own uid or root, and
        // keep busy never root.
        for (uid, console_person, keep_busy) in
            [(501, true, true), (0, true, false), (502, false, false)]
        {
            let peer = ClientPeer {
                uid: Some(uid),
                gid: Some(uid),
                ..ClientPeer::UNKNOWN
            };
            let full = Scope::Full;
            assert_eq!(
                peer_is_console_user(&peer, None, None, Some(501)),
                console_person,
                "{uid}"
            );
            assert_eq!(
                peer_may_set_console_key(&peer, full, None, None, Some(501)),
                console_person,
                "{uid}"
            );
            assert_eq!(
                peer_may_record(&peer, full, None, None, Some(501)),
                console_person,
                "{uid}"
            );
            assert_eq!(
                peer_may_start_keep_busy(&peer, full, None, None, Some(501)),
                keep_busy,
                "{uid}"
            );
        }
    }

    /// A machine-wide install: the service host starts its worker in the
    /// active console session, so the screen's session is the console
    /// session, and a daemon in session 0 goes by the console session. There
    /// every console person's gate decides exactly as the console-session
    /// rule did, for every peer, on both scopes. That rule is written out
    /// here.
    #[test]
    fn on_a_machine_wide_install_the_console_persons_gates_decide_as_before() {
        let console_user_was = |p: &ClientPeer, console: Option<u32>, uid: Option<u32>| match (
            p.session_id,
            console,
        ) {
            (Some(s), Some(c)) => s == c,
            _ => matches!((p.uid, uid), (Some(a), Some(o)) if a == o || a == 0),
        };
        let keep_busy_was =
            |p: &ClientPeer, scope: Scope, console: Option<u32>, uid: Option<u32>| {
                if p.uid == Some(0) {
                    return false;
                }
                match (p.session_id, console) {
                    (Some(s), Some(c)) => s == c && s != 0 && p.system_account == Some(false),
                    _ => match scope {
                        Scope::Person { owner_uid } => person_peer_ok(p, owner_uid),
                        Scope::Full => matches!((p.uid, uid), (Some(a), Some(o)) if a == o),
                    },
                }
            };
        let mut peers = vec![ClientPeer::UNKNOWN];
        for s in 0..=3 {
            for system_account in [None, Some(false), Some(true)] {
                for elevated in [None, Some(false), Some(true)] {
                    peers.push(ClientPeer {
                        session_id: Some(s),
                        system_account,
                        elevated,
                        ..ClientPeer::UNKNOWN
                    });
                }
            }
        }
        for u in [0, 501, 502] {
            peers.push(ClientPeer {
                uid: Some(u),
                gid: Some(u),
                ..ClientPeer::UNKNOWN
            });
        }
        let mut checked = 0;
        for console in [1, 2] {
            let c = Some(console);
            // The worker in the console session, and a daemon in session 0.
            for own in [c, Some(0)] {
                for uid in [None, Some(0), Some(501)] {
                    for scope in [Scope::Full, Scope::Person { owner_uid: 501 }] {
                        for p in &peers {
                            let was = console_user_was(p, c, uid);
                            let key_or_record_was = match scope {
                                Scope::Full => was,
                                Scope::Person { owner_uid } => person_peer_ok(p, owner_uid),
                            };
                            let at = format!(
                                "{p:?}, console {c:?}, own {own:?}, uid {uid:?}, {scope:?}"
                            );
                            assert_eq!(peer_is_console_user(p, c, own, uid), was, "{at}");
                            assert_eq!(
                                peer_may_set_console_key(p, scope, c, own, uid),
                                key_or_record_was,
                                "{at}"
                            );
                            assert_eq!(
                                peer_may_record(p, scope, c, own, uid),
                                key_or_record_was,
                                "{at}"
                            );
                            assert_eq!(
                                peer_may_start_keep_busy(p, scope, c, own, uid),
                                keep_busy_was(p, scope, c, uid),
                                "{at}"
                            );
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(checked, 2 * 2 * 3 * 2 * peers.len());
    }

    /// Pins what this thread reads as the daemon's own session and the
    /// console session (`PINNED_SESSIONS`) until it drops.
    struct PinnedSessions;

    impl PinnedSessions {
        fn own_and_console(own: Option<u32>, console: Option<u32>) -> Self {
            PINNED_SESSIONS.set(Some((own, console)));
            PinnedSessions
        }
    }

    impl Drop for PinnedSessions {
        fn drop(&mut self) {
            PINNED_SESSIONS.set(None);
        }
    }

    /// A daemon that takes every console person's verb and counts the ones
    /// that reach it.
    #[derive(Clone, Default)]
    struct TakesTheVerbs(Arc<std::sync::atomic::AtomicUsize>);

    impl TakesTheVerbs {
        fn reached(&self) -> usize {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn take(&self) -> Response {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Response::KeepBusy(KeepBusyInfo::unavailable())
        }
    }

    #[async_trait]
    impl LocalApiState for TakesTheVerbs {
        fn status(&self) -> NodeStatus {
            Mock.status()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Vec::new()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Vec::new()
        }
        async fn config_set(&self, _key: &str, _value: Option<&str>) -> Response {
            self.take()
        }
        async fn external_password_set(&self, _password: &Secret) -> Response {
            self.take()
        }
        async fn external_password_clear(&self) -> Response {
            self.take()
        }
        async fn record_start(&self, _opts: RecordStartOpts) -> Response {
            self.take()
        }
        async fn record_stop(&self) -> Response {
            self.take()
        }
        async fn recording_delete(&self, _name: &str) -> Response {
            self.take()
        }
        async fn keep_busy_on(&self, _opts: KeepBusyStartOpts) -> Response {
            self.take()
        }
        async fn keep_busy_off(&self) -> Response {
            self.take()
        }
    }

    /// Through the dispatcher, with this thread reading the sessions each
    /// kind of daemon reads: the person at the screen it shows sets a console
    /// person's key, turns keep busy on, records, and sets and clears the
    /// external-access password; anyone in another session is refused each
    /// in the gate's own words, and nothing reaches the daemon. Stopping keep
    /// busy stays open to every peer.
    #[tokio::test]
    async fn the_console_persons_verbs_follow_the_screen_the_daemon_shows() {
        // Built, never a literal: a scanner cannot tell a test password from a leak.
        let password_set = format!(
            r#"{{"t":"external_password_set","d":{{"password":"{}"}}}}"#,
            "p".repeat(16)
        );
        let verbs = [
            r#"{"t":"config_set","d":{"key":"rc_clipboard","value":"false"}}"#,
            r#"{"t":"config_set","d":{"key":"record_remote_enabled","value":"true"}}"#,
            r#"{"t":"keep_busy_on","d":{}}"#,
            r#"{"t":"record_start","d":{}}"#,
            r#"{"t":"record_stop"}"#,
            r#"{"t":"recording_delete","d":{"name":"a.mp4"}}"#,
            password_set.as_str(),
            r#"{"t":"external_password_clear"}"#,
        ];
        /// A kind of daemon: the two sessions it reads, and the sessions
        /// whose person it takes and refuses.
        struct Daemon {
            what: &'static str,
            own: Option<u32>,
            console: Option<u32>,
            taken: &'static [u32],
            refused: &'static [u32],
        }
        let daemons = [
            Daemon {
                what: "a per-user daemon in RDP session 3",
                own: Some(3),
                console: Some(1),
                taken: &[3],
                refused: &[1, 2, 0],
            },
            Daemon {
                what: "a worker in the console session",
                own: Some(1),
                console: Some(1),
                taken: &[1],
                refused: &[3, 0],
            },
            Daemon {
                what: "a daemon in session 0",
                own: Some(0),
                console: Some(1),
                taken: &[1],
                refused: &[3, 0],
            },
            Daemon {
                what: "a daemon whose own session is unreadable",
                own: None,
                console: Some(1),
                taken: &[],
                refused: &[1, 3],
            },
            Daemon {
                what: "a daemon in session 0, no console session",
                own: Some(0),
                console: None,
                taken: &[],
                refused: &[1, 3, 0],
            },
        ];
        let mut wrong = Vec::new();
        for Daemon {
            what: daemon,
            own,
            console,
            taken,
            refused,
        } in daemons
        {
            let _pinned = PinnedSessions::own_and_console(own, console);
            for &s in taken {
                if !person_in_session(s).is_console_user() {
                    wrong.push(format!("{daemon}: session {s}: not is_console_user"));
                }
                for line in verbs {
                    let state = TakesTheVerbs::default();
                    let r =
                        ask_state_scoped_as(state.clone(), Scope::Full, person_in_session(s), line)
                            .await;
                    if state.reached() != 1 {
                        wrong.push(format!("{daemon}: session {s} refused {line} → {r:?}"));
                    }
                }
            }
            for &s in refused {
                if person_in_session(s).is_console_user() {
                    wrong.push(format!("{daemon}: session {s}: is_console_user"));
                }
                for line in verbs {
                    let state = TakesTheVerbs::default();
                    let r =
                        ask_state_scoped_as(state.clone(), Scope::Full, person_in_session(s), line)
                            .await;
                    if state.reached() != 0 || !is_console_refusal(&r) {
                        wrong.push(format!("{daemon}: session {s} taken {line} → {r:?}"));
                    }
                }
                let state = TakesTheVerbs::default();
                let off = r#"{"t":"keep_busy_off"}"#;
                ask_state_scoped_as(state.clone(), Scope::Full, person_in_session(s), off).await;
                if state.reached() != 1 {
                    wrong.push(format!("{daemon}: session {s} could not stop keep busy"));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} wrong:\n{}",
            wrong.len(),
            wrong.join("\n")
        );
    }

    /// #3907 — `line` from the person at the CONSOLE of a per-user daemon in
    /// RDP session 3: since #3903 the console person's gates take the person
    /// at the screen the daemon shows, session 3's, and refuse this one. The
    /// refusal, which must not reach the daemon.
    async fn refused_at_the_console_of_an_rdp_daemon(line: &str) -> String {
        let _pinned = PinnedSessions::own_and_console(Some(3), Some(1));
        let state = TakesTheVerbs::default();
        let r = ask_state_scoped_as(state.clone(), Scope::Full, person_in_session(1), line).await;
        assert_eq!(state.reached(), 0, "{line} reached the daemon: {r:?}");
        match r {
            Response::Error { message } => message,
            other => panic!("{line} was not refused: {other:?}"),
        }
    }

    /// #3907 — the recording verbs' refusal names the person at this device's
    /// screen, whom the gate takes, and never the console, whose person it
    /// refuses here.
    #[tokio::test]
    async fn a_recording_verbs_refusal_names_the_person_at_the_screen() {
        for line in [
            r#"{"t":"record_start","d":{}}"#,
            r#"{"t":"record_stop"}"#,
            r#"{"t":"recording_delete","d":{"name":"a.mp4"}}"#,
        ] {
            assert_eq!(
                refused_at_the_console_of_an_rdp_daemon(line).await,
                "only the person at this device's screen can start, stop or delete a recording, \
                 or change where recordings are saved",
                "{line}"
            );
        }
    }

    /// #3907 — keep busy on: its refusal names the person at this device's
    /// screen.
    #[tokio::test]
    async fn a_keep_busy_starts_refusal_names_the_person_at_the_screen() {
        assert_eq!(
            refused_at_the_console_of_an_rdp_daemon(r#"{"t":"keep_busy_on","d":{}}"#).await,
            "only the person at this device's screen can turn keep busy on here — not root or \
             SYSTEM, not a background service, not another session (anyone may stop it)"
        );
    }

    /// #3907 — the external-access password, set and clear: its refusal names
    /// the person at this device's screen.
    #[tokio::test]
    async fn the_external_access_passwords_refusal_names_the_person_at_the_screen() {
        // Built, never a literal: a scanner cannot tell a test password from a leak.
        let set = format!(
            r#"{{"t":"external_password_set","d":{{"password":"{}"}}}}"#,
            "p".repeat(16)
        );
        for (verb, line) in [
            ("external_password_set", set.as_str()),
            (
                "external_password_clear",
                r#"{"t":"external_password_clear"}"#,
            ),
        ] {
            assert_eq!(
                refused_at_the_console_of_an_rdp_daemon(line).await,
                "only the person at this device's screen can open it to people outside the \
                 organization, or change how",
                "{verb}"
            );
        }
    }

    /// #3907 — a console person's `ConfigSet` key: every entry of
    /// [`CONSOLE_PERSON_KEYS`] refuses in its own words, which name the person
    /// at this device's screen.
    #[tokio::test]
    async fn a_console_persons_keys_refusal_names_the_person_at_the_screen() {
        const RECORDING: &str = "only the person at this device's screen can start, stop or \
                                 delete a recording, or change where recordings are saved";
        const OUTSIDERS: &str = "only the person at this device's screen can open it to people \
                                 outside the organization, or change how";
        const SESSION_USE: &str = "only the person at this device's screen can change what a \
                                   remote session may use here (clipboard, files, audio)";
        let expected = [
            ("record_dir", RECORDING),
            ("record_remote_enabled", RECORDING),
            ("record_remote_audio", RECORDING),
            (
                "files_dir",
                "only the person at this device's screen can change where incoming files land",
            ),
            (
                "keep_busy_enabled",
                "only the person at this device's screen can change whether keep busy is \
                 allowed here",
            ),
            (
                "privacy_mode_allowed",
                "only the person at this device's screen can change whether privacy mode is \
                 allowed here",
            ),
            (
                "lock_on_end",
                "only the person at this device's screen can change whether this computer locks \
                 when a remote session ends",
            ),
            (
                "lock_from_session",
                "only the person at this device's screen can change how it reads whether its \
                 screen is locked",
            ),
            (
                "lock_one_flight",
                "only the person at this device's screen can change how its lock readings wait",
            ),
            (
                "display_match",
                "only the person at this device's screen can change whether a remote session \
                 may switch this display",
            ),
            (
                "peer_auth",
                "only the person at this device's screen can change whether this device checks \
                 the browsers that connect to it",
            ),
            ("rc_clipboard", SESSION_USE),
            ("rc_files", SESSION_USE),
            ("rc_audio", SESSION_USE),
            (
                "allow_plaintext_server",
                "only the person at this device's screen can let it reach its server without TLS",
            ),
            ("external_access_enabled", OUTSIDERS),
            ("external_consent_mode", OUTSIDERS),
            ("external_max_permissions", OUTSIDERS),
        ];
        // Every entry of the table is asked, a new one included.
        for k in CONSOLE_PERSON_KEYS {
            assert!(
                expected.iter().any(|(key, _)| k.keys.matches(key)),
                "{k:?}: no key of it is asked here"
            );
        }
        for (key, words) in expected {
            let line = format!(r#"{{"t":"config_set","d":{{"key":"{key}","value":"false"}}}}"#);
            assert_eq!(
                refused_at_the_console_of_an_rdp_daemon(&line).await,
                words,
                "{key}"
            );
        }
    }

    /// The tray and the CLI as the pipe reads them: a client of this process,
    /// read from the OS at accept (its session, its account from its token),
    /// sets a console person's key, turns keep busy on and starts a recording
    /// over a real pipe, as the person at the screen this process shows. A
    /// process in session 0, or one running as a service account, shows no
    /// person's screen, and the test says it skipped.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_client_at_the_screen_sets_a_console_persons_key_over_a_real_pipe() {
        use std::os::windows::io::AsRawHandle;
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
        let pipe = format!(
            r"\\.\pipe\roomler-test-console-person-{}",
            std::process::id()
        );
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe)
            .unwrap();
        let client = ClientOptions::new().open(&pipe).unwrap();
        server.connect().await.unwrap();
        let peer = pipe_client_peer(server.as_raw_handle());
        if own_session_id().is_none_or(|s| s == 0) || peer.system_account != Some(false) {
            eprintln!("skipped: session 0 or a service account: {peer:?}");
            return;
        }
        assert_eq!(
            peer.session_id,
            screen_session(own_session_id(), console_session_id()),
            "{peer:?}"
        );
        let state = TakesTheVerbs::default();
        let st = state.clone();
        let served = tokio::spawn(async move { serve_connection_as(server, &st, peer).await });
        let (rd, mut wr) = tokio::io::split(client);
        let mut lines = tokio::io::BufReader::new(rd).lines();
        for line in [
            r#"{"t":"config_set","d":{"key":"rc_clipboard","value":"false"}}"#,
            r#"{"t":"keep_busy_on","d":{}}"#,
            r#"{"t":"record_start","d":{}}"#,
        ] {
            wr.write_all(format!("{line}\n").as_bytes()).await.unwrap();
            let got = lines.next_line().await.unwrap().unwrap();
            let r = serde_json::from_str::<Response>(&got).unwrap();
            assert!(!is_console_refusal(&r), "{line}: {got}");
        }
        drop(wr);
        drop(lines);
        served.await.unwrap().unwrap();
        assert_eq!(state.reached(), 3);
    }

    /// FR-92 P10 — who may turn keep busy ON. Root never: it is how
    /// `roomler exec` arrives on Unix, and [`peer_is_console_user`] would let
    /// it through. P10b — SYSTEM never either, nor a Windows peer whose
    /// account could not be read.
    #[test]
    fn the_keep_busy_start_decision_table() {
        // A Windows peer, as a person (a user account read from its token).
        let win = |s| ClientPeer {
            session_id: Some(s),
            uid: None,
            system_account: Some(false),
            ..ClientPeer::UNKNOWN
        };
        let win_as = |s, system_account| ClientPeer {
            session_id: Some(s),
            uid: None,
            system_account,
            ..ClientPeer::UNKNOWN
        };
        let unix = |u| ClientPeer {
            session_id: None,
            uid: Some(u),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        let full = Scope::Full;
        let person = Scope::Person { owner_uid: 1000 };
        // Windows, a worker in the console session (1): that session only;
        // session 0 never.
        assert!(peer_may_start_keep_busy(
            &win(1),
            full,
            Some(1),
            Some(1),
            None
        ));
        // P10b — SYSTEM (and LocalService / NetworkService) never, even inside
        // the console session: that is how `roomler exec` arrives on a host in
        // SystemContext mode. The console-user gate would let it through.
        assert!(
            !peer_may_start_keep_busy(&win_as(1, Some(true)), full, Some(1), Some(1), None),
            "SYSTEM in the console session"
        );
        assert!(
            peer_is_console_user(&win_as(1, Some(true)), Some(1), Some(1), None),
            "the gate this one tightens"
        );
        // P10b — an account the listener could not read is a refusal.
        assert!(
            !peer_may_start_keep_busy(&win_as(1, None), full, Some(1), Some(1), None),
            "an unreadable account"
        );
        assert!(
            !peer_may_start_keep_busy(&win(2), full, Some(1), Some(1), None),
            "an RDP session"
        );
        assert!(
            !peer_may_start_keep_busy(&win(0), full, Some(0), Some(0), None),
            "session 0"
        );
        assert!(
            !peer_may_start_keep_busy(&win(1), full, None, Some(0), None),
            "no console"
        );
        // A per-user daemon: its owner — and NOT root, unlike the console gate.
        assert!(peer_may_start_keep_busy(
            &unix(501),
            full,
            None,
            None,
            Some(501)
        ));
        assert!(
            !peer_may_start_keep_busy(&unix(0), full, None, None, Some(501)),
            "root"
        );
        assert!(
            peer_is_console_user(&unix(0), None, None, Some(501)),
            "the gate this one tightens"
        );
        assert!(
            !peer_may_start_keep_busy(&unix(502), full, None, None, Some(501)),
            "another user"
        );
        // A root daemon's own socket: only root reaches it, and root may not.
        assert!(!peer_may_start_keep_busy(
            &unix(0),
            full,
            None,
            None,
            Some(0)
        ));
        // The person socket of a system install: its person; root never.
        assert!(peer_may_start_keep_busy(
            &unix(1000),
            person,
            None,
            None,
            Some(0)
        ));
        assert!(!peer_may_start_keep_busy(
            &unix(0),
            person,
            None,
            None,
            Some(0)
        ));
        // #2871 (review) — and nobody else, decided HERE as well as by the
        // listener that would have dropped them: another account's uid on
        // that socket is not its person.
        assert!(
            !peer_may_start_keep_busy(&unix(1001), person, None, None, Some(0)),
            "another account on the person socket"
        );
        // Fail closed.
        for scope in [full, person] {
            assert!(!peer_may_start_keep_busy(
                &ClientPeer::UNKNOWN,
                scope,
                Some(1),
                Some(1),
                Some(501)
            ));
        }
    }

    /// FR-92 P10 — the start's wire. A bare start (no options) is the
    /// product default.
    #[test]
    fn the_keep_busy_start_round_trips() {
        let req = Request::KeepBusyOn {
            opts: KeepBusyStartOpts {
                pattern: Some("wander".into()),
                size: Some("l".into()),
                speed: None,
                resume_after_s: Some(10),
                auto_off_min: Some(60),
            },
        };
        let j = serde_json::to_string(&req).unwrap();
        assert_eq!(
            j,
            r#"{"t":"keep_busy_on","d":{"opts":{"pattern":"wander","size":"l","resume_after_s":10,"auto_off_min":60}}}"#
        );
        assert_eq!(serde_json::from_str::<Request>(&j).unwrap(), req);
        let bare: Request = serde_json::from_str(r#"{"t":"keep_busy_on","d":{}}"#).unwrap();
        assert_eq!(
            bare,
            Request::KeepBusyOn {
                opts: KeepBusyStartOpts::default()
            }
        );
    }

    /// FR-92 P10 — the gate in the dispatcher: root and an unknown peer are
    /// refused before any state is asked; status and off stay open to them.
    #[tokio::test]
    async fn a_keep_busy_start_from_root_or_an_unknown_peer_is_refused() {
        let root = ClientPeer {
            session_id: None,
            uid: Some(0),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        for peer in [root, ClientPeer::UNKNOWN] {
            let r = ask(peer.clone(), r#"{"t":"keep_busy_on","d":{}}"#).await;
            assert!(
                matches!(&r, Response::Error { message }
                    if message.contains("turn keep busy on") && message.contains("root or SYSTEM")),
                "{peer:?} → {r:?}"
            );
            assert!(matches!(
                ask(peer, r#"{"t":"keep_busy_off"}"#).await,
                Response::KeepBusy(_)
            ));
        }
    }

    /// FR-92 P10 — the person a per-user daemon runs as reaches the state.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_keep_busy_start_from_the_person_reaches_the_state() {
        let me = ClientPeer {
            session_id: None,
            uid: own_uid(),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        if me.uid == Some(0) {
            return; // a root test runner IS root: the case above covers it
        }
        assert!(matches!(
            ask(
                me,
                r#"{"t":"keep_busy_on","d":{"opts":{"pattern":"circle"}}}"#
            )
            .await,
            Response::KeepBusy(_)
        ));
    }

    /// FR-92 P10b — the accounts the Windows keep-busy gate refuses, by SID:
    /// SYSTEM, LocalService and NetworkService, and nothing a person signs in
    /// as.
    #[cfg(windows)]
    #[test]
    fn service_account_sids_are_system_and_its_kin() {
        use windows_sys::Win32::Security::{
            CreateWellKnownSid, WELL_KNOWN_SID_TYPE, WinBuiltinUsersSid, WinInteractiveSid,
            WinLocalServiceSid, WinLocalSystemSid, WinNetworkServiceSid, WinWorldSid,
        };
        let is_service = |kind: WELL_KNOWN_SID_TYPE| {
            let mut buf = [0u64; 16];
            let mut len = std::mem::size_of_val(&buf) as u32;
            // SAFETY: `buf` is writable for `len` bytes; these well-known SIDs
            // need no domain SID.
            let ok = unsafe {
                CreateWellKnownSid(
                    kind,
                    std::ptr::null_mut(),
                    buf.as_mut_ptr().cast(),
                    &mut len,
                )
            };
            assert_ne!(ok, 0, "CreateWellKnownSid({kind})");
            sid_is_service_account(buf.as_mut_ptr().cast())
        };
        assert!(is_service(WinLocalSystemSid), "SYSTEM");
        assert!(is_service(WinLocalServiceSid), "LocalService");
        assert!(is_service(WinNetworkServiceSid), "NetworkService");
        assert!(!is_service(WinWorldSid), "Everyone");
        assert!(!is_service(WinBuiltinUsersSid), r"BUILTIN\Users");
        assert!(!is_service(WinInteractiveSid), "INTERACTIVE");
    }

    /// FR-92 P10b — the probe the pipe listener runs at accept time, against a
    /// real pipe: a client this test process opens is read from the OS as this
    /// process — its session, and a person's account. CI runs the tests as an
    /// admin user, not as SYSTEM, and so does a developer.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_pipe_client_is_read_from_its_token() {
        use std::os::windows::io::AsRawHandle;
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
        let pipe = format!(r"\\.\pipe\roomler-test-p10b-{}", std::process::id());
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe)
            .unwrap();
        let _client = ClientOptions::new().open(&pipe).unwrap();
        server.connect().await.unwrap();
        let peer = pipe_client_peer(server.as_raw_handle());
        assert!(peer.session_id.is_some(), "{peer:?}");
        assert_eq!(
            peer.session_id,
            process_session(std::process::id()),
            "the client's session is this process's"
        );
        assert_eq!(peer.uid, None);
        assert_eq!(
            peer.system_account,
            Some(false),
            "a person's token, read: {peer:?}"
        );
        // FR-90 P3-9-2b — and its account, by SID, from the same token.
        assert!(
            peer.sid.as_deref().is_some_and(|s| s.starts_with("S-1-5-")),
            "{peer:?}"
        );
        assert!(peer.elevated.is_some(), "its elevation, read: {peer:?}");
    }

    #[test]
    fn the_recording_verbs_round_trip() {
        for req in [
            Request::RecordStart {
                opts: RecordStartOpts {
                    fps: Some(60),
                    encoder: Some("software".into()),
                    max_minutes: Some(5),
                    system_audio: true,
                    microphone: false,
                },
            },
            Request::RecordStop,
            Request::RecordStatus,
            Request::RecordingsList,
            Request::RecordingDelete {
                name: "Roomler Recording 2026-09-25 14-30-12.mp4".into(),
            },
        ] {
            let j = serde_json::to_string(&req).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&j).unwrap(), req, "{j}");
        }
        // An older client's bare start (no opts) still parses, with audio off.
        let bare: Request = serde_json::from_str(r#"{"t":"record_start","d":{}}"#).unwrap();
        assert_eq!(
            bare,
            Request::RecordStart {
                opts: RecordStartOpts::default()
            }
        );
        let resp = Response::Recording(RecordingState {
            active: true,
            path: Some("C:\\x\\r.mp4".into()),
            fps: 30,
            ..Default::default()
        });
        let j = serde_json::to_string(&resp).unwrap();
        assert_eq!(serde_json::from_str::<Response>(&j).unwrap(), resp);
    }

    async fn ask(peer: ClientPeer, line: &str) -> Response {
        let (client, server) = tokio::io::duplex(4096);
        let srv = tokio::spawn(async move {
            let state = Mock;
            serve_connection_as(server, &state, peer).await
        });
        let (crd, mut cwr) = tokio::io::split(client);
        let mut clines = tokio::io::BufReader::new(crd).lines();
        cwr.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        let r = clines.next_line().await.unwrap().unwrap();
        drop(cwr);
        drop(clines);
        srv.await.unwrap().unwrap();
        serde_json::from_str(&r).unwrap()
    }

    /// How every console person's gate refuses: it names the person at this
    /// device's screen, whom the gate takes (#3907).
    const AT_THE_SCREEN: &str = "only the person at this device's screen can ";

    fn is_console_refusal(r: &Response) -> bool {
        matches!(r, Response::Error { message } if message.starts_with(AT_THE_SCREEN))
    }

    fn is_person_refusal(r: &Response) -> bool {
        matches!(r, Response::Error { message } if message.contains("person-at-the-device socket"))
    }

    /// The person socket of a root daemon, made for uid 501 (a Mac's first
    /// account), as the tests' person at the seat.
    const SEAT: Scope = Scope::Person { owner_uid: 501 };

    async fn ask_scoped(scope: Scope, line: &str) -> Response {
        ask_scoped_as(scope, ClientPeer::UNKNOWN, line).await
    }

    /// `ask_scoped`, as a known peer: what the person socket's listener hands
    /// the dispatcher once `person_peer_ok` has passed the connection.
    async fn ask_scoped_as(scope: Scope, peer: ClientPeer, line: &str) -> Response {
        ask_state_scoped_as(Mock, scope, peer, line).await
    }

    /// `ask_scoped_as`, against `state` instead of [`Mock`].
    async fn ask_state_scoped_as<S: LocalApiState + 'static>(
        state: S,
        scope: Scope,
        peer: ClientPeer,
        line: &str,
    ) -> Response {
        let (client, server) = tokio::io::duplex(4096);
        let srv =
            tokio::spawn(async move { serve_connection_scoped(server, &state, peer, scope).await });
        let (crd, mut cwr) = tokio::io::split(client);
        let mut clines = tokio::io::BufReader::new(crd).lines();
        cwr.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        let r = clines.next_line().await.unwrap().unwrap();
        drop(cwr);
        drop(clines);
        srv.await.unwrap().unwrap();
        serde_json::from_str(&r).unwrap()
    }

    /// FR-27 P11 — the person socket serves the safety surface and nothing
    /// else. The match in [`person_may`] is exhaustive, so a NEW verb cannot
    /// slip onto it by default; this pins which side today's verbs are on.
    /// #2871 (design A) — and the configuration: the listing, and `ConfigSet`
    /// of exactly the keys that are the console person's call.
    #[test]
    fn person_may_is_exactly_the_safety_surface() {
        let allowed = [
            r#"{"t":"status"}"#,
            r#"{"t":"rc_sessions"}"#,
            r#"{"t":"rc_disconnect","d":{"session_id":"6ac95ff543d358ac1a427048"}}"#,
            r#"{"t":"consent_pending"}"#,
            r#"{"t":"consent_decide","d":{"session_id":"6ac95ff543d358ac1a427048","allow":true}}"#,
            r#"{"t":"record_status"}"#,
            // FR-92 — it is the person's own pointer.
            r#"{"t":"keep_busy_status"}"#,
            r#"{"t":"keep_busy_off"}"#,
            // P10 — and theirs to start (the peer is gated again on top).
            r#"{"t":"keep_busy_on","d":{}}"#,
            // FR-97 P2g — the machine's device list and mesh, read-only.
            r#"{"t":"devices","d":{"org":"primary"}}"#,
            r#"{"t":"mesh","d":{"org":"primary"}}"#,
            // FR-97 P2h — and its live links, without the endpoints.
            r#"{"t":"peers"}"#,
            // FR-85 P2e — recording their own screen into their own folder
            // (the peer is gated again on top).
            r#"{"t":"record_start","d":{}}"#,
            r#"{"t":"record_stop"}"#,
            r#"{"t":"recordings_list"}"#,
            r#"{"t":"recording_delete","d":{"name":"x.mp4"}}"#,
            // #2871 — the configuration listing (marked read-only per key on
            // the way out), and the keys that are the console person's call.
            r#"{"t":"config_get"}"#,
            r#"{"t":"config_set","d":{"key":"record_remote_enabled","value":"true"}}"#,
            r#"{"t":"config_set","d":{"key":"files_dir"}}"#,
            r#"{"t":"config_set","d":{"key":"keep_busy_enabled","value":"false"}}"#,
            r#"{"t":"config_set","d":{"key":"privacy_mode_allowed","value":"true"}}"#,
            r#"{"t":"config_set","d":{"key":"lock_on_end","value":"always"}}"#,
            r#"{"t":"config_set","d":{"key":"display_match","value":"never"}}"#,
            r#"{"t":"config_set","d":{"key":"peer_auth","value":"enforce"}}"#,
            r#"{"t":"config_set","d":{"key":"rc_clipboard","value":"false"}}"#,
            r#"{"t":"config_set","d":{"key":"rc_files","value":"false"}}"#,
            r#"{"t":"config_set","d":{"key":"rc_audio","value":"false"}}"#,
            r#"{"t":"config_set","d":{"key":"external_access_enabled","value":"false"}}"#,
            r#"{"t":"config_set","d":{"key":"external_consent_mode","value":"ask"}}"#,
            // #3831 — what this device can encode, the Overview's card: the
            // probe's cached summary, read-only, never a probe.
            r#"{"t":"encoder_caps"}"#,
            // #3967 — a two-row Mac's per-user half says it lists the root
            // half's consent questions; taken from the socket's own person
            // only, on the dispatcher's own check.
            r#"{"t":"consent_relaying"}"#,
        ];
        for j in allowed {
            let req: Request = serde_json::from_str(j).unwrap();
            assert!(person_may(&req), "the person must be able to: {j}");
        }
        let refused = [
            Request::Flows,
            Request::RouteList,
            // #2871 — the device-owned gates (`exec_enabled`, `ssh_enabled`,
            // `remote_config_enabled`) stay root's to set on a root-mode
            // install (`sudo roomler config set …`): whether the person at
            // the seat may switch them is a policy call the operator has not
            // made. Design A admits the console person's OWN keys above and
            // nothing else — not these, not the overlay, SSH or the updater,
            // not the TLS escape, not an unknown key.
            Request::ConfigSet {
                key: "exec_enabled".into(),
                value: Some("true".into()),
            },
            Request::ConfigSet {
                key: "ssh_enabled".into(),
                value: Some("true".into()),
            },
            Request::ConfigSet {
                key: "remote_config_enabled".into(),
                value: Some("true".into()),
            },
            Request::ConfigSet {
                key: "overlay_enabled".into(),
                value: Some("true".into()),
            },
            Request::ConfigSet {
                key: "ssh_authorized_keys".into(),
                value: Some("ssh-ed25519 AAAA".into()),
            },
            Request::ConfigSet {
                key: "auto_update".into(),
                value: Some("false".into()),
            },
            Request::ConfigSet {
                key: "auto_grant_session".into(),
                value: Some("true".into()),
            },
            Request::ConfigSet {
                key: "allow_plaintext_server".into(),
                value: Some("true".into()),
            },
            // Where every recording on the device is saved: root's on a
            // root-mode install, though the remote switches beside it are the
            // person's.
            Request::ConfigSet {
                key: "record_dir".into(),
                value: Some("/home/a/Videos".into()),
            },
            Request::ConfigSet {
                key: "files_dir_x".into(),
                value: Some("1".into()),
            },
            Request::ConfigSet {
                key: "no_such_key".into(),
                value: None,
            },
            Request::ConfigCleanupStale,
            Request::KillFlow { id: "f".into() },
            Request::RouteRemove { id: "r".into() },
            Request::SetDeviceName { name: "x".into() },
            // FR-151 — the root update helper's read, and a person's own ask,
            // which must never reach a root daemon from a person.
            Request::LiveWork,
            Request::AskForUpdate,
        ];
        for req in refused {
            assert!(!person_may(&req), "the person socket must refuse {req:?}");
        }
    }

    /// FR-151 L1 — `live_work` and `ask_for_update` on the wire, their
    /// answers, and a node that serves neither says so as an error, which
    /// the update helper counts as live work.
    #[tokio::test]
    async fn live_work_round_trips() {
        assert_eq!(
            serde_json::to_string(&Request::LiveWork).unwrap(),
            r#"{"t":"live_work"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::AskForUpdate).unwrap(),
            r#"{"t":"ask_for_update"}"#
        );
        let info = LiveWorkInfo {
            rc_sessions: 1,
            ssh_connections: 2,
            exec_runs: 3,
            work: 4,
            tunnel_flows: 6,
            net_transition: true,
            ask_age_secs: Some(5),
        };
        let j = serde_json::to_string(&Response::LiveWork(info)).unwrap();
        assert_eq!(
            j,
            r#"{"t":"live_work","d":{"rc_sessions":1,"ssh_connections":2,"exec_runs":3,"work":4,"tunnel_flows":6,"net_transition":true,"ask_age_secs":5}}"#
        );
        assert_eq!(
            serde_json::from_str::<Response>(&j).unwrap(),
            Response::LiveWork(info)
        );
        // No ask recorded: the field is absent, and an absent field reads as none.
        let idle = serde_json::to_string(&Response::LiveWork(LiveWorkInfo::default())).unwrap();
        assert!(!idle.contains("ask_age_secs"), "{idle}");
        assert_eq!(
            serde_json::from_str::<Response>(r#"{"t":"live_work","d":{}}"#).unwrap(),
            Response::LiveWork(LiveWorkInfo::default())
        );
        assert_eq!(
            serde_json::to_string(&Response::UpdateAskRecorded).unwrap(),
            r#"{"t":"update_ask_recorded"}"#
        );
        // The trait's defaults: neither is served by a node that does not say so.
        match ask_scoped(Scope::Full, r#"{"t":"live_work"}"#).await {
            Response::Error { message } => assert!(message.contains("not reported"), "{message}"),
            other => panic!("expected an error, got {other:?}"),
        }
        match ask_scoped(Scope::Full, r#"{"t":"ask_for_update"}"#).await {
            Response::Error { message } => assert!(message.contains("not served"), "{message}"),
            other => panic!("expected an error, got {other:?}"),
        }
    }

    /// FR-156 L1 — an answer from a daemon older than FR-156 P1 carries no
    /// `tunnel_flows` and reads as none; the new field round-trips.
    #[test]
    fn live_work_without_tunnel_flows_reads_none() {
        let older = r#"{"t":"live_work","d":{"rc_sessions":1,"ssh_connections":2,"exec_runs":0,"work":0,"net_transition":false}}"#;
        match serde_json::from_str::<Response>(older).unwrap() {
            Response::LiveWork(info) => {
                assert_eq!(info.tunnel_flows, 0);
                assert_eq!((info.rc_sessions, info.ssh_connections), (1, 2));
            }
            other => panic!("expected live_work, got {other:?}"),
        }
        let info = LiveWorkInfo {
            tunnel_flows: 3,
            ..LiveWorkInfo::default()
        };
        let j = serde_json::to_string(&Response::LiveWork(info)).unwrap();
        assert!(j.contains(r#""tunnel_flows":3"#), "{j}");
        assert_eq!(
            serde_json::from_str::<Response>(&j).unwrap(),
            Response::LiveWork(info)
        );
    }

    /// FR-151 L2 — neither verb is served on the person socket: the read
    /// lists the root half's SSH connections and runs, and a person's ask
    /// recorded by a root daemon would let an update install over everything.
    #[tokio::test]
    async fn live_work_and_the_ask_are_not_on_the_person_socket() {
        assert!(!person_may(&Request::LiveWork));
        assert!(!person_may(&Request::AskForUpdate));
        for j in [r#"{"t":"live_work"}"#, r#"{"t":"ask_for_update"}"#] {
            let r = ask_scoped(SEAT, j).await;
            assert!(is_person_refusal(&r), "{j}: {r:?}");
        }
    }

    /// FR-92 — the keep-busy verbs and their answer on the wire, and a
    /// service without keep busy says why instead of failing the request.
    #[tokio::test]
    async fn keep_busy_verbs_round_trip_and_default_to_unavailable() {
        assert_eq!(
            serde_json::to_string(&Request::KeepBusyStatus).unwrap(),
            r#"{"t":"keep_busy_status"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::KeepBusyOff).unwrap(),
            r#"{"t":"keep_busy_off"}"#
        );
        let info = KeepBusyInfo {
            available: true,
            on: true,
            phase: "paused".into(),
            reason: Some("user_active".into()),
            sentence: Some("Paused: someone is using this computer.".into()),
            paused_by: Some("local".into()),
            resumes_in_ms: Some(23_000),
            pattern: "heart".into(),
            set_by: Some("Alice".into()),
            set_at_ms: Some(5),
            auto_off_at_ms: None,
        };
        let j = serde_json::to_string(&Response::KeepBusy(info.clone())).unwrap();
        let back: Response = serde_json::from_str(&j).unwrap();
        assert_eq!(back, Response::KeepBusy(info));
        // Older agents' default: unavailable, with a reason.
        match ask_scoped(Scope::Full, r#"{"t":"keep_busy_status"}"#).await {
            Response::KeepBusy(s) => {
                assert!(!s.available && !s.on);
                assert_eq!(s.reason.as_deref(), Some("unsupported"));
            }
            other => panic!("expected KeepBusy, got {other:?}"),
        }
    }

    /// FR-27 P11 — on a person-scope connection an administrative verb is
    /// refused before any handler runs, with a pointer to `sudo`; the safety
    /// surface is served; and the same verb on a full-scope connection is
    /// served as ever.
    #[tokio::test]
    async fn a_person_connection_serves_the_safety_surface_and_refuses_the_rest() {
        assert!(matches!(
            ask_scoped(SEAT, r#"{"t":"status"}"#).await,
            Response::Status(_)
        ));
        let r = ask_scoped(SEAT, r#"{"t":"route_list"}"#).await;
        assert!(is_person_refusal(&r), "{r:?}");
        assert!(
            matches!(&r, Response::Error { message } if message.contains("sudo roomler")),
            "the refusal says where to go instead: {r:?}"
        );
        let r = ask_scoped(SEAT, r#"{"t":"flows"}"#).await;
        assert!(is_person_refusal(&r), "{r:?}");
        // #2871 — the listing passes through to the state (the mock has no
        // config surface: a DIFFERENT error, so the pre-filter demonstrably
        // let it by).
        let r = ask_scoped(SEAT, r#"{"t":"config_get"}"#).await;
        assert!(!is_person_refusal(&r), "{r:?}");
        assert!(matches!(&r, Response::Error { message } if message.contains("not supported")));
        // The banner's Disconnect and the consent answer pass the allowlist
        // (a consent answer then asks the seat, #3845: its own test).
        for j in [
            r#"{"t":"rc_disconnect","d":{"session_id":"6ac95ff543d358ac1a427048"}}"#,
            r#"{"t":"consent_decide","d":{"session_id":"6ac95ff543d358ac1a427048","allow":false}}"#,
        ] {
            let r = ask_scoped(SEAT, j).await;
            assert!(!is_person_refusal(&r), "{j} must pass through: {r:?}");
        }
        // FR-97 P2g — so do the Devices page and the mesh, read-only.
        for j in [
            r#"{"t":"devices","d":{"org":"primary"}}"#,
            r#"{"t":"mesh","d":{"org":"primary"}}"#,
        ] {
            let r = ask_scoped(SEAT, j).await;
            assert!(!is_person_refusal(&r), "{j} must pass through: {r:?}");
        }
        // FR-97 P2h — the peers pass too, without the relay endpoints the
        // Mock's first peer carries; the daemon's own socket keeps them.
        match ask_scoped(SEAT, r#"{"t":"peers"}"#).await {
            Response::Peers(p) => {
                assert_eq!(p.len(), 2, "every peer, as the daemon knows them");
                assert_eq!(p[0].rtt_ms, Some(52), "the link itself is served");
                assert_eq!(p[0].relay_local, None);
                assert_eq!(p[0].relay_dst, None);
            }
            other => panic!("expected Peers on the person socket, got {other:?}"),
        }
        match ask_scoped(Scope::Full, r#"{"t":"peers"}"#).await {
            Response::Peers(p) => {
                assert_eq!(p[0].relay_local.as_deref(), Some("94.130.141.74:10850"));
                assert_eq!(p[0].relay_dst.as_deref(), Some("5.9.157.226:12728"));
            }
            other => panic!("expected Peers on the full socket, got {other:?}"),
        }
    }

    /// #3831 — a daemon whose probe has answered: [`Mock`]'s answers, with the
    /// summary its cache holds.
    struct Encodes;
    #[async_trait]
    impl LocalApiState for Encodes {
        fn status(&self) -> NodeStatus {
            Mock.status()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Vec::new()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Vec::new()
        }
        fn encoder_caps(&self) -> Option<EncoderCapsSummary> {
            Some(EncoderCapsSummary {
                state: "ready".into(),
                cells: vec![EncoderCell {
                    codec: "h264".into(),
                    backend: "vaapi".into(),
                    chroma: vec!["yuv420".into()],
                    hardware: true,
                }],
                hw_encoders: vec!["ffmpeg-h264_vaapi".into()],
                codecs: vec!["h264".into()],
                probe_ms: Some(640),
                probe_cached: true,
                denied: vec!["hevc_vaapi:yuv444".into()],
                encoder_preference: Some("auto".into()),
            })
        }
    }

    /// #3831 — on a Linux system install the companion runs as the person and
    /// reaches the root daemon over its person socket, where its encoding card
    /// read `Error`: the socket refused `encoder_caps`. The answer is the
    /// probe's cached summary and nothing else, so the person socket now
    /// serves it whole, to its person and to root, exactly as the daemon's own
    /// socket does; a verb outside the list is still refused with the `sudo`
    /// text.
    #[tokio::test]
    async fn the_person_socket_serves_the_cached_encoder_summary() {
        let want = Response::EncoderCaps(Encodes.encoder_caps().unwrap());
        let person = ClientPeer {
            uid: Some(501),
            ..ClientPeer::UNKNOWN
        };
        let root = ClientPeer {
            uid: Some(0),
            ..ClientPeer::UNKNOWN
        };
        for peer in [person.clone(), root] {
            let r =
                ask_state_scoped_as(Encodes, SEAT, peer.clone(), r#"{"t":"encoder_caps"}"#).await;
            assert!(
                !is_person_refusal(&r),
                "refused on the person socket: {r:?}"
            );
            assert_eq!(r, want, "the cached summary, whole, as {peer:?}");
        }
        let full = ask_state_scoped_as(
            Encodes,
            Scope::Full,
            ClientPeer::UNKNOWN,
            r#"{"t":"encoder_caps"}"#,
        )
        .await;
        assert_eq!(full, want, "the daemon's own socket answers the same");
        let r = ask_state_scoped_as(Encodes, SEAT, person, r#"{"t":"route_list"}"#).await;
        assert!(is_person_refusal(&r), "{r:?}");
        assert!(
            matches!(&r, Response::Error { message } if message.contains("sudo roomler")),
            "{r:?}"
        );
    }

    /// #2871 — the console person's keys are ONE table, and that table is the
    /// person socket's `ConfigSet` allowlist: every entry the dispatcher
    /// gates to the console person, exactly which of them the person socket
    /// serves, no overlap, and the device-owned gates in neither.
    #[test]
    fn the_console_person_key_table_is_the_person_sockets_allowlist() {
        // The classification, key by key, with the FR that made it so.
        let expected: &[(&str, &str, bool)] = &[
            // Console-gated on the daemon's own endpoint, and NOT the
            // person's on a root-mode install: there it is where every
            // recording on the device is saved.
            ("record_dir", "FR-85", false),
            ("record_remote_enabled", "FR-85", true),
            ("record_remote_audio", "FR-85", true),
            ("files_dir", "FR-84 D4", true),
            ("keep_busy_enabled", "FR-92", true),
            ("privacy_mode_allowed", "FR-99", true),
            ("lock_on_end", "FR-99 P3", true),
            // Console-gated on the daemon's own endpoint, and NOT the
            // person's on a root-mode install: how the device reads its
            // console's lock is the device's.
            ("lock_from_session", "FR-164", false),
            // FR-164 P2a — likewise how its lock readings wait.
            ("lock_one_flight", "FR-164", false),
            ("display_match", "FR-108", true),
            ("peer_auth", "FR-100 P1c", true),
            ("rc_clipboard", "FR-101 P2b", true),
            ("rc_files", "FR-101 P2b", true),
            ("rc_audio", "FR-101 P2b", true),
            // Console-gated on the daemon's own endpoint (an RDP guest must
            // not downgrade the device's link), and NOT the person's on a
            // root-mode install: the device's server link is not their
            // screen or session.
            ("allow_plaintext_server", "FR-101 P1b", false),
            ("external_access_enabled", "FR-52", true),
            ("external_consent_mode", "FR-52", true),
            ("external_max_permissions", "FR-52", true),
        ];
        for (key, fr, on_person_socket) in expected {
            let k = console_person_key(key).unwrap_or_else(|| panic!("{key} is console-gated"));
            assert_eq!(k.fr, *fr, "{key}");
            assert_eq!(k.person_socket.contains(key), *on_person_socket, "{key}");
            assert_eq!(person_socket_admits_key(key), *on_person_socket, "{key}");
            assert!(
                k.refusal.starts_with(AT_THE_SCREEN),
                "{key}'s refusal names the person at this device's screen: {}",
                k.refusal
            );
            // A key kept off the person socket has its entry say why.
            if !on_person_socket {
                assert!(!k.why_not_person_socket.is_empty(), "{key}: say why");
            }
        }
        // ...and an entry says why only when it does keep a key off.
        for k in CONSOLE_PERSON_KEYS {
            let kept_off = expected
                .iter()
                .any(|(key, _, on)| !on && k.keys.matches(key));
            assert_eq!(!k.why_not_person_socket.is_empty(), kept_off, "{k:?}");
        }
        // #2871 (review) — what the person socket admits is a LIST of exact
        // keys, each under the entry that console-gates it, and it is exactly
        // this one. A new key here is a security decision: is it the person
        // at the seat's own call on a ROOT install, where the setting is the
        // whole device's? Where their incoming files land and what a session
        // may take from their screen are; where every recording is saved and
        // the device's server link are not.
        let admitted: Vec<&str> = CONSOLE_PERSON_KEYS
            .iter()
            .flat_map(|k| {
                for name in k.person_socket {
                    assert!(k.keys.matches(name), "{name} is listed under its own entry");
                }
                k.person_socket.iter().copied()
            })
            .collect();
        assert_eq!(
            admitted,
            [
                "record_remote_enabled",
                "record_remote_audio",
                "files_dir",
                "keep_busy_enabled",
                "privacy_mode_allowed",
                "lock_on_end",
                "display_match",
                "peer_auth",
                "rc_clipboard",
                "rc_files",
                "rc_audio",
                "external_access_enabled",
                "external_consent_mode",
                "external_max_permissions",
            ],
            "the person-at-the-device socket's ConfigSet allowlist changed. Does the new key \
             belong to the person at the SEAT of a root-mode install (a Linux system install, \
             a Mac's root half), where it sets the whole device's value for everyone who sits \
             there after them? If not, leave it out of `person_socket`: the console gate alone \
             still keeps it the console person's on Windows and on a per-user install"
        );
        // The entries do not overlap: one decision per key.
        for key in expected.iter().map(|(k, _, _)| *k) {
            let hits = CONSOLE_PERSON_KEYS
                .iter()
                .filter(|k| k.keys.matches(key))
                .count();
            assert_eq!(hits, 1, "{key} falls under exactly one entry");
        }
        // Equality is equality (`files_dir_x` is not `files_dir`), a prefix
        // is a prefix (`record_` covers every recording key).
        assert!(console_person_key("files_dir_x").is_none());
        assert!(console_person_key("peer_auth_x").is_none());
        assert!(console_person_key("record_anything_new").is_some());
        assert!(console_person_key("external_anything_new").is_some());
        // #2871 (review) — but a prefix only RESTRICTS: a key nobody has
        // classified yet is console-gated on the daemon's own endpoint and
        // refused on the person socket (fail closed both ways), and the
        // admitted names are matched whole, as `ssh` is not `ssh-consent`.
        for key in [
            "record_anything_new",
            "external_anything_new",
            "record_",
            "external_",
            "record_dir_x",
            "external_access_enabled_x",
            "rc_files_x",
        ] {
            assert!(
                !person_socket_admits_key(key),
                "{key} must not reach the person socket by a prefix"
            );
        }
        // ⚠️ The device-owned gates are in NEITHER set: not console-gated
        // (any interactive user may set them on Windows, as before), and not
        // served by the person socket (root's on a root-mode install, pending
        // the operator's policy call on #2871). Nor is anything else.
        for key in [
            "exec_enabled",
            "ssh_enabled",
            "remote_config_enabled",
            "overlay_enabled",
            "ssh_authorized_keys",
            "ssh_account_mode",
            "auto_update",
            "auto_grant_session",
            "relay_server_enabled",
            "hive_enabled",
            "vault_enabled",
            "macos_supervise_gui_worker",
            "no_such_key",
        ] {
            assert!(
                console_person_key(key).is_none(),
                "{key} is not console-gated"
            );
            assert!(
                !person_socket_admits_key(key),
                "{key} must stay root's on the person socket"
            );
        }
    }

    /// #2871 — who may set a console person's key, by the endpoint the
    /// request came in on: the console gate's own answer on the daemon's
    /// endpoint, the socket's person (or root) on the person socket — decided
    /// here by the uid, not left to the listener (#2871's review) — and never
    /// an unknown peer.
    #[test]
    fn who_may_set_a_console_persons_key_by_endpoint() {
        let win = |s| ClientPeer {
            session_id: Some(s),
            uid: None,
            system_account: Some(false),
            ..ClientPeer::UNKNOWN
        };
        let unix = |u| ClientPeer {
            session_id: None,
            uid: Some(u),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        let full = Scope::Full;
        let person = Scope::Person { owner_uid: 501 };
        // The daemon's own endpoint: as the console gate always decided (a
        // worker in the console session, 1, on Windows).
        assert!(peer_may_set_console_key(
            &win(1),
            full,
            Some(1),
            Some(1),
            None
        ));
        assert!(
            !peer_may_set_console_key(&win(2), full, Some(1), Some(1), None),
            "an RDP session"
        );
        assert!(peer_may_set_console_key(
            &unix(501),
            full,
            None,
            None,
            Some(501)
        ));
        assert!(peer_may_set_console_key(
            &unix(0),
            full,
            None,
            None,
            Some(501)
        ));
        assert!(
            !peer_may_set_console_key(&unix(502), full, None, None, Some(501)),
            "another user"
        );
        // A root daemon's own endpoint: only root reaches it, and only root
        // passes — which is why the person at the seat of a root-mode install
        // had no path to their own keys before design A.
        assert!(peer_may_set_console_key(
            &unix(0),
            full,
            None,
            None,
            Some(0)
        ));
        assert!(!peer_may_set_console_key(
            &unix(501),
            full,
            None,
            None,
            Some(0)
        ));
        // The person socket of that root daemon: its person and root; never a
        // peer the OS said nothing about.
        assert!(peer_may_set_console_key(
            &unix(501),
            person,
            None,
            None,
            Some(0)
        ));
        assert!(peer_may_set_console_key(
            &unix(0),
            person,
            None,
            None,
            Some(0)
        ));
        assert!(!peer_may_set_console_key(
            &ClientPeer::UNKNOWN,
            person,
            None,
            None,
            Some(0)
        ));
        // #2871 (review) — and never ANOTHER account, decided here by the uid
        // the kernel read, whatever the listener did first. Before this, any
        // known uid passed on that socket: drop the listener's check and
        // another account's `ConfigSet` would have been applied.
        assert!(
            !peer_may_set_console_key(&unix(502), person, None, None, Some(0)),
            "another account on the person socket"
        );
        assert!(
            !peer_may_set_console_key(
                &unix(501),
                Scope::Person { owner_uid: 502 },
                None,
                None,
                Some(0)
            ),
            "the person a socket was made for, on another person's socket"
        );
        assert!(!peer_may_set_console_key(
            &ClientPeer::UNKNOWN,
            full,
            Some(1),
            Some(1),
            Some(0)
        ));
        // The listener's own check, for the record: the seat's person or root,
        // nobody else — so a `Some(uid)` reaching the dispatcher IS one of them.
        assert!(person_peer_ok(&unix(501), 501));
        assert!(person_peer_ok(&unix(0), 501));
        assert!(!person_peer_ok(&unix(502), 501));
        assert!(!person_peer_ok(&ClientPeer::UNKNOWN, 501));
    }

    /// #2871 — over the person socket, the person at the seat reaches the
    /// state for their own keys and is refused everything else BY NAME, with
    /// the administrator's command; an unidentified peer on that socket is
    /// refused their own keys too (fail closed); and the device-owned gates
    /// are refused whoever asks.
    #[tokio::test]
    async fn the_person_at_the_seat_sets_their_own_keys_over_the_person_socket_and_nothing_else() {
        let seat = ClientPeer {
            uid: Some(501),
            gid: Some(20),
            ..ClientPeer::UNKNOWN
        };
        // Their own keys reach the state (the mock has no config surface: a
        // DIFFERENT error, so both gates demonstrably passed).
        for line in [
            r#"{"t":"config_set","d":{"key":"record_remote_enabled","value":"true"}}"#,
            r#"{"t":"config_set","d":{"key":"files_dir"}}"#,
            r#"{"t":"config_set","d":{"key":"rc_clipboard","value":"false"}}"#,
            r#"{"t":"config_set","d":{"key":"privacy_mode_allowed","value":"true"}}"#,
            r#"{"t":"config_set","d":{"key":"external_access_enabled","value":"false"}}"#,
        ] {
            let r = ask_scoped_as(SEAT, seat.clone(), line).await;
            assert!(!is_person_refusal(&r), "{line} → {r:?}");
            assert!(!is_console_refusal(&r), "{line} → {r:?}");
            assert!(
                matches!(&r, Response::Error { message } if message.contains("not supported")),
                "{line} → {r:?}"
            );
        }
        // Everything else is refused by name, before any handler runs.
        for key in [
            "exec_enabled",
            "ssh_enabled",
            "remote_config_enabled",
            "overlay_enabled",
            "allow_plaintext_server",
            "record_dir",
            "auto_grant_session",
            "no_such_key",
        ] {
            let line = format!(r#"{{"t":"config_set","d":{{"key":"{key}","value":"true"}}}}"#);
            let r = ask_scoped_as(SEAT, seat.clone(), &line).await;
            assert!(is_person_refusal(&r), "{key} → {r:?}");
            let Response::Error { message } = &r else {
                unreachable!()
            };
            assert!(
                message.contains(&format!("`{key}`")),
                "names the key: {message}"
            );
            assert!(
                message.contains(&format!("sudo roomler config set {key} <value>")),
                "gives the administrator's command: {message}"
            );
        }
        // A peer the OS said nothing about never passes, on this socket either.
        let r = ask_scoped(
            SEAT,
            r#"{"t":"config_set","d":{"key":"record_remote_enabled","value":"true"}}"#,
        )
        .await;
        assert!(is_console_refusal(&r), "{r:?}");
        // #2871 (review) — nor does ANOTHER account, by the dispatcher's own
        // check of the uid: this connection's peer is not the person the
        // socket was made for. (The listener drops such a connection before a
        // byte is read; this holds without it.)
        let other = ClientPeer {
            uid: Some(502),
            gid: Some(20),
            ..ClientPeer::UNKNOWN
        };
        for line in [
            r#"{"t":"config_set","d":{"key":"rc_clipboard","value":"true"}}"#,
            r#"{"t":"config_set","d":{"key":"external_access_enabled","value":"true"}}"#,
            r#"{"t":"config_set","d":{"key":"peer_auth","value":"off"}}"#,
        ] {
            let r = ask_scoped_as(SEAT, other.clone(), line).await;
            assert!(is_console_refusal(&r), "{line} → {r:?}");
            assert!(
                !matches!(&r, Response::Error { message } if message.contains("not supported")),
                "{line} must not reach the state: {r:?}"
            );
        }
        // The daemon's own endpoint is unchanged: the console gate's words for
        // an unidentified peer, and no console gate on the device-owned gates.
        let r = ask(
            ClientPeer::UNKNOWN,
            r#"{"t":"config_set","d":{"key":"record_dir","value":"/tmp/x"}}"#,
        )
        .await;
        assert!(is_console_refusal(&r) && !is_person_refusal(&r), "{r:?}");
        let r = ask(
            ClientPeer::UNKNOWN,
            r#"{"t":"config_set","d":{"key":"exec_enabled","value":"true"}}"#,
        )
        .await;
        assert!(!is_console_refusal(&r) && !is_person_refusal(&r), "{r:?}");
    }

    /// #2871 (review) — [`Mock`]'s answers, with a seat that says who is at it
    /// now.
    struct SeatAt(Option<u32>);
    #[async_trait]
    impl LocalApiState for SeatAt {
        fn status(&self) -> NodeStatus {
            Mock.status()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Mock.peers()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Mock.flows()
        }
        async fn at_the_seat_now(&self, uid: u32) -> AtTheSeat {
            if self.0 == Some(uid) {
                AtTheSeat::Yes
            } else {
                AtTheSeat::No
            }
        }
        fn consent_decide(&self, session_id: &str, allow: bool) -> bool {
            Mock.consent_decide(session_id, allow)
        }
    }

    /// #3796 — a daemon that could not tell in time who is at the seat: its
    /// lookup gave no answer within its wait.
    struct SeatNotKnownYet;
    #[async_trait]
    impl LocalApiState for SeatNotKnownYet {
        fn status(&self) -> NodeStatus {
            Mock.status()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Vec::new()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Vec::new()
        }
        async fn at_the_seat_now(&self, _uid: u32) -> AtTheSeat {
            AtTheSeat::NotKnownYet
        }
        fn consent_decide(&self, session_id: &str, allow: bool) -> bool {
            Mock.consent_decide(session_id, allow)
        }
    }

    /// A daemon that does not say who is at the seat: the trait's default.
    struct NoSeat;
    #[async_trait]
    impl LocalApiState for NoSeat {
        fn status(&self) -> NodeStatus {
            Mock.status()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Vec::new()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Vec::new()
        }
    }

    /// #2871 (review) — the person socket follows the seat on a poll, so a
    /// connection can outlive its person's turn there: before a `ConfigSet`
    /// is applied, the seat is asked again. Someone else at the seat now (a
    /// user switch), nobody, or a daemon that cannot say: refused, by name and
    /// with what to do instead. Root is root. The safety surface is not asked
    /// (the poll still closes the socket within seconds).
    #[tokio::test]
    async fn a_person_who_left_the_seat_changes_nothing_over_the_person_socket() {
        let ana = ClientPeer {
            uid: Some(501),
            gid: Some(20),
            ..ClientPeer::UNKNOWN
        };
        let line = r#"{"t":"config_set","d":{"key":"rc_clipboard","value":"true"}}"#;
        // Still at the seat: the change reaches the state (the state has no
        // config surface: its own error, so the seat check passed).
        let r = ask_state_scoped_as(SeatAt(Some(501)), SEAT, ana.clone(), line).await;
        assert!(
            matches!(&r, Response::Error { message } if message.contains("not supported")),
            "{r:?}"
        );
        // bob switched in, the login screen is up, or the daemon cannot say.
        for (state_seat, what) in [(Some(502), "another person"), (None, "nobody")] {
            let r = ask_state_scoped_as(SeatAt(state_seat), SEAT, ana.clone(), line).await;
            let Response::Error { message } = &r else {
                panic!("{what} at the seat: {r:?}")
            };
            assert!(
                message.contains("`rc_clipboard` was not changed"),
                "{what}: {message}"
            );
            assert!(message.contains("person-at-the-device socket"), "{message}");
            assert!(
                message.contains("sudo roomler config set rc_clipboard <value>"),
                "{message}"
            );
        }
        let r = ask_state_scoped_as(NoSeat, SEAT, ana.clone(), line).await;
        assert!(
            matches!(&r, Response::Error { message } if message.contains("was not changed")),
            "the trait's default is no: {r:?}"
        );
        // Root on the person socket is not asked: root sets these anywhere.
        let root = ClientPeer {
            uid: Some(0),
            gid: Some(0),
            ..ClientPeer::UNKNOWN
        };
        let r = ask_state_scoped_as(SeatAt(None), SEAT, root, line).await;
        assert!(
            matches!(&r, Response::Error { message } if message.contains("not supported")),
            "{r:?}"
        );
        // The daemon's own endpoint never asks the seat.
        let r = ask_state_scoped_as(SeatAt(None), Scope::Full, ana.clone(), line).await;
        assert!(!matches!(&r, Response::Error { message } if message.contains("was not changed")));
        // And the safety surface is served without asking.
        let r = ask_state_scoped_as(SeatAt(None), SEAT, ana, r#"{"t":"status"}"#).await;
        assert!(matches!(r, Response::Status(_)), "{r:?}");
    }

    /// #3796 — a daemon that cannot tell in time who is at the seat (its
    /// lookup of logind gave no answer within its wait) refuses a `ConfigSet`
    /// over the person socket with the try-again text, in the words a read or
    /// a received file gets then (#3711: a timeout refuses). Never "the seat
    /// changed": the person may well still be there. Root, the daemon's own
    /// endpoint and the safety surface are not asked.
    #[tokio::test]
    async fn a_seat_not_known_in_time_refuses_a_person_socket_set_with_try_again() {
        let ana = ClientPeer {
            uid: Some(501),
            gid: Some(20),
            ..ClientPeer::UNKNOWN
        };
        let line = r#"{"t":"config_set","d":{"key":"rc_clipboard","value":"off"}}"#;
        let r = ask_state_scoped_as(SeatNotKnownYet, SEAT, ana.clone(), line).await;
        let Response::Error { message } = &r else {
            panic!("a set with no answer in time: {r:?}")
        };
        assert_eq!(
            message,
            "Could not tell who is signed in at this computer's screen. Try again."
        );
        assert_eq!(message, CANNOT_TELL_WHO_IS_AT_THE_SCREEN);
        // Root on the person socket is not asked: the change reaches the state
        // (which has no config surface: its own error).
        let root = ClientPeer {
            uid: Some(0),
            gid: Some(0),
            ..ClientPeer::UNKNOWN
        };
        let r = ask_state_scoped_as(SeatNotKnownYet, SEAT, root, line).await;
        assert!(
            matches!(&r, Response::Error { message } if message.contains("not supported")),
            "{r:?}"
        );
        // The daemon's own endpoint never asks the seat.
        let r = ask_state_scoped_as(SeatNotKnownYet, Scope::Full, ana.clone(), line).await;
        assert!(
            !matches!(&r, Response::Error { message } if message == CANNOT_TELL_WHO_IS_AT_THE_SCREEN),
            "{r:?}"
        );
        // And the safety surface is served without asking.
        let r = ask_state_scoped_as(SeatNotKnownYet, SEAT, ana, r#"{"t":"status"}"#).await;
        assert!(matches!(r, Response::Status(_)), "{r:?}");
    }

    /// #3845 — a consent answer over the person socket lets its sender see
    /// and control this screen, so the seat is asked again first, as before a
    /// `ConfigSet`: from the person at the seat it is taken; from someone who
    /// left, or with nobody there, it is refused in words; with no answer in
    /// time, with the try-again text, a deny as much as an approval. Root and
    /// the daemon's own endpoint are not asked.
    #[tokio::test]
    async fn a_consent_answer_over_the_person_socket_comes_from_whoever_is_at_the_seat_now() {
        let ana = ClientPeer {
            uid: Some(501),
            gid: Some(20),
            ..ClientPeer::UNKNOWN
        };
        let approve = r#"{"t":"consent_decide","d":{"session_id":"sess-1","allow":true}}"#;
        let deny = r#"{"t":"consent_decide","d":{"session_id":"sess-1","allow":false}}"#;
        let r = ask_state_scoped_as(SeatAt(Some(501)), SEAT, ana.clone(), approve).await;
        assert_eq!(
            r,
            Response::ConsentDecided { ok: true },
            "the person at the seat"
        );
        for (at_seat, what) in [(Some(502), "another person"), (None, "nobody")] {
            let r = ask_state_scoped_as(SeatAt(at_seat), SEAT, ana.clone(), approve).await;
            let Response::Error { message } = &r else {
                panic!("{what} at the seat: {r:?}")
            };
            assert!(message.contains("was not taken"), "{what}: {message}");
            assert!(
                message.contains("not this account right now"),
                "{what}: {message}"
            );
        }
        let try_again = Response::Error {
            message: CANNOT_TELL_WHO_IS_AT_THE_SCREEN.into(),
        };
        for line in [approve, deny] {
            let r = ask_state_scoped_as(SeatNotKnownYet, SEAT, ana.clone(), line).await;
            assert_eq!(r, try_again, "{line}");
        }
        // Root on the person socket is not asked.
        let root = ClientPeer {
            uid: Some(0),
            gid: Some(0),
            ..ClientPeer::UNKNOWN
        };
        let r = ask_state_scoped_as(SeatNotKnownYet, SEAT, root, approve).await;
        assert_eq!(r, Response::ConsentDecided { ok: true });
        // The daemon's own endpoint never asks the seat. It takes a consent
        // answer only from the person at the screen it shows, SYSTEM or an
        // elevated administrator (`peer_may_decide_for_the_screen`), so `ana`
        // asks there as an elevated administrator: a peer it identifies on
        // every OS.
        let ana_elevated = ClientPeer {
            elevated: Some(true),
            ..ana
        };
        let r = ask_state_scoped_as(SeatNotKnownYet, Scope::Full, ana_elevated, approve).await;
        assert_eq!(r, Response::ConsentDecided { ok: true });
    }

    /// #3864 — a daemon whose consent questions are another process's, as a
    /// one-row Mac's worker's are the root half's: its own list is empty and
    /// it takes no answer itself, while its views list the question and pass
    /// the other process's verdict on, a refusal in its own words.
    struct Relaying;
    #[async_trait]
    impl LocalApiState for Relaying {
        fn status(&self) -> NodeStatus {
            Mock.status()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Vec::new()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Vec::new()
        }
        async fn at_the_seat_now(&self, uid: u32) -> AtTheSeat {
            if uid == 501 {
                AtTheSeat::Yes
            } else {
                AtTheSeat::No
            }
        }
        fn consent_pending(&self) -> Vec<ConsentRequest> {
            Vec::new()
        }
        fn consent_decide(&self, _session_id: &str, _allow: bool) -> bool {
            false
        }
        async fn consent_pending_view(&self) -> Vec<ConsentRequest> {
            vec![ConsentRequest {
                session_id: "c3".into(),
                controller_name: "Alice".into(),
                permissions: "VIEW".into(),
                timeout_secs: 30,
                kind: "rc".into(),
                detail: String::new(),
                expires_at_ms: 0,
                surface: "companion".into(),
                org: String::new(),
            }]
        }
        async fn consent_decide_view(&self, session_id: &str, allow: bool) -> Response {
            if session_id == "c3" && allow {
                Response::ConsentDecided { ok: true }
            } else {
                Response::Error {
                    message: "refused by the process that asked".into(),
                }
            }
        }
    }

    /// #3864 — a list and an answer are the daemon's views
    /// ([`LocalApiState::consent_pending_view`],
    /// [`LocalApiState::consent_decide_view`]) on the daemon's own endpoint
    /// and on the person socket alike, so a one-row Mac's worker can serve
    /// the root half's questions on the socket its person's app dials. The
    /// gates still come first: a peer the endpoint does not admit, or someone
    /// who is not at the seat now, is refused before the view is asked.
    ///
    /// Red before #3864: both verbs were the sync dispatch's (`handle`), which
    /// read the daemon's own lists, so the question was never listed and its
    /// answer never taken.
    #[tokio::test]
    async fn the_consent_verbs_are_answered_by_the_daemons_views() {
        let ana = ClientPeer {
            uid: Some(501),
            gid: Some(20),
            ..ClientPeer::UNKNOWN
        };
        // The daemon's own endpoint admits an answer from an elevated
        // administrator on every OS (`peer_may_decide_for_the_screen`).
        let ana_elevated = ClientPeer {
            elevated: Some(true),
            ..ana.clone()
        };
        let list = r#"{"t":"consent_pending"}"#;
        let approve = r#"{"t":"consent_decide","d":{"session_id":"c3","allow":true}}"#;
        let deny = r#"{"t":"consent_decide","d":{"session_id":"c3","allow":false}}"#;
        for (scope, peer, what) in [
            (Scope::Full, ana_elevated, "the daemon's own endpoint"),
            (SEAT, ana.clone(), "the person socket"),
        ] {
            let r = ask_state_scoped_as(Relaying, scope, peer.clone(), list).await;
            assert!(
                matches!(&r, Response::ConsentPending(v) if v.len() == 1 && v[0].session_id == "c3"),
                "{what}: {r:?}"
            );
            let r = ask_state_scoped_as(Relaying, scope, peer.clone(), approve).await;
            assert_eq!(r, Response::ConsentDecided { ok: true }, "{what}");
            let r = ask_state_scoped_as(Relaying, scope, peer, deny).await;
            assert_eq!(
                r,
                Response::Error {
                    message: "refused by the process that asked".into()
                },
                "{what}: a refusal passes through in its own words"
            );
        }
        // The gates come first. On the person socket, someone who is not at
        // the seat now; on the daemon's own endpoint, a peer it cannot read.
        let bob = ClientPeer {
            uid: Some(502),
            ..ana.clone()
        };
        let r = ask_state_scoped_as(Relaying, SEAT, bob, approve).await;
        assert!(
            matches!(&r, Response::Error { message } if message.contains("was not taken")),
            "{r:?}"
        );
        let r = ask_state_scoped_as(Relaying, Scope::Full, ClientPeer::UNKNOWN, approve).await;
        assert!(
            matches!(&r, Response::Error { message } if message.contains("This caller is none of those")),
            "{r:?}"
        );
    }

    /// #3967 — a daemon that takes a relay announcement, as a two-row Mac's
    /// root half does, and writes down each one it takes and how it ends.
    #[derive(Clone, Default)]
    struct TakesRelays {
        log: Arc<std::sync::Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl LocalApiState for TakesRelays {
        fn status(&self) -> NodeStatus {
            Mock.status()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Vec::new()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Vec::new()
        }
        fn consent_relaying(&self, uid: u32) -> Option<HeldForTheConnection> {
            self.log.lock().unwrap().push(format!("taken {uid}"));
            let log = self.log.clone();
            Some(HeldForTheConnection::new(move |how| {
                log.lock().unwrap().push(format!("ended {uid} {how:?}"));
            }))
        }
    }

    /// One connection `state` serves for `peer` under `scope`, asked line by
    /// line, as a client that keeps it open between its requests.
    struct HeldOpen {
        wr: tokio::io::WriteHalf<tokio::io::DuplexStream>,
        lines: tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        served: tokio::task::JoinHandle<std::io::Result<()>>,
    }

    impl HeldOpen {
        fn open<S: LocalApiState + 'static>(state: S, scope: Scope, peer: ClientPeer) -> Self {
            let (client, server) = tokio::io::duplex(4096);
            let served =
                tokio::spawn(
                    async move { serve_connection_scoped(server, &state, peer, scope).await },
                );
            let (rd, wr) = tokio::io::split(client);
            Self {
                wr,
                lines: tokio::io::BufReader::new(rd).lines(),
                served,
            }
        }

        async fn ask(&mut self, line: &str) -> Response {
            self.wr
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
            let answer = self.lines.next_line().await.unwrap().unwrap();
            serde_json::from_str(&answer).unwrap()
        }

        /// The client closes its end, and the daemon's loop finishes.
        async fn close(self) {
            drop(self.wr);
            drop(self.lines);
            self.served.await.unwrap().unwrap();
        }
    }

    /// #3967 — a two-row Mac's per-user half says `consent_relaying` over the
    /// root half's person socket, and the root half takes it from that
    /// socket's own person for exactly as long as the connection stays open:
    /// until the per-user half closes it (it stopped, or restarted), or until
    /// the listener stops serving it (the seat changed: `serve_person_listener`
    /// aborts every connection it holds). One connection holds one, however
    /// often it says so. Nobody else is taken: not root, not another account,
    /// not a caller on the daemon's own endpoint. A daemon that does not take
    /// it refuses it, and keeps the connection open for the next request, as
    /// an older daemon does with a verb it does not know.
    ///
    /// Red before #3967: the person socket refused the verb.
    #[tokio::test]
    async fn a_relay_announcement_is_held_for_its_connections_life() {
        let ana = ClientPeer {
            uid: Some(501),
            gid: Some(20),
            ..ClientPeer::UNKNOWN
        };
        let say = r#"{"t":"consent_relaying"}"#;
        let list = r#"{"t":"consent_pending"}"#;

        // Taken, and the per-user half closes the connection.
        let state = TakesRelays::default();
        let log = state.log.clone();
        let mut conn = HeldOpen::open(state, SEAT, ana.clone());
        assert_eq!(conn.ask(say).await, Response::ConsentRelayingTaken);
        assert_eq!(
            conn.ask(say).await,
            Response::ConsentRelayingTaken,
            "said again"
        );
        assert!(
            matches!(conn.ask(list).await, Response::ConsentPending(_)),
            "the connection serves its next request"
        );
        assert_eq!(
            *log.lock().unwrap(),
            ["taken 501"],
            "one held, while it is open"
        );
        conn.close().await;
        assert_eq!(
            *log.lock().unwrap(),
            ["taken 501", "ended 501 ClosedByThePeer"]
        );

        // Taken, and the listener stops serving it.
        let state = TakesRelays::default();
        let log = state.log.clone();
        let mut conn = HeldOpen::open(state, SEAT, ana.clone());
        assert_eq!(conn.ask(say).await, Response::ConsentRelayingTaken);
        conn.served.abort();
        let _ = (&mut conn.served).await;
        assert_eq!(*log.lock().unwrap(), ["taken 501", "ended 501 Dropped"]);

        // Refused, and nothing is held: root and another account on the
        // person socket, and a caller on the daemon's own endpoint.
        let root = ClientPeer {
            uid: Some(0),
            ..ana.clone()
        };
        let bob = ClientPeer {
            uid: Some(502),
            ..ana.clone()
        };
        let ana_elevated = ClientPeer {
            elevated: Some(true),
            ..ana.clone()
        };
        for (scope, peer, what) in [
            (SEAT, root, "root on the person socket"),
            (SEAT, bob, "another account on the person socket"),
            (Scope::Full, ana_elevated, "the daemon's own endpoint"),
        ] {
            let state = TakesRelays::default();
            let log = state.log.clone();
            let r = ask_state_scoped_as(state, scope, peer, say).await;
            assert!(matches!(r, Response::Error { .. }), "{what}: {r:?}");
            assert!(log.lock().unwrap().is_empty(), "{what}: nothing is held");
        }

        // A daemon that does not take it refuses it, and the connection
        // serves its next request.
        let mut conn = HeldOpen::open(Mock, SEAT, ana);
        assert!(matches!(conn.ask(say).await, Response::Error { .. }));
        assert!(matches!(conn.ask(list).await, Response::ConsentPending(_)));
        conn.close().await;
    }

    /// A daemon that counts the consent answers and the Disconnects that
    /// reach it, and takes every one.
    #[derive(Clone, Default)]
    struct Counting {
        decided: Arc<std::sync::atomic::AtomicUsize>,
        ended: Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait]
    impl LocalApiState for Counting {
        fn status(&self) -> NodeStatus {
            Mock.status()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Vec::new()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Vec::new()
        }
        fn consent_decide(&self, _session_id: &str, _allow: bool) -> bool {
            self.decided
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        }
        fn rc_disconnect(&self, _session_id: &str) -> bool {
            self.ended.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            true
        }
    }

    impl Counting {
        fn decided(&self) -> usize {
            self.decided.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn ended(&self) -> usize {
            self.ended.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// Who may answer a consent prompt or end a live session over the
    /// daemon's own endpoint: the person at the screen the daemon shows,
    /// SYSTEM, or an administrator who elevated. On Windows that screen is the
    /// daemon's own session, and only a daemon in session 0 (the service host)
    /// takes the console's; with neither known, only SYSTEM and an elevated
    /// administrator. On Unix it is the daemon's own account or root, as its
    /// owner-only socket admits.
    #[test]
    fn the_screen_decision_table() {
        let decide = peer_may_decide_for_the_screen;
        // A Windows person's process, read from its token.
        let win = |s: u32| ClientPeer {
            session_id: Some(s),
            system_account: Some(false),
            sid: Some("S-1-5-21-1-2-3-1001".into()),
            elevated: Some(false),
            ..ClientPeer::UNKNOWN
        };
        let elevated = |s: u32| ClientPeer {
            sid: Some("S-1-5-21-1-2-3-500".into()),
            elevated: Some(true),
            ..win(s)
        };
        let system = |s: u32| ClientPeer {
            system_account: Some(true),
            sid: Some("S-1-5-18".into()),
            elevated: Some(true),
            ..win(s)
        };
        let unix = |u: u32| ClientPeer {
            uid: Some(u),
            gid: Some(u),
            ..ClientPeer::UNKNOWN
        };

        // A machine-wide install: the worker runs in the console session (1).
        assert!(
            decide(&win(1), Some(1), Some(1), None),
            "the console person"
        );
        assert!(
            !decide(&win(2), Some(1), Some(1), None),
            "another signed-in account: a switched-away user, an RDP session"
        );
        assert!(
            decide(&elevated(2), Some(1), Some(1), None),
            "an elevated administrator, from any session"
        );
        assert!(decide(&system(0), Some(1), Some(1), None), "SYSTEM");
        assert!(
            decide(&system(1), Some(1), Some(1), None),
            "SYSTEM in the console session"
        );

        // A per-user install whose person works over RDP: the daemon runs in
        // that RDP session (3), and its screen is the one it shows.
        assert!(
            decide(&win(3), Some(1), Some(3), None),
            "the person in the RDP session the daemon shows"
        );
        assert!(
            !decide(&win(1), Some(1), Some(3), None),
            "the person at the console is someone else"
        );
        assert!(
            decide(&elevated(1), Some(1), Some(3), None),
            "an elevated administrator"
        );
        assert!(decide(&system(0), Some(1), Some(3), None), "SYSTEM");

        // A daemon in session 0, the service host: the console session.
        assert!(decide(&win(1), Some(1), Some(0), None));
        assert!(
            !decide(&win(0), Some(1), Some(0), None),
            "session 0 is never a person's"
        );
        assert!(!decide(&win(2), Some(1), Some(0), None));

        // No console session, or a daemon whose own session could not be
        // read: nobody but SYSTEM and an elevated administrator.
        for (console, own) in [(None, Some(0)), (Some(1), None), (None, None)] {
            for s in [0, 1, 2] {
                assert!(
                    !decide(&win(s), console, own, None),
                    "{console:?} {own:?} {s}"
                );
            }
            assert!(
                decide(&system(0), console, own, None),
                "{console:?} {own:?}"
            );
            assert!(
                decide(&elevated(1), console, own, None),
                "{console:?} {own:?}"
            );
        }

        // SYSTEM by its own account: LocalService and NetworkService are
        // service accounts, not SYSTEM.
        for sid in ["S-1-5-19", "S-1-5-20"] {
            let service = ClientPeer {
                sid: Some(sid.into()),
                elevated: Some(false),
                ..system(0)
            };
            assert!(!decide(&service, Some(1), Some(1), None), "{sid}");
        }
        // A Windows peer whose session or account could not be read.
        let no_session = ClientPeer {
            session_id: None,
            ..win(1)
        };
        assert!(!decide(&no_session, Some(1), Some(1), None));
        let no_account = ClientPeer {
            session_id: Some(2),
            ..ClientPeer::UNKNOWN
        };
        assert!(!decide(&no_account, Some(1), Some(1), None));

        // Unix: the daemon's own account, or root.
        assert!(decide(&unix(1000), None, None, Some(1000)));
        assert!(decide(&unix(0), None, None, Some(1000)), "root");
        assert!(!decide(&unix(1001), None, None, Some(1000)));
        assert!(!decide(&unix(1000), None, None, None));

        // Unknown: never.
        for (console, own, uid) in [
            (Some(1), Some(1), None),
            (None, None, Some(1000)),
            (None, None, None),
        ] {
            assert!(!decide(&ClientPeer::UNKNOWN, console, own, uid));
        }

        // The screen's session alone.
        assert_eq!(screen_session(Some(3), Some(1)), Some(3), "its own");
        assert_eq!(screen_session(Some(0), Some(1)), Some(1), "the console's");
        assert_eq!(screen_session(Some(0), None), None);
        assert_eq!(screen_session(Some(0), Some(0)), None);
        assert_eq!(screen_session(None, Some(1)), None, "fails closed");
    }

    /// Over the daemon's own endpoint a consent answer, an approval or a
    /// denial, and a Disconnect come from the person at the screen it shows,
    /// SYSTEM or an elevated administrator. Another signed-in account, and a
    /// peer the endpoint could not identify, are refused in words, and nothing
    /// reaches the daemon. The person socket keeps its own rule (#3845).
    #[tokio::test]
    async fn a_consent_answer_or_a_disconnect_on_the_daemons_own_endpoint_comes_from_the_screens_person()
     {
        let approve = r#"{"t":"consent_decide","d":{"session_id":"sess-1","allow":true}}"#;
        let deny = r#"{"t":"consent_decide","d":{"session_id":"sess-1","allow":false}}"#;
        let end = r#"{"t":"rc_disconnect","d":{"session_id":"6ac95ff543d358ac1a427048"}}"#;
        // A session that is neither this process's nor the console's.
        let other = [own_session_id(), console_session_id()]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(0)
            + 1;
        let another_session = ClientPeer {
            session_id: Some(other),
            system_account: Some(false),
            sid: Some("S-1-5-21-1-2-3-1002".into()),
            elevated: Some(false),
            ..ClientPeer::UNKNOWN
        };
        let stranger = if own_uid() == Some(4242) { 4243 } else { 4242 };
        let another_account = ClientPeer {
            uid: Some(stranger),
            gid: Some(stranger),
            ..ClientPeer::UNKNOWN
        };
        for (who, peer) in [
            ("another session", another_session.clone()),
            ("another account", another_account),
            ("a peer nobody could identify", ClientPeer::UNKNOWN),
        ] {
            let state = Counting::default();
            for line in [approve, deny] {
                let r = ask_state_scoped_as(state.clone(), Scope::Full, peer.clone(), line).await;
                assert!(
                    matches!(&r, Response::Error { message } if message.starts_with("The answer was not taken")),
                    "{who}: {line} → {r:?}"
                );
            }
            let r = ask_state_scoped_as(state.clone(), Scope::Full, peer, end).await;
            assert!(
                matches!(&r, Response::Error { message } if message.starts_with("The session was not ended")),
                "{who}: {r:?}"
            );
            assert_eq!(state.decided(), 0, "{who}: nothing was decided");
            assert_eq!(state.ended(), 0, "{who}: nothing was ended");
        }

        let mut admitted = vec![
            (
                "SYSTEM",
                ClientPeer {
                    session_id: Some(0),
                    system_account: Some(true),
                    sid: Some(SYSTEM_SID.into()),
                    elevated: Some(true),
                    ..ClientPeer::UNKNOWN
                },
            ),
            (
                "an elevated administrator in another session",
                ClientPeer {
                    sid: Some("S-1-5-21-1-2-3-500".into()),
                    elevated: Some(true),
                    ..another_session
                },
            ),
        ];
        // The person at the screen this daemon shows, as the OS reads this
        // process: on Windows the screen's session (its own, or the
        // console's from session 0); on Unix this account.
        let screen = screen_session(own_session_id(), console_session_id());
        if cfg!(unix) || screen.is_some() {
            admitted.push((
                "the person at the screen",
                ClientPeer {
                    session_id: screen,
                    uid: own_uid(),
                    system_account: Some(false),
                    elevated: Some(false),
                    ..ClientPeer::UNKNOWN
                },
            ));
        }
        if cfg!(unix) {
            admitted.push((
                "root",
                ClientPeer {
                    uid: Some(0),
                    gid: Some(0),
                    ..ClientPeer::UNKNOWN
                },
            ));
        }
        for (who, peer) in admitted {
            let state = Counting::default();
            for line in [approve, deny] {
                let r = ask_state_scoped_as(state.clone(), Scope::Full, peer.clone(), line).await;
                assert_eq!(r, Response::ConsentDecided { ok: true }, "{who}: {line}");
            }
            let r = ask_state_scoped_as(state.clone(), Scope::Full, peer, end).await;
            assert_eq!(r, Response::RcDisconnected { ok: true }, "{who}");
            assert_eq!((state.decided(), state.ended()), (2, 1), "{who}");
        }

        // The person socket keeps #3845's rule: the person at the seat answers
        // there and ends a session there, with no Windows identity at all.
        let ana = ClientPeer {
            uid: Some(501),
            gid: Some(20),
            ..ClientPeer::UNKNOWN
        };
        let r = ask_state_scoped_as(SeatAt(Some(501)), SEAT, ana.clone(), approve).await;
        assert_eq!(r, Response::ConsentDecided { ok: true });
        let state = Counting::default();
        let r = ask_state_scoped_as(state.clone(), SEAT, ana, end).await;
        assert_eq!(r, Response::RcDisconnected { ok: true });
        assert_eq!(state.ended(), 1);
    }

    /// The tray and the CLI as the pipe reads them: a client of this process,
    /// read from the OS at accept (its session, and its account from its
    /// token), answers a consent prompt and ends a session over a real pipe.
    /// It is admitted wherever this test runs as a person runs a tray or a
    /// CLI: in an interactive session, which is this daemon's own screen
    /// here, or elevated (a CI runner).
    #[cfg(windows)]
    #[tokio::test]
    async fn a_client_at_the_screen_answers_and_ends_a_session_over_a_real_pipe() {
        use std::os::windows::io::AsRawHandle;
        use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
        let pipe = format!(r"\\.\pipe\roomler-test-screen-{}", std::process::id());
        let server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe)
            .unwrap();
        let client = ClientOptions::new().open(&pipe).unwrap();
        server.connect().await.unwrap();
        let peer = pipe_client_peer(server.as_raw_handle());
        let interactive = own_session_id().is_some_and(|s| s != 0);
        if !interactive && peer.elevated != Some(true) {
            eprintln!("skipped: this process runs in session 0, not elevated: {peer:?}");
            return;
        }
        assert_eq!(peer.session_id, own_session_id(), "{peer:?}");
        let state = Counting::default();
        let st = state.clone();
        let served = tokio::spawn(async move { serve_connection_as(server, &st, peer).await });
        let (rd, mut wr) = tokio::io::split(client);
        let mut lines = tokio::io::BufReader::new(rd).lines();
        for (line, want) in [
            (
                r#"{"t":"consent_decide","d":{"session_id":"sess-1","allow":true}}"#,
                Response::ConsentDecided { ok: true },
            ),
            (
                r#"{"t":"rc_disconnect","d":{"session_id":"6ac95ff543d358ac1a427048"}}"#,
                Response::RcDisconnected { ok: true },
            ),
        ] {
            wr.write_all(format!("{line}\n").as_bytes()).await.unwrap();
            let got = lines.next_line().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Response>(&got).unwrap(),
                want,
                "{line}"
            );
        }
        drop(wr);
        drop(lines);
        served.await.unwrap().unwrap();
        assert_eq!((state.decided(), state.ended()), (1, 1));
    }

    /// #2871 — the person's view of a configuration listing marks every key
    /// the person socket will not set `root_only` and leaves the console
    /// person's own keys unmarked; the daemon's own endpoint marks nothing.
    #[test]
    fn the_person_view_marks_every_key_the_person_socket_will_not_set() {
        let entry = |key: &str| ConfigEntry {
            key: key.into(),
            value: Some("x".into()),
            kind: "string".into(),
            restart_required: true,
            description: String::new(),
            group: "access".into(),
            group_label: String::new(),
            tier: "standard".into(),
            default: None,
            read_only: None,
        };
        let listing = vec![
            entry("exec_enabled"),
            entry("record_dir"),
            entry("record_remote_enabled"),
            entry("overlay_enabled"),
            entry("files_dir"),
            entry("allow_plaintext_server"),
            entry("external_access_enabled"),
            entry("ssh_enabled"),
        ];
        let Response::ConfigEntries(seen) = person_view(Response::ConfigEntries(listing.clone()))
        else {
            panic!("a listing stays a listing");
        };
        let marked: Vec<&str> = seen
            .iter()
            .filter(|e| e.read_only.as_deref() == Some(READ_ONLY_ROOT_ONLY))
            .map(|e| e.key.as_str())
            .collect();
        assert_eq!(
            marked,
            [
                "exec_enabled",
                "record_dir",
                "overlay_enabled",
                "allow_plaintext_server",
                "ssh_enabled"
            ]
        );
        assert!(
            seen.iter()
                .filter(|e| e.read_only.is_none())
                .all(|e| person_socket_admits_key(&e.key)),
            "an unmarked key is one the person socket sets"
        );
        // Values stay: the surface carries no secret, and the companion shows
        // the gates' state read-only.
        assert!(seen.iter().all(|e| e.value.as_deref() == Some("x")));
        // The marks are the person view's alone: `handle` on the daemon's own
        // endpoint never adds one (the listing above is what it would serve).
        assert!(listing.iter().all(|e| e.read_only.is_none()));
        // Any other answer passes untouched.
        let updated = Response::ConfigUpdated {
            entry: entry("record_dir"),
        };
        assert_eq!(person_view(updated.clone()), updated);
    }

    /// FR-85 P2e — who may start, stop or delete a recording. The daemon's own
    /// endpoints keep the console gate. On a system install's person socket
    /// that gate can never pass: it compares the peer with the daemon, which
    /// is root, and the person is not root.
    #[test]
    fn the_recording_decision_table() {
        let unix = |u| ClientPeer {
            uid: Some(u),
            ..ClientPeer::UNKNOWN
        };
        let win = |s| ClientPeer {
            session_id: Some(s),
            ..ClientPeer::UNKNOWN
        };
        let full = Scope::Full;
        let person = Scope::Person { owner_uid: 1000 };
        // The person at the seat of a system install, on their own socket.
        assert!(peer_may_record(&unix(1000), person, None, None, Some(0)));
        assert!(
            !peer_is_console_user(&unix(1000), None, None, Some(0)),
            "the gate this one widens"
        );
        // Another account is not the seat's person, even on the socket made
        // for one (#2871's review: the uid is checked here, not only by the
        // listener).
        assert!(!peer_may_record(&unix(1001), person, None, None, Some(0)));
        // Root passes there as it does on its own socket.
        assert!(peer_may_record(&unix(0), person, None, None, Some(0)));
        // The daemon's own endpoints: nothing moved. A root daemon's socket
        // refuses anyone else, and a per-user daemon's serves its owner.
        assert!(peer_may_record(&unix(0), full, None, None, Some(0)));
        assert!(!peer_may_record(&unix(1000), full, None, None, Some(0)));
        assert!(peer_may_record(&unix(501), full, None, None, Some(501)));
        assert!(!peer_may_record(&unix(502), full, None, None, Some(501)));
        // Windows, a worker in the console session: that session, RDP refused.
        assert!(peer_may_record(&win(1), full, Some(1), Some(1), None));
        assert!(!peer_may_record(&win(2), full, Some(1), Some(1), None));
        // Fail closed.
        for scope in [full, person] {
            assert!(!peer_may_record(
                &ClientPeer::UNKNOWN,
                scope,
                Some(1),
                Some(1),
                Some(0)
            ));
        }
    }

    /// FR-85 P2e — the person at a system install's seat works their own
    /// recordings on their own socket, past both gates, and a peer the listener
    /// could not name still is not them.
    #[tokio::test]
    async fn the_person_at_the_seat_records_on_their_own_socket() {
        let person = || ClientPeer {
            uid: Some(1000),
            ..ClientPeer::UNKNOWN
        };
        let seat = Scope::Person { owner_uid: 1000 };
        for line in [
            r#"{"t":"record_start","d":{}}"#,
            r#"{"t":"record_stop"}"#,
            r#"{"t":"recording_delete","d":{"name":"x.mp4"}}"#,
        ] {
            let r = ask_scoped_as(seat, person(), line).await;
            assert!(!is_person_refusal(&r), "{line} → {r:?}");
            assert!(!is_console_refusal(&r), "{line} → {r:?}");
            let r = ask_scoped_as(seat, ClientPeer::UNKNOWN, line).await;
            assert!(is_console_refusal(&r), "{line} → {r:?}");
        }
        let r = ask_scoped_as(seat, person(), r#"{"t":"recordings_list"}"#).await;
        assert!(!is_person_refusal(&r), "{r:?}");
    }

    /// FR-97 P2h — the person's view of the peers keeps the link and drops
    /// every endpoint and diagnostic; any other answer passes untouched.
    #[test]
    fn person_view_keeps_the_link_and_drops_the_endpoints() {
        let mut p = Mock.peers().remove(0);
        p.relay_kind = Some("derp".into());
        p.relay_transport = Some("tcp".into());
        p.relay_server = Some("derp.example:443".into());
        p.why = Some(PeerWhy {
            tiers: Vec::new(),
            relayed_instead_s: Some(30),
            relayed_instead_strikes: 1,
            forced_derp_s: None,
            probing: Some("198.51.100.7:41641".into()),
        });
        p.probes = vec![PathProbe {
            dst: "198.51.100.7:41641".into(),
            loss: Some(0.0),
            rtt_ms: Some(12.0),
            rtt_p95_ms: None,
            rtt_max_ms: None,
        }];
        p.debug = Some(PeerCarrierDebug {
            tier: "direct".into(),
            initiated: true,
            hs_done: true,
            local: Some("192.0.2.10:41641".into()),
            dst: Some("198.51.100.7:41641".into()),
            tx: 1,
            rx: 1,
            last_rx_age_s: 0,
            relay_kind: None,
            rx_denied: 0,
            rx_denied_noroute: 0,
        });
        // #4367 — a peer kept through the root half's control-socket outage.
        p.control_down = Some(ControlDown {
            since_ms: Some(1_764_000_000_000),
        });
        let Response::Peers(out) = person_view(Response::Peers(vec![p.clone()])) else {
            panic!("a Peers answer stays a Peers answer");
        };
        let q = &out[0];
        assert_eq!(
            (
                q.relay_local.as_deref(),
                q.relay_dst.as_deref(),
                q.relay_server.as_deref()
            ),
            (None, None, None)
        );
        assert!(q.debug.is_none() && q.why.is_none() && q.probes.is_empty());
        assert_eq!(q.node_id, p.node_id);
        assert_eq!(q.online, p.online);
        assert_eq!(q.rtt_ms, p.rtt_ms);
        assert_eq!(q.relay_kind.as_deref(), Some("derp"));
        assert_eq!(q.relay_transport.as_deref(), Some("tcp"));
        assert_eq!(
            q.control_down, p.control_down,
            "the mark crosses the person socket: it says how old the list is"
        );
        let status = Response::Status(Box::new(Mock.status()));
        assert_eq!(person_view(status.clone()), status);
    }

    /// FR-97 P2g — the Mac person socket's directory must be a real
    /// directory, root's, and writable by nobody else, or root's bind-then-
    /// chown there could be raced.
    #[test]
    fn a_mac_person_socket_dir_is_root_only() {
        assert!(root_only_dir(true, false, 0, 0o40755));
        assert!(root_only_dir(true, false, 0, 0o40700));
        // Group- or world-writable: someone else could make or swap entries.
        assert!(!root_only_dir(true, false, 0, 0o40775));
        assert!(!root_only_dir(true, false, 0, 0o41777));
        // Not root's, a link to a directory, or not a directory at all.
        assert!(!root_only_dir(true, false, 501, 0o40755));
        assert!(!root_only_dir(false, true, 0, 0o120755));
        assert!(!root_only_dir(false, false, 0, 0o100644));
    }

    #[cfg(unix)]
    #[test]
    fn the_person_socket_admits_its_person_and_root_only() {
        let as_uid = |uid: Option<u32>| ClientPeer {
            session_id: None,
            uid,
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        assert!(person_peer_ok(&as_uid(Some(1000)), 1000));
        assert!(person_peer_ok(&as_uid(Some(0)), 1000));
        assert!(!person_peer_ok(&as_uid(Some(1001)), 1000));
        assert!(!person_peer_ok(&as_uid(None), 1000));
    }

    /// FR-97 P2g — a Mac's per-user half believes the machine's view only from
    /// a socket ROOT serves: served by anyone else, the same socket is refused.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_machine_view_is_taken_only_from_root() {
        let me = own_uid().unwrap();
        let dir = std::env::temp_dir().join(format!("roomler-p2g-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("served.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let held = tokio::spawn(async move { listener.accept().await.map(|(s, _)| s) });
        let r = connect_unix_served_by_root(path.clone()).await;
        if me == 0 {
            assert!(r.is_ok(), "a root server is believed: {:?}", r.err());
        } else {
            let e = r
                .err()
                .expect("a socket a non-root process serves must be refused");
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(e.to_string().contains(&format!("uid {me}")), "{e}");
        }
        held.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FR-27 P11 — the real socket: 0600 and the person's; serves and refuses
    /// over an actual unix socket; never replaces a live socket; refuses a
    /// non-socket file at the path; clears a stale socket; refuses a dir the
    /// person does not own; and removes its own file on stop.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_person_socket_is_the_persons_and_never_takes_over() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let me = own_uid().unwrap();
        let dir = std::env::temp_dir().join(format!("roomler-p11-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("roomler.sock");
        let state: Arc<dyn LocalApiState> = Arc::new(Mock);

        // A plain file at the path is not a socket: left alone, refused.
        std::fs::write(&path, b"x").unwrap();
        let (_tx0, rx0) = watch::channel(false);
        let e = serve_person_socket(path.clone(), me, state.clone(), rx0, CHECK)
            .await
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
        std::fs::remove_file(&path).unwrap();

        // A stale socket (bound, then abandoned) is cleared and replaced.
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let (tx, rx) = watch::channel(false);
        let srv = tokio::spawn(serve_person_socket(
            path.clone(),
            me,
            state.clone(),
            rx,
            CHECK,
        ));
        let mut up = false;
        for _ in 0..100 {
            if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                up = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(up, "the person socket came up over the stale one");
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(meta.uid(), me);

        let stream = tokio::net::UnixStream::connect(&path).await.unwrap();
        let (rd, mut wr) = tokio::io::split(stream);
        let mut lines = tokio::io::BufReader::new(rd).lines();
        wr.write_all(b"{\"t\":\"status\"}\n").await.unwrap();
        let r: Response = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(matches!(r, Response::Status(_)), "{r:?}");
        wr.write_all(b"{\"t\":\"route_list\"}\n").await.unwrap();
        let r: Response = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(is_person_refusal(&r), "{r:?}");
        // #2871 — over the REAL socket the peer's uid comes from `SO_PEERCRED`
        // and is this process's: the person. Their own key passes both gates
        // to the state (the mock has no config surface: a different error);
        // a device-owned gate is refused by name, before any handler.
        wr.write_all(
            b"{\"t\":\"config_set\",\"d\":{\"key\":\"record_remote_enabled\",\"value\":\"true\"}}\n",
        )
        .await
        .unwrap();
        let r: Response = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(!is_person_refusal(&r) && !is_console_refusal(&r), "{r:?}");
        assert!(matches!(&r, Response::Error { message } if message.contains("not supported")));
        wr.write_all(
            b"{\"t\":\"config_set\",\"d\":{\"key\":\"exec_enabled\",\"value\":\"true\"}}\n",
        )
        .await
        .unwrap();
        let r: Response = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(is_person_refusal(&r), "{r:?}");
        assert!(
            matches!(&r, Response::Error { message } if message.contains("`exec_enabled`")),
            "{r:?}"
        );
        // This connection stays OPEN across the stop below, having just been
        // served several times: the stop must cut it.

        // A second server at the same path must not take the live one over.
        let (_tx2, rx2) = watch::channel(false);
        let e = serve_person_socket(path.clone(), me, state.clone(), rx2, CHECK)
            .await
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);

        // Stop: the file it bound goes with it, and so does every connection
        // it was serving — a person switched away keeps nothing open.
        tx.send(true).unwrap();
        srv.await.unwrap().unwrap();
        assert!(!path.exists(), "the person socket removes its own file");
        let _ = wr.write_all(b"{\"t\":\"status\"}\n").await;
        let after =
            tokio::time::timeout(std::time::Duration::from_secs(2), lines.next_line()).await;
        assert!(
            matches!(after, Ok(Ok(None)) | Ok(Err(_))),
            "a connection held across the stop is cut, not served: {after:?}"
        );

        // A dir the person does not own is refused before anything is
        // created in it (skipped as root, where `/` would be "owned").
        if me != 0 {
            let (_tx3, rx3) = watch::channel(false);
            let e = serve_person_socket("/roomler-p11-never.sock".into(), me, state, rx3, CHECK)
                .await
                .unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(!std::path::Path::new("/roomler-p11-never.sock").exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #2531 — a person socket lives only while its path names it. With its
    /// file unlinked it ends within a few checks, and a connection it was
    /// serving ends with it. With its file replaced by another socket (live,
    /// as another process's would be), it ends too, and its way out leaves the
    /// other socket's file where it is: it unlinks only the file it bound.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_person_socket_ends_when_its_path_no_longer_names_it() {
        use std::os::unix::fs::MetadataExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        /// Far more than a few checks of 20 ms, on a loaded runner.
        const WITHIN: std::time::Duration = std::time::Duration::from_secs(5);
        let me = own_uid().unwrap();
        let dir = std::env::temp_dir().join(format!("roomler-2531-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("roomler.sock");
        let state: Arc<dyn LocalApiState> = Arc::new(Mock);
        let up = |path: std::path::PathBuf| async move {
            for _ in 0..250 {
                if std::os::unix::net::UnixStream::connect(&path).is_ok() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            panic!("the person socket did not come up");
        };

        // Unlinked: it ends, and so does the connection it was serving.
        let (_tx, rx) = watch::channel(false);
        let srv = tokio::spawn(serve_person_socket(
            path.clone(),
            me,
            state.clone(),
            rx,
            CHECK,
        ));
        up(path.clone()).await;
        let held = tokio::net::UnixStream::connect(&path).await.unwrap();
        let (rd, mut wr) = tokio::io::split(held);
        let mut lines = tokio::io::BufReader::new(rd).lines();
        wr.write_all(b"{\"t\":\"status\"}\n").await.unwrap();
        let r: Response = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(matches!(r, Response::Status(_)), "{r:?}");
        std::fs::remove_file(&path).unwrap();
        let ended = tokio::time::timeout(WITHIN, srv)
            .await
            .expect("a person socket whose file was unlinked ends")
            .unwrap();
        assert!(ended.is_ok(), "{ended:?}");
        let _ = wr.write_all(b"{\"t\":\"status\"}\n").await;
        let after = tokio::time::timeout(WITHIN, lines.next_line()).await;
        assert!(
            matches!(after, Ok(Ok(None)) | Ok(Err(_))),
            "its connection ends with it: {after:?}"
        );
        assert!(
            !path.exists(),
            "nothing was made at the path on the way out"
        );

        // Replaced by another socket: it ends, and leaves that socket alone.
        let (_tx, rx) = watch::channel(false);
        let srv = tokio::spawn(serve_person_socket(
            path.clone(),
            me,
            state.clone(),
            rx,
            CHECK,
        ));
        up(path.clone()).await;
        std::fs::remove_file(&path).unwrap();
        let other = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let other_file = std::fs::symlink_metadata(&path).unwrap();
        let ended = tokio::time::timeout(WITHIN, srv)
            .await
            .expect("a person socket whose file was replaced ends")
            .unwrap();
        assert!(ended.is_ok(), "{ended:?}");
        let now = std::fs::symlink_metadata(&path).expect("the other socket's file is still there");
        assert_eq!(
            (now.dev(), now.ino()),
            (other_file.dev(), other_file.ino()),
            "the way out unlinked nothing it did not bind"
        );
        assert!(
            std::os::unix::net::UnixStream::connect(&path).is_ok(),
            "and the other socket still answers"
        );
        drop(other);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #2531 — the person this socket serves reading the live sessions over
    /// it is noted as theirs ([`LocalApiState::rc_sessions_for_person`]). Root
    /// over the same socket, and anyone on the daemon's own endpoint, reads
    /// them as before, with nothing noted.
    #[tokio::test]
    async fn the_live_sessions_read_by_the_sockets_person_are_noted_as_theirs() {
        /// Each read of the live sessions: `Some(uid)` noted for that person,
        /// `None` with nothing noted.
        #[derive(Clone, Default)]
        struct Reads(Arc<std::sync::Mutex<Vec<Option<u32>>>>);
        #[async_trait]
        impl LocalApiState for Reads {
            fn status(&self) -> NodeStatus {
                Mock.status()
            }
            fn peers(&self) -> Vec<PeerInfo> {
                Vec::new()
            }
            fn flows(&self) -> Vec<FlowInfo> {
                Vec::new()
            }
            fn rc_sessions(&self) -> Vec<RcSessionInfo> {
                self.0.lock().unwrap().push(None);
                Vec::new()
            }
            fn rc_sessions_for_person(&self, uid: u32) -> Vec<RcSessionInfo> {
                self.0.lock().unwrap().push(Some(uid));
                Vec::new()
            }
        }
        const READ: &str = r#"{"t":"rc_sessions"}"#;
        let person = ClientPeer {
            uid: Some(501),
            ..ClientPeer::UNKNOWN
        };
        let root = ClientPeer {
            uid: Some(0),
            ..ClientPeer::UNKNOWN
        };
        let reads = Reads::default();
        for (scope, peer, noted) in [
            (SEAT, person.clone(), Some(501)),
            (SEAT, root, None),
            (Scope::Full, person, None),
        ] {
            let uid = peer.uid;
            let r = ask_state_scoped_as(reads.clone(), scope, peer, READ).await;
            assert!(matches!(r, Response::RcSessions(_)), "{scope:?}: {r:?}");
            assert_eq!(
                reads.0.lock().unwrap().pop(),
                Some(noted),
                "{scope:?} as uid {uid:?}"
            );
        }
    }

    /// #2871 — the person socket's own accept loop, over a real unix socket:
    /// a connection from an account that is neither the socket's person nor
    /// root is dropped before a byte of it is read. It is closed although it
    /// sent nothing, where its person's idle connection waits for a request;
    /// a request it sends anyway is never answered; and nothing it sent
    /// reaches the state. The test process plays both: the person, on a
    /// listener made for its own uid, and another account, on one made for a
    /// uid it is not. Root passes every person socket, so as root only the
    /// first half runs.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn another_accounts_connection_is_dropped_before_a_byte_is_read() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        /// Counts every request that reaches it.
        #[derive(Default)]
        struct Counted(AtomicUsize);
        #[async_trait]
        impl LocalApiState for Counted {
            fn status(&self) -> NodeStatus {
                self.0.fetch_add(1, SeqCst);
                Mock.status()
            }
            fn peers(&self) -> Vec<PeerInfo> {
                self.0.fetch_add(1, SeqCst);
                Vec::new()
            }
            fn flows(&self) -> Vec<FlowInfo> {
                self.0.fetch_add(1, SeqCst);
                Vec::new()
            }
            async fn config_entries(&self) -> Response {
                self.0.fetch_add(1, SeqCst);
                Response::ConfigEntries(Vec::new())
            }
            async fn at_the_seat_now(&self, _uid: u32) -> AtTheSeat {
                self.0.fetch_add(1, SeqCst);
                AtTheSeat::Yes
            }
        }

        /// What one connection heard back.
        #[derive(Debug, PartialEq)]
        enum Heard {
            Answer(String),
            /// The far end closed (or reset) it.
            Closed,
            /// Still open, and nothing came within the wait.
            Silence,
        }

        /// `owner_uid`'s person socket, served on a listener this test binds
        /// at `path`.
        fn serve(
            path: &std::path::Path,
            owner_uid: u32,
        ) -> (
            Arc<Counted>,
            watch::Sender<bool>,
            tokio::task::JoinHandle<std::io::Result<()>>,
        ) {
            let listener = tokio::net::UnixListener::bind(path).unwrap();
            let counted = Arc::new(Counted::default());
            let state: Arc<dyn LocalApiState> = counted.clone();
            let (tx, mut rx) = watch::channel(false);
            let srv = tokio::spawn(async move {
                serve_person_listener(&listener, owner_uid, state, &mut rx, std::future::pending())
                    .await
                    .map(|_| ())
            });
            (counted, tx, srv)
        }

        /// Connect to `path`, send `line` (nothing when it is empty), and
        /// wait up to `wait` for a line back.
        async fn exchange(path: &std::path::Path, line: &str, wait: Duration) -> Heard {
            let stream = tokio::net::UnixStream::connect(path).await.unwrap();
            let (rd, mut wr) = tokio::io::split(stream);
            let mut lines = tokio::io::BufReader::new(rd).lines();
            if !line.is_empty() {
                // To a connection already dropped a write may fail (EPIPE) or
                // land in the kernel's buffer first: either way, no answer.
                let _ = wr.write_all(format!("{line}\n").as_bytes()).await;
            }
            match tokio::time::timeout(wait, lines.next_line()).await {
                Err(_) => Heard::Silence,
                Ok(Ok(Some(l))) => Heard::Answer(l),
                Ok(Ok(None) | Err(_)) => Heard::Closed,
            }
        }

        let me = own_uid().unwrap();
        let dir = std::env::temp_dir().join(format!("roomler-p11d-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // The control: the same client and the same loop, on a socket made
        // for this process. An idle connection is held open for its request,
        // and the request is answered by the state.
        let mine = dir.join("mine.sock");
        let (counted, tx, srv) = serve(&mine, me);
        assert_eq!(
            exchange(&mine, "", Duration::from_millis(300)).await,
            Heard::Silence,
            "the person's idle connection waits for its request"
        );
        match exchange(&mine, r#"{"t":"status"}"#, Duration::from_secs(5)).await {
            Heard::Answer(l) => assert!(
                matches!(
                    serde_json::from_str::<Response>(&l),
                    Ok(Response::Status(_))
                ),
                "{l}"
            ),
            other => panic!("the socket's person is answered: {other:?}"),
        }
        assert_eq!(counted.0.load(SeqCst), 1, "its request reached the state");
        tx.send(true).unwrap();
        srv.await.unwrap().unwrap();

        if me != 0 {
            // Another account: this process, on a socket made for a uid it
            // is not.
            let other = if me == 4242 { 4243 } else { 4242 };
            let theirs = dir.join("theirs.sock");
            let (counted, tx, srv) = serve(&theirs, other);
            assert_eq!(
                exchange(&theirs, "", Duration::from_secs(5)).await,
                Heard::Closed,
                "closed at accept, without waiting for a byte"
            );
            for line in [
                r#"{"t":"status"}"#,
                r#"{"t":"config_get"}"#,
                r#"{"t":"config_set","d":{"key":"rc_clipboard","value":"true"}}"#,
            ] {
                assert_eq!(
                    exchange(&theirs, line, Duration::from_secs(5)).await,
                    Heard::Closed,
                    "{line} from another account"
                );
            }
            assert_eq!(
                counted.0.load(SeqCst),
                0,
                "nothing another account sent reached the state"
            );
            tx.send(true).unwrap();
            srv.await.unwrap().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #4202 — binds a socket in a folder of the test's own, connects to it,
    /// closes that connection, and only then accepts it. The result is the
    /// daemon's end of a caller that has gone, as the person socket's accept
    /// loop meets one when `roomler status` closes its check
    /// (`macos_root_half_serves_me`) before the loop reads it. Nothing here
    /// depends on timing: the close has returned before the accept is called.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn accepted_after_its_caller_closed(tag: &str) -> (std::path::PathBuf, tokio::net::UnixStream) {
        let dir = std::env::temp_dir().join(format!("roomler-4202-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("person.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        drop(std::os::unix::net::UnixStream::connect(&path).unwrap());
        let (gone, _) = listener.accept().unwrap();
        gone.set_nonblocking(true).unwrap();
        (dir, tokio::net::UnixStream::from_std(gone).unwrap())
    }

    /// #4202 — on a Mac the kernel names no peer for a caller that closed
    /// before the accept. Tokio's `peer_cred` asks `LOCAL_PEEREPID` first, and
    /// that answers `ENOTCONN` once the caller's end is gone, so the person
    /// socket reads no uid for the caller. It drops it as a caller that has
    /// gone ([`PersonDrop::Gone`], a debug line), where it used to log the
    /// refusal #4202 is about. The caller's uid is still there: `getpeereid`
    /// reads `LOCAL_PEERCRED`, which the kernel saved when the caller connected.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_mac_reads_no_credentials_for_a_caller_that_closed_before_the_accept() {
        use std::os::unix::io::AsRawFd;
        let me = own_uid().unwrap();
        let (dir, gone) = accepted_after_its_caller_closed("mac");
        let e = gone
            .peer_cred()
            .expect_err("a caller that closed has no process for the kernel to name");
        assert_eq!(e.raw_os_error(), Some(libc::ENOTCONN), "{e}");
        assert!(
            matches!(PersonDrop::of(Some(&e)), PersonDrop::Gone),
            "the kernel's own answer reads as a caller that has gone: {e}"
        );
        let (mut uid, mut gid) = (u32::MAX, u32::MAX);
        // SAFETY: an open socket, and two out-params of the types it writes.
        let rc = unsafe { libc::getpeereid(gone.as_raw_fd(), &mut uid, &mut gid) };
        assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
        assert_eq!(
            uid, me,
            "the credentials saved at connect still name the caller"
        );
        drop(gone);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #4202 — on Linux the kernel keeps the credentials it saved when the
    /// caller connected (`SO_PEERCRED`), so a caller that closed before the
    /// accept is still read as itself. The person socket accepts it, and its
    /// connection ends with nothing to read. That is why the refusal with
    /// `peer_uid=None` was seen on a Mac only.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_still_reads_a_caller_that_closed_before_the_accept() {
        let me = own_uid().unwrap();
        let (dir, gone) = accepted_after_its_caller_closed("linux");
        let cred = gone
            .peer_cred()
            .expect("the credentials saved at connect are still read");
        assert_eq!(cred.uid(), me);
        drop(gone);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #4202 — the person socket's accept loop meets a caller that has gone,
    /// queued just ahead of the person's live connection. Both are queued
    /// before the loop runs. The gone caller is dropped on a Mac, with a debug
    /// line that says it left, and ends with nothing to read on Linux. On both,
    /// the live one is answered and nothing is logged as a WARN, so a caller
    /// that has gone costs a waiting caller nothing and reads as no stranger.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_caller_gone_before_the_accept_costs_the_live_person_nothing() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        // This test's thread runs the loop too (a current-thread runtime).
        let logged = Logged::default();
        let _logging = roomler_log_capture::set_default(logged.clone());
        let me = own_uid().unwrap();
        let dir = std::env::temp_dir().join(format!("roomler-4202-loop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("person.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        drop(std::os::unix::net::UnixStream::connect(&path).unwrap());
        let live = tokio::net::UnixStream::connect(&path).await.unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::UnixListener::from_std(listener).unwrap();
        let state: Arc<dyn LocalApiState> = Arc::new(Mock);
        let (tx, mut rx) = watch::channel(false);
        let srv = tokio::spawn(async move {
            serve_person_listener(&listener, me, state, &mut rx, std::future::pending())
                .await
                .map(|_| ())
        });
        let (rd, mut wr) = tokio::io::split(live);
        let mut lines = tokio::io::BufReader::new(rd).lines();
        wr.write_all(b"{\"t\":\"status\"}\n").await.unwrap();
        let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .expect("the live person is answered")
            .unwrap()
            .expect("an answer, not a close");
        let r: Response = serde_json::from_str(&line).unwrap();
        assert!(matches!(r, Response::Status(_)), "{r:?}");
        tx.send(true).unwrap();
        srv.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let logged = logged.0.lock().unwrap().clone();
        let loud: Vec<_> = logged
            .iter()
            .filter(|(level, _)| *level == tracing::Level::WARN || *level == tracing::Level::ERROR)
            .collect();
        assert!(
            loud.is_empty(),
            "a caller that has gone is no WARN: {loud:?}"
        );
        #[cfg(target_os = "macos")]
        assert!(
            logged
                .iter()
                .any(|(level, words)| *level == tracing::Level::DEBUG
                    && words.contains("closed its connection before it was read")),
            "the loop dropped the caller that had gone as gone: {logged:?}"
        );
    }

    /// #4202 — every event's level and its words: the message, then each other
    /// field as ` name=value`. A subscriber of the test's own, as tracing's
    /// crate alone allows (this crate has no `tracing-subscriber`).
    #[derive(Clone, Default)]
    struct Logged(Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>);

    impl tracing::Subscriber for Logged {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Words(String);
            impl tracing::field::Visit for Words {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    use std::fmt::Write as _;
                    let _ = match field.name() {
                        "message" => write!(self.0, "{value:?}"),
                        name => write!(self.0, " {name}={value:?}"),
                    };
                }
            }
            let mut words = Words(String::new());
            event.record(&mut words);
            let level = *event.metadata().level();
            self.0.lock().unwrap().push((level, words.0));
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// #4202 — the person socket's line for a caller it drops, by what
    /// `peer_cred` answered: another account's uid, and a read that failed,
    /// are each a WARN naming what is known, and a caller that closed before
    /// it was read (`ENOTCONN`) is a debug line that says it left, never a
    /// refused stranger. Every platform.
    #[test]
    fn a_caller_that_left_before_it_was_read_is_logged_as_gone_not_refused() {
        let left = std::io::Error::from(std::io::ErrorKind::NotConnected);
        let unread = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(matches!(PersonDrop::of(None), PersonDrop::Stranger));
        assert!(matches!(PersonDrop::of(Some(&left)), PersonDrop::Gone));
        assert!(matches!(
            PersonDrop::of(Some(&unread)),
            PersonDrop::Unread(_)
        ));
        #[cfg(unix)]
        {
            let enotconn = std::io::Error::from_raw_os_error(libc::ENOTCONN);
            assert!(matches!(PersonDrop::of(Some(&enotconn)), PersonDrop::Gone));
            let ebadf = std::io::Error::from_raw_os_error(libc::EBADF);
            assert!(matches!(
                PersonDrop::of(Some(&ebadf)),
                PersonDrop::Unread(_)
            ));
        }

        let logged = Logged::default();
        roomler_log_capture::with_default(logged.clone(), || {
            PersonDrop::of(None).log(Some(4242), 501);
            PersonDrop::of(Some(&left)).log(None, 501);
            PersonDrop::of(Some(&unread)).log(None, 501);
        });
        let logged = logged.0.lock().unwrap().clone();
        let [stranger, gone, failed] = logged.as_slice() else {
            panic!("one line a drop: {logged:?}");
        };
        assert_eq!(stranger.0, tracing::Level::WARN, "{stranger:?}");
        assert!(
            stranger.1.contains("neither its person nor root")
                && stranger.1.contains("peer_uid=Some(4242)")
                && stranger.1.contains("owner_uid=501"),
            "{stranger:?}"
        );
        assert_eq!(
            gone.0,
            tracing::Level::DEBUG,
            "a caller that left is no WARN: {gone:?}"
        );
        assert!(
            gone.1.contains("closed its connection before it was read")
                && !gone.1.contains("refused"),
            "{gone:?}"
        );
        assert_eq!(failed.0, tracing::Level::WARN, "{failed:?}");
        assert!(
            failed.1.contains("could not be read") && failed.1.contains(" error="),
            "{failed:?}"
        );
    }

    /// FR-90 P1h-2 — a daemon that holds at once, counting holds and releases.
    #[tokio::test]
    async fn an_unidentified_peer_cannot_start_stop_delete_or_move_recordings() {
        for line in [
            r#"{"t":"record_start","d":{}}"#,
            r#"{"t":"record_stop"}"#,
            r#"{"t":"recording_delete","d":{"name":"x.mp4"}}"#,
            r#"{"t":"config_set","d":{"key":"record_dir","value":"C:\\elsewhere"}}"#,
        ] {
            let r = ask(ClientPeer::UNKNOWN, line).await;
            assert!(is_console_refusal(&r), "{line} → {r:?}");
        }
        // Reading state is open to every local client.
        assert!(matches!(
            ask(ClientPeer::UNKNOWN, r#"{"t":"record_status"}"#).await,
            Response::Recording(_)
        ));
        // And a ConfigSet of any OTHER key is not the recorder's business.
        let r = ask(
            ClientPeer::UNKNOWN,
            r#"{"t":"config_set","d":{"key":"exec_enabled","value":"true"}}"#,
        )
        .await;
        assert!(!is_console_refusal(&r), "{r:?}");
    }

    /// FR-84 D4 — where files dropped into the console user's session land
    /// is the console user's call, like where recordings go: an unidentified
    /// (or RDP-guest) peer is refused, set AND clear, while the console user
    /// reaches the state (the mock's own answer — a different error, so the
    /// gate demonstrably passed). The match is on the exact key.
    #[tokio::test]
    async fn only_the_console_user_moves_incoming_files() {
        for line in [
            r#"{"t":"config_set","d":{"key":"files_dir","value":"~\\Desktop"}}"#,
            r#"{"t":"config_set","d":{"key":"files_dir"}}"#,
        ] {
            let r = ask(ClientPeer::UNKNOWN, line).await;
            assert!(
                matches!(&r, Response::Error { message } if message.starts_with(AT_THE_SCREEN) && message.contains("incoming files")),
                "{line} → {r:?}"
            );
        }
        // A key that merely starts with the name is not this gate's business.
        let r = ask(
            ClientPeer::UNKNOWN,
            r#"{"t":"config_set","d":{"key":"files_dir_x","value":"1"}}"#,
        )
        .await;
        assert!(!is_console_refusal(&r), "{r:?}");
        let me = ClientPeer {
            session_id: screen_session(own_session_id(), console_session_id()),
            uid: own_uid(),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        if me.is_console_user() {
            let r = ask(
                me,
                r#"{"t":"config_set","d":{"key":"files_dir","value":"~\\Desktop"}}"#,
            )
            .await;
            assert!(!is_console_refusal(&r), "{r:?}");
        }
    }

    /// FR-101 P1b — whether this device may reach its server without TLS is
    /// the console person's call: an unidentified peer is refused, set AND
    /// clear, while the console user reaches the state. The match is on the
    /// exact key.
    #[tokio::test]
    async fn only_the_console_user_lets_the_device_skip_tls() {
        for line in [
            r#"{"t":"config_set","d":{"key":"allow_plaintext_server","value":"true"}}"#,
            r#"{"t":"config_set","d":{"key":"allow_plaintext_server"}}"#,
        ] {
            let r = ask(ClientPeer::UNKNOWN, line).await;
            assert!(
                matches!(&r, Response::Error { message } if message.starts_with(AT_THE_SCREEN) && message.contains("without TLS")),
                "{line} → {r:?}"
            );
        }
        let r = ask(
            ClientPeer::UNKNOWN,
            r#"{"t":"config_set","d":{"key":"allow_plaintext_server_x","value":"true"}}"#,
        )
        .await;
        assert!(!is_console_refusal(&r), "{r:?}");
        let me = ClientPeer {
            session_id: screen_session(own_session_id(), console_session_id()),
            uid: own_uid(),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        if me.is_console_user() {
            let r = ask(
                me,
                r#"{"t":"config_set","d":{"key":"allow_plaintext_server","value":"true"}}"#,
            )
            .await;
            assert!(!is_console_refusal(&r), "{r:?}");
        }
    }

    /// FR-99 P3 — whether this console locks when a remote session ends is the
    /// console person's call, as for the TLS escape above: an unidentified
    /// peer is refused, set AND clear, on the exact key only.
    #[tokio::test]
    async fn only_the_console_user_decides_the_lock_on_end() {
        for line in [
            r#"{"t":"config_set","d":{"key":"lock_on_end","value":"always"}}"#,
            r#"{"t":"config_set","d":{"key":"lock_on_end"}}"#,
        ] {
            let r = ask(ClientPeer::UNKNOWN, line).await;
            assert!(
                matches!(&r, Response::Error { message } if message.starts_with(AT_THE_SCREEN) && message.contains("locks")),
                "{line} → {r:?}"
            );
        }
        let r = ask(
            ClientPeer::UNKNOWN,
            r#"{"t":"config_set","d":{"key":"lock_on_end_x","value":"always"}}"#,
        )
        .await;
        assert!(!is_console_refusal(&r), "{r:?}");
        let me = ClientPeer {
            session_id: screen_session(own_session_id(), console_session_id()),
            uid: own_uid(),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        if me.is_console_user() {
            let r = ask(
                me,
                r#"{"t":"config_set","d":{"key":"lock_on_end","value":"auto"}}"#,
            )
            .await;
            assert!(!is_console_refusal(&r), "{r:?}");
        }
    }

    /// FR-164 — how this device reads its console's lock is set at the
    /// device, by the console person, as `lock_on_end` is: an unidentified
    /// peer is refused in the key's own words, set AND clear, on the exact key
    /// only, and the console person's set is applied.
    #[tokio::test]
    async fn only_the_console_user_sets_how_the_lock_is_read() {
        for line in [
            r#"{"t":"config_set","d":{"key":"lock_from_session","value":"false"}}"#,
            r#"{"t":"config_set","d":{"key":"lock_from_session"}}"#,
        ] {
            let r = ask(ClientPeer::UNKNOWN, line).await;
            assert!(
                matches!(&r, Response::Error { message } if message.starts_with(AT_THE_SCREEN) && message.contains("whether its screen is locked")),
                "{line} → {r:?}"
            );
        }
        // FR-164 P2a — and how its lock readings wait.
        for line in [
            r#"{"t":"config_set","d":{"key":"lock_one_flight","value":"false"}}"#,
            r#"{"t":"config_set","d":{"key":"lock_one_flight"}}"#,
        ] {
            let r = ask(ClientPeer::UNKNOWN, line).await;
            assert!(
                matches!(&r, Response::Error { message } if message.starts_with(AT_THE_SCREEN) && message.contains("how its lock readings wait")),
                "{line} → {r:?}"
            );
        }
        let r = ask(
            ClientPeer::UNKNOWN,
            r#"{"t":"config_set","d":{"key":"lock_from_session_x","value":"false"}}"#,
        )
        .await;
        assert!(!is_console_refusal(&r), "{r:?}");
        let me = ClientPeer {
            session_id: screen_session(own_session_id(), console_session_id()),
            uid: own_uid(),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        if me.is_console_user() {
            let r = ask(
                me,
                r#"{"t":"config_set","d":{"key":"lock_from_session","value":"true"}}"#,
            )
            .await;
            assert!(!is_console_refusal(&r), "{r:?}");
        }
    }

    /// FR-108 — whether a remote session may switch this console's display is
    /// the console person's call too: an unidentified peer is refused, set AND
    /// clear, on the exact key only.
    #[tokio::test]
    async fn only_the_console_user_decides_display_match() {
        for line in [
            r#"{"t":"config_set","d":{"key":"display_match","value":"always"}}"#,
            r#"{"t":"config_set","d":{"key":"display_match"}}"#,
        ] {
            let r = ask(ClientPeer::UNKNOWN, line).await;
            assert!(
                matches!(&r, Response::Error { message } if message.starts_with(AT_THE_SCREEN) && message.contains("display")),
                "{line} → {r:?}"
            );
        }
        let r = ask(
            ClientPeer::UNKNOWN,
            r#"{"t":"config_set","d":{"key":"display_match_x","value":"always"}}"#,
        )
        .await;
        assert!(!is_console_refusal(&r), "{r:?}");
        let me = ClientPeer {
            session_id: screen_session(own_session_id(), console_session_id()),
            uid: own_uid(),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        if me.is_console_user() {
            let r = ask(
                me,
                r#"{"t":"config_set","d":{"key":"display_match","value":"never"}}"#,
            )
            .await;
            assert!(!is_console_refusal(&r), "{r:?}");
        }
    }

    /// FR-100 P1c — whether this device checks the browsers that connect to it
    /// is the console person's call: an unidentified peer is refused, set AND
    /// clear, on the exact key only.
    #[tokio::test]
    async fn only_the_console_user_decides_peer_auth() {
        for line in [
            r#"{"t":"config_set","d":{"key":"peer_auth","value":"off"}}"#,
            r#"{"t":"config_set","d":{"key":"peer_auth"}}"#,
        ] {
            let r = ask(ClientPeer::UNKNOWN, line).await;
            assert!(
                matches!(&r, Response::Error { message } if message.starts_with(AT_THE_SCREEN) && message.contains("browsers")),
                "{line} → {r:?}"
            );
        }
        let r = ask(
            ClientPeer::UNKNOWN,
            r#"{"t":"config_set","d":{"key":"peer_auth_x","value":"off"}}"#,
        )
        .await;
        assert!(!is_console_refusal(&r), "{r:?}");
        let me = ClientPeer {
            session_id: screen_session(own_session_id(), console_session_id()),
            uid: own_uid(),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        if me.is_console_user() {
            let r = ask(
                me,
                r#"{"t":"config_set","d":{"key":"peer_auth","value":"audit"}}"#,
            )
            .await;
            assert!(!is_console_refusal(&r), "{r:?}");
        }
    }

    /// FR-52 — who may open this device to people OUTSIDE its organization is
    /// the console person's call, like `files_dir`: the pipe admits RDP guests
    /// too, and gates 3–5 decide who may take the console's screen. An
    /// unidentified (or guest) peer is refused setting or clearing the
    /// password and every `external_*` key; the read-only status stays open.
    #[tokio::test]
    async fn only_the_console_user_opens_the_device_to_outsiders() {
        // Built, never a literal: a scanner cannot tell a test password from a leak.
        let set = format!(
            r#"{{"t":"external_password_set","d":{{"password":"{}"}}}}"#,
            "p".repeat(16)
        );
        for line in [
            set.as_str(),
            r#"{"t":"external_password_clear"}"#,
            r#"{"t":"config_set","d":{"key":"external_access_enabled","value":"true"}}"#,
            r#"{"t":"config_set","d":{"key":"external_consent_mode","value":"auto"}}"#,
            r#"{"t":"config_set","d":{"key":"external_max_permissions"}}"#,
        ] {
            let r = ask(ClientPeer::UNKNOWN, line).await;
            assert!(
                matches!(&r, Response::Error { message } if message.starts_with(AT_THE_SCREEN) && message.contains("outside")),
                "{line} → {r:?}"
            );
        }
        let r = ask(ClientPeer::UNKNOWN, r#"{"t":"external_password_status"}"#).await;
        assert!(!is_console_refusal(&r), "{r:?}");
    }

    /// FR-85 P2b — a state without a recorder says so AHEAD of a start, so a
    /// client greys its Start out instead of offering one that can only fail.
    /// A state from a service that predates `available` parses, and reads as
    /// unable to record — the fail-closed direction (no release carried the
    /// recording verbs before the field existed).
    #[tokio::test]
    async fn a_service_without_a_recorder_says_so_before_any_start() {
        match ask(ClientPeer::UNKNOWN, r#"{"t":"record_status"}"#).await {
            Response::Recording(st) => {
                assert!(!st.available && !st.active, "{st:?}");
                assert_eq!(st.unavailable_reason.as_deref(), Some(NO_RECORDER));
            }
            other => panic!("{other:?}"),
        }
        let older: RecordingState = serde_json::from_str(r#"{"active":false}"#).unwrap();
        assert!(
            !older.available,
            "absent = cannot record, never the reverse"
        );
    }

    /// #1760 — a state says, ahead of any start, why computer audio cannot
    /// go into a recording here (a Mac; a service built without audio), so
    /// a client greys the box out with the words. The field is absent where
    /// it can, and absent from a service older than the field, which reads
    /// as "it can": the behaviour of the day, the recorder refusing by name.
    #[test]
    fn a_state_says_why_computer_audio_cannot_be_recorded_before_any_start() {
        let cannot = RecordingState {
            available: true,
            system_audio_unavailable_reason: Some(
                "macOS can't capture what the computer plays yet".into(),
            ),
            ..Default::default()
        };
        let j = serde_json::to_string(&Response::Recording(cannot.clone())).unwrap();
        assert!(
            j.contains(r#""system_audio_unavailable_reason":"macOS"#),
            "{j}"
        );
        assert_eq!(
            serde_json::from_str::<Response>(&j).unwrap(),
            Response::Recording(cannot)
        );
        let can = RecordingState {
            available: true,
            ..Default::default()
        };
        let j = serde_json::to_string(&Response::Recording(can)).unwrap();
        assert!(
            !j.contains("system_audio_unavailable_reason"),
            "absent where it can: {j}"
        );
        let older: RecordingState = serde_json::from_str(r#"{"active":false}"#).unwrap();
        assert_eq!(older.system_audio_unavailable_reason, None);
    }

    #[tokio::test]
    async fn the_console_user_passes_the_gate() {
        let me = ClientPeer {
            session_id: screen_session(own_session_id(), console_session_id()),
            uid: own_uid(),
            system_account: None,
            ..ClientPeer::UNKNOWN
        };
        if !me.is_console_user() {
            // A Windows process with no screen's session (session 0 with no
            // active console session, as on some CI runners): the refusal half
            // above is the part that must hold everywhere.
            return;
        }
        // The gate lets the console user through to the state, which in this
        // mock has no recorder — a DIFFERENT error, proving the gate passed.
        let r = ask(me, r#"{"t":"record_start","d":{}}"#).await;
        assert!(!is_console_refusal(&r), "{r:?}");
        assert!(matches!(r, Response::Error { message } if message.contains("not available")));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn client_round_trips_over_named_pipe() {
        // Drives the real `Client` against `serve_windows_at` — exercises the
        // named pipe + the SDDL security descriptor (PipeSecurity::new must
        // convert the SDDL, or bind fails) + the client connect/request path. A
        // private pipe name avoids colliding with a real daemon on the box.
        let pipe = format!(r"\\.\pipe\roomler-test-{}", std::process::id());
        let (sd_tx, sd_rx) = watch::channel(false);
        let state: Arc<dyn LocalApiState> = Arc::new(Mock);
        let pipe_srv = pipe.clone();
        let srv = tokio::spawn(async move {
            serve_windows_at(&pipe_srv, state, sd_rx, DEFAULT_PIPE_POOL).await
        });

        let mut client = connect_when_up(&pipe).await;

        let status = client.status().await.unwrap();
        assert_eq!(status.name, "devbox");
        assert!(status.connected);
        let peers = client.peers().await.unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].connection, ConnectionType::Tunnel);
        // A second request on the SAME connection works (the daemon loops).
        assert_eq!(client.peers().await.unwrap().len(), 2);

        // Consent verbs over the real pipe (P2b).
        let pending = client.consent_pending().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].session_id, "sess-1");
        assert!(client.consent_decide("sess-1", true).await.unwrap());
        assert!(!client.consent_decide("sess-1", false).await.unwrap());

        sd_tx.send(true).unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), srv).await;
    }

    /// Retry the real client connect until the server's first instance exists.
    #[cfg(windows)]
    async fn connect_when_up(pipe: &str) -> Client {
        for _ in 0..200 {
            match connect_windows_at(pipe).await {
                Ok(c) => return c,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
        panic!("connect to the LocalAPI pipe {pipe}");
    }

    /// FR-84 D1 — the field measurement, as a test. After one round trip the
    /// server sits in its accept loop; then N raw `CreateFileW` opens with NO
    /// await between them — exactly what the desktop's three pollers do
    /// every 2 s — must all succeed. Raw opens, not `connect_windows_at`:
    /// the client's backoff would hide the gap this test exists to see.
    ///
    /// On a current-thread runtime nothing else runs between the opens, so
    /// the outcome is decided purely by how many instances were LISTENING
    /// when the burst started. Pre-FR-84 (one instance, replaced only after
    /// `connect()` returned to the accept task) the second open failed with
    /// `ERROR_PIPE_BUSY` (231) deterministically — 60/60 on the reporting
    /// host, and 100% here.
    #[cfg(windows)]
    #[tokio::test]
    async fn pipe_accepts_back_to_back_opens_without_pipe_busy() {
        let (opens, _keep) = raw_open_burst(DEFAULT_PIPE_POOL, 4).await;
        let refused: Vec<String> = opens
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.as_ref().err().map(|e| format!("open #{}: {e}", i + 1)))
            .collect();
        assert!(
            refused.is_empty(),
            "every back-to-back open must find a listening instance; refused: {refused:?}"
        );
    }

    /// FR-84 D1 — the kill switch is real: `localapi_pipe_pool = 1` is the
    /// pre-FR-84 listener, and the pre-FR-84 listener refuses the second of
    /// two back-to-back opens with 231. If this ever passes with `1`, the
    /// pool parameter has stopped meaning anything.
    #[cfg(windows)]
    #[tokio::test]
    async fn pipe_pool_of_one_refuses_the_second_back_to_back_open() {
        let (opens, _keep) = raw_open_burst(1, 2).await;
        assert!(opens[0].is_ok(), "the one listening instance takes open #1");
        let second = match &opens[1] {
            Err(e) => e,
            Ok(_) => panic!("with one instance the second raw open must be refused"),
        };
        assert_eq!(
            second.raw_os_error(),
            Some(231),
            "the refusal is ERROR_PIPE_BUSY, got {second}"
        );
    }

    /// Serve a private pipe with `pool` listening instances, do one real
    /// client round trip (so every accept task has run once and re-created
    /// its instance), then perform `burst` raw opens back-to-back. Returns
    /// each open's outcome; the second tuple field keeps the server alive
    /// until the caller drops it.
    #[cfg(windows)]
    async fn raw_open_burst(
        pool: u32,
        burst: usize,
    ) -> (
        Vec<std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient>>,
        (
            watch::Sender<bool>,
            tokio::task::JoinHandle<std::io::Result<()>>,
        ),
    ) {
        use tokio::net::windows::named_pipe::ClientOptions;
        let pipe = format!(r"\\.\pipe\roomler-test-pool{pool}-{}", std::process::id());
        let (sd_tx, sd_rx) = watch::channel(false);
        let state: Arc<dyn LocalApiState> = Arc::new(Mock);
        let pipe_srv = pipe.clone();
        let srv =
            tokio::spawn(async move { serve_windows_at(&pipe_srv, state, sd_rx, pool).await });

        // One round trip through the real client. Its awaits let every accept
        // task run: the one whose instance we took re-creates it, the others
        // park on `connect()`. Dropping the client ends that connection.
        let mut client = connect_when_up(&pipe).await;
        assert_eq!(client.status().await.unwrap().name, "devbox");
        drop(client);

        // The burst: no `.await` between opens, so no accept task can run.
        let mut opens = Vec::with_capacity(burst);
        for _ in 0..burst {
            opens.push(ClientOptions::new().open(&pipe));
        }
        (opens, (sd_tx, srv))
    }

    /// FR-84 D1 — the client's `ERROR_PIPE_BUSY` ladder: six bounded steps
    /// summing to 315 ms, then give up. Interactive path: a refusal must
    /// surface within a third of a second, never become a hang.
    #[test]
    fn pipe_busy_backoff_is_bounded() {
        let mut total = std::time::Duration::ZERO;
        let mut steps = Vec::new();
        let mut attempt = 0u32;
        while let Some(d) = pipe_busy_backoff(attempt) {
            steps.push(d.as_millis() as u64);
            total += d;
            attempt += 1;
            assert!(attempt <= 16, "the ladder must end");
        }
        assert_eq!(steps, vec![5, 10, 20, 40, 80, 160]);
        assert_eq!(total, std::time::Duration::from_millis(315));
        assert!(pipe_busy_backoff(6).is_none());
        assert!(
            pipe_busy_backoff(u32::MAX).is_none(),
            "no overflow at the top"
        );
        assert!(
            steps.windows(2).all(|w| w[1] == w[0] * 2),
            "each step doubles the previous one"
        );
    }

    /// The client must look for a per-user daemon FIRST and the system
    /// daemon second.
    ///
    /// Order is the whole contract. Reversed, every unprivileged daemon on a
    /// host that also has a system one would be shadowed; and without the
    /// system candidate at all, a root daemon is invisible from a user
    /// session on macOS — `temp_dir()` is per-user there, so the CLI would
    /// search its own `/var/folders/…`, find nothing, and report "not
    /// running" for a daemon that is running. #3736: the per-user candidate
    /// is there only when this account has a private directory for it.
    #[cfg(unix)]
    #[test]
    fn socket_candidates_prefer_the_per_user_daemon() {
        let cands = super::unix_socket_candidates();
        let system = super::system_socket_path();
        match super::per_user_socket_path() {
            Some(per_user) => {
                assert_eq!(cands, vec![per_user, system.clone()], "per-user first");
            }
            None => assert_eq!(cands, vec![system.clone()], "the system socket alone"),
        }
        assert_eq!(cands.last(), Some(&system), "system last");
        assert!(
            system.starts_with("/var/run/roomler"),
            "the system path must be well-known, not per-user: {system:?}"
        );
        // Every candidate is the same socket FILE name — only the directory
        // (and therefore the privilege domain) differs.
        for c in &cands {
            assert_eq!(c.file_name().unwrap(), super::LOCALAPI_SOCKET_NAME);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn client_round_trips_over_unix_socket_and_is_0600() {
        // Drives the real `Client` against `serve_unix_at` + asserts the socket
        // is owner-only.
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("roomler-lat-{}", std::process::id()));
        let path = dir.join("s.sock");
        let (sd_tx, sd_rx) = watch::channel(false);
        let state: Arc<dyn LocalApiState> = Arc::new(Mock);
        let p = path.clone();
        let srv = tokio::spawn(async move { serve_unix_at(p, state, sd_rx).await });

        for _ in 0..200 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mut client = connect_unix_at(path.clone())
            .await
            .expect("connect to the LocalAPI socket");
        assert_eq!(client.status().await.unwrap().name, "devbox");
        assert_eq!(client.peers().await.unwrap().len(), 2);

        // The control socket must be private to the owner.
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "control socket must be 0600");

        sd_tx.send(true).unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), srv).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ─── who may serve a LocalAPI endpoint (#3736) ───────────────────

    /// A client keeps a socket only when its own account or root serves it.
    #[test]
    fn a_socket_another_account_serves_is_not_trusted() {
        assert!(!server_uid_trusted(1001, 1000), "another person's socket");
        assert!(!server_uid_trusted(65534, 1000), "nobody's socket");
        assert!(
            !server_uid_trusted(1000, 0),
            "root never keeps a person's socket"
        );
    }

    /// Controls: the caller's own per-user daemon and the root daemon.
    #[test]
    fn the_callers_own_account_and_root_are_trusted() {
        assert!(server_uid_trusted(1000, 1000), "the caller's own daemon");
        assert!(server_uid_trusted(0, 1000), "the system daemon");
        assert!(server_uid_trusted(0, 0), "root reaching the system daemon");
    }

    /// A directory only `uid` owns and writes.
    fn private_dir_facts(uid: u32) -> DirFacts {
        DirFacts {
            is_dir: true,
            is_symlink: false,
            uid,
            mode: 0o040700,
        }
    }

    /// `/tmp`: root's, and every account may write it.
    const SHARED_TEMP: DirFacts = DirFacts {
        is_dir: true,
        is_symlink: false,
        uid: 0,
        mode: 0o041777,
    };

    /// The per-user candidate of `euid` whose own directory is `dir`, read
    /// from the field this OS takes it from: the runtime dir off macOS, the
    /// per-user temp folder on macOS.
    fn per_user_candidate(euid: u32, dir: &str, facts: DirFacts) -> Option<std::path::PathBuf> {
        let lstat = move |_: &std::path::Path| Some(facts);
        if cfg!(target_os = "macos") {
            per_user_socket_path_for(euid, None, dir.into(), &lstat)
        } else {
            per_user_socket_path_for(euid, Some(dir.into()), "/tmp".into(), &lstat)
        }
    }

    #[test]
    fn a_root_caller_with_no_runtime_dir_has_no_per_user_candidate() {
        let shared = |_: &std::path::Path| Some(SHARED_TEMP);
        assert_eq!(
            per_user_socket_path_for(0, None, "/tmp".into(), &shared),
            None,
            "never a path under the shared temp dir"
        );
        let own = |_: &std::path::Path| Some(private_dir_facts(0));
        assert_eq!(
            per_user_socket_path_for(0, None, "/var/folders/zz/T".into(), &own),
            None,
            "root goes straight to the system socket"
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn off_macos_the_per_user_candidate_is_the_runtime_dir_only() {
        let own = |_: &std::path::Path| Some(private_dir_facts(1000));
        assert_eq!(
            per_user_socket_path_for(1000, None, "/tmp".into(), &own),
            None,
            "no runtime dir: no temp-dir fallback"
        );
        assert_eq!(
            per_user_socket_path_for(1000, Some("/run/user/1000".into()), "/tmp".into(), &own),
            Some("/run/user/1000/roomler.sock".into())
        );
    }

    #[test]
    fn the_per_user_dir_is_the_callers_own_and_private() {
        let (dir, expected) = if cfg!(target_os = "macos") {
            (
                "/var/folders/ab/cd/T",
                "/var/folders/ab/cd/T/roomler/roomler.sock",
            )
        } else {
            ("/run/user/1000", "/run/user/1000/roomler.sock")
        };
        assert_eq!(
            per_user_candidate(1000, dir, private_dir_facts(1000)),
            Some(expected.into()),
            "its own, 0700"
        );
        for (facts, why) in [
            (private_dir_facts(1001), "another account's directory"),
            (
                private_dir_facts(0),
                "root's directory is not this account's",
            ),
            (
                DirFacts {
                    mode: 0o040770,
                    ..private_dir_facts(1000)
                },
                "group-writable",
            ),
            (
                DirFacts {
                    mode: 0o040702,
                    ..private_dir_facts(1000)
                },
                "world-writable",
            ),
            (SHARED_TEMP, "a shared temp dir"),
            (
                DirFacts {
                    is_dir: false,
                    is_symlink: true,
                    ..private_dir_facts(1000)
                },
                "a link",
            ),
            (
                DirFacts {
                    is_dir: false,
                    ..private_dir_facts(1000)
                },
                "not a directory",
            ),
        ] {
            assert_eq!(per_user_candidate(1000, dir, facts), None, "{why}");
        }
        let missing = |_: &std::path::Path| None;
        let gone = if cfg!(target_os = "macos") {
            per_user_socket_path_for(1000, None, dir.into(), &missing)
        } else {
            per_user_socket_path_for(1000, Some(dir.into()), "/tmp".into(), &missing)
        };
        assert_eq!(gone, None, "a directory that is not there");
    }

    #[test]
    fn the_system_daemon_serves_no_endpoint_under_the_temp_dir() {
        let system = std::path::Path::new("/var/run/roomler/roomler.sock");
        let shared = |_: &std::path::Path| Some(SHARED_TEMP);
        let root_per_user = per_user_socket_path_for(0, None, "/tmp".into(), &shared);
        assert_eq!(
            unix_endpoints(system, true, root_per_user),
            vec![system.to_path_buf()],
            "the system socket alone"
        );
        assert_eq!(
            unix_endpoints(system, true, Some("/run/user/0/roomler.sock".into())),
            vec![system.to_path_buf()],
            "no second, per-user endpoint beside it"
        );
    }

    #[test]
    fn a_daemon_with_no_private_dir_serves_no_endpoint() {
        let system = std::path::Path::new("/var/run/roomler/roomler.sock");
        let shared = |_: &std::path::Path| Some(SHARED_TEMP);
        // No runtime dir off macOS; a shared temp folder on macOS.
        let per_user = per_user_socket_path_for(1000, None, "/tmp".into(), &shared);
        assert!(
            unix_endpoints(system, false, per_user).is_empty(),
            "nothing in a shared temp dir"
        );
        // Control: a per-user daemon with its own runtime dir serves there.
        let own: std::path::PathBuf = "/run/user/1000/roomler.sock".into();
        assert_eq!(unix_endpoints(system, false, Some(own.clone())), vec![own]);
    }

    /// #3937 — root's "not running" line with the account `sudo` ran for.
    const ROOT_NOT_RUNNING_ALICE: &str = "roomler daemon not running: no socket at \
        /var/run/roomler/roomler.sock, the system daemon's; a per-user daemon, if this host \
        runs one, answers only its own account: run this as alice, without `sudo`";

    /// #3937 — root's "not running" line when no account can be named.
    const ROOT_NOT_RUNNING_NO_NAME: &str = "roomler daemon not running: no socket at \
        /var/run/roomler/roomler.sock, the system daemon's; a per-user daemon, if this host \
        runs one, answers only its own account: run this as that account, without `sudo`";

    /// #3937 — under `sudo`, the line names the socket root tried (the
    /// system daemon's), drops "is the service started?", says that a
    /// per-user daemon answers only its own account, and names the account
    /// `sudo` ran for. Linux and macOS take the same words.
    #[test]
    fn not_running_under_sudo_names_the_socket_and_the_account() {
        let system = std::path::Path::new("/var/run/roomler/roomler.sock");
        assert_eq!(
            not_running_words_for(0, Some("alice"), system).as_deref(),
            Some(ROOT_NOT_RUNNING_ALICE)
        );
        // Every character of the portable set is printed as it is.
        let line = not_running_words_for(0, Some("_svc.deploy-2"), system).unwrap();
        assert!(
            line.ends_with("run this as _svc.deploy-2, without `sudo`"),
            "{line}"
        );
        // The socket named is the one that was tried.
        let line = not_running_words_for(0, Some("alice"), std::path::Path::new("/x/y.sock"));
        assert!(
            line.as_deref()
                .is_some_and(|l| l.contains("no socket at /x/y.sock, the system daemon's;")),
            "{line:?}"
        );
    }

    /// #3937 — root with no `SUDO_USER` (`su`, a root login, cron) hears the
    /// same words, naming no account.
    #[test]
    fn not_running_for_root_without_sudo_user_names_no_account() {
        let system = std::path::Path::new("/var/run/roomler/roomler.sock");
        assert_eq!(
            not_running_words_for(0, None, system).as_deref(),
            Some(ROOT_NOT_RUNNING_NO_NAME)
        );
    }

    /// #3937 — a `SUDO_USER` outside the POSIX portable user names
    /// (`A-Za-z0-9._-`, never `-` first) is never printed, not even in part:
    /// the words then name no account.
    #[test]
    fn not_running_never_prints_a_sudo_user_outside_the_portable_set() {
        let system = std::path::Path::new("/var/run/roomler/roomler.sock");
        for odd in [
            "",
            "-alice",
            "alice bob",
            "alice\u{1b}[2J",
            "alice\nError: forged",
            "../alice",
            "ålice",
            "alice$",
            "al:ice",
        ] {
            assert_eq!(
                not_running_words_for(0, Some(odd), system).as_deref(),
                Some(ROOT_NOT_RUNNING_NO_NAME),
                "{odd:?}"
            );
        }
    }

    /// #3937 — every account but root keeps the line it had: `None` here,
    /// whatever `SUDO_USER` holds.
    #[test]
    fn not_running_words_of_every_other_account_are_unchanged() {
        let system = std::path::Path::new("/var/run/roomler/roomler.sock");
        for euid in [1, 501, 1000, 65534, u32::MAX] {
            for sudo_user in [None, Some("alice")] {
                assert_eq!(
                    not_running_words_for(euid, sudo_user, system),
                    None,
                    "uid {euid}, SUDO_USER {sudo_user:?}"
                );
            }
        }
    }

    /// A directory for one test's sockets: this account's, 0700.
    #[cfg(unix)]
    fn test_socket_dir(tag: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("roomler-3736-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    /// Serve the mock daemon on `path` until the sender flips.
    #[cfg(unix)]
    async fn serve_mock_at(
        path: std::path::PathBuf,
    ) -> (
        watch::Sender<bool>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    ) {
        let (tx, rx) = watch::channel(false);
        let state: Arc<dyn LocalApiState> = Arc::new(Mock);
        let p = path.clone();
        let srv = tokio::spawn(async move { serve_unix_at(p, state, rx).await });
        for _ in 0..200 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        (tx, srv)
    }

    /// A listener that accepts and never answers, as a socket that is not
    /// the daemon's might.
    #[cfg(unix)]
    fn hold_silently(listener: tokio::net::UnixListener) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        })
    }

    /// #3998 — an endpoint is gone when nothing is at its path, or nothing
    /// listens on what is there: a daemon that stopped and left its socket
    /// behind. One that a service listens on is not, busy or silent. On a
    /// Linux system install and a Mac this is what tells a stopped daemon
    /// from a refusal: `connect` returns its last endpoint's error, the
    /// system socket's `PermissionDenied`, whether or not the daemon runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_endpoint_missing_or_left_behind_is_gone_and_a_served_one_is_not() {
        let dir = test_socket_dir("3998-gone");
        let missing = dir.join("missing.sock");
        assert!(endpoint_gone(&missing).await, "nothing at the path");
        let left = dir.join("left.sock");
        drop(std::os::unix::net::UnixListener::bind(&left).unwrap());
        assert!(left.exists(), "the socket stays behind its listener");
        assert!(endpoint_gone(&left).await, "nothing listens on it");
        let served = dir.join("served.sock");
        let held = hold_silently(tokio::net::UnixListener::bind(&served).unwrap());
        assert!(
            !endpoint_gone(&served).await,
            "a service listens on it, silent or not"
        );
        held.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real kernel credentials, for a caller that is NOT the account
    /// serving the socket. (As root the server would be root, which every
    /// caller keeps: the root-only test below covers a real other uid.)
    #[cfg(unix)]
    #[tokio::test]
    async fn connect_refuses_a_socket_another_account_serves() {
        // SAFETY: geteuid never fails.
        let me = unsafe { libc::geteuid() };
        if me == 0 {
            return;
        }
        let dir = test_socket_dir("refuse");
        let path = dir.join("roomler.sock");
        let (tx, srv) = serve_mock_at(path.clone()).await;
        let caller = me.wrapping_add(4242).max(1);
        let refused = connect_unix_checked(path.clone(), caller).await;
        let e = refused
            .err()
            .expect("a socket another account serves is refused");
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        let text = e.to_string();
        assert!(
            text.contains(&path.display().to_string()) && text.contains(&format!("uid {me}")),
            "names the path and the serving uid: {text}"
        );
        // Control: the account that serves it keeps it.
        let mut client = connect_unix_checked(path.clone(), me)
            .await
            .expect("its own account's socket");
        assert_eq!(client.status().await.unwrap().name, "devbox");
        tx.send(true).unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), srv).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The loop: a socket served by another account is skipped, and the
    /// client goes on to the next candidate, the system socket in
    /// production. The serving uid of the first is reported as another
    /// account's (that read is the seam); the second is read from the kernel.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_socket_falls_through_to_the_next_candidate() {
        // SAFETY: geteuid never fails.
        let me = unsafe { libc::geteuid() };
        let other = me.wrapping_add(4242).max(1);
        let dir = test_socket_dir("fallthrough");
        let first = dir.join("first.sock");
        let second = dir.join("second.sock");
        let silent = hold_silently(tokio::net::UnixListener::bind(&first).unwrap());
        let (tx, srv) = serve_mock_at(second.clone()).await;
        let reported = |p: &std::path::Path, s: &tokio::net::UnixStream| {
            if p == first {
                Ok(other)
            } else {
                Ok(s.peer_cred()?.uid())
            }
        };
        let mut client = connect_first_trusted(vec![first.clone(), second.clone()], me, &reported)
            .await
            .expect("the next candidate is reached");
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), client.status())
            .await
            .expect("answered by the second socket, not the silent first")
            .unwrap();
        assert_eq!(status.name, "devbox");
        // With nothing else to try, the refusal is what the caller hears.
        let e = connect_first_trusted(vec![first.clone()], me, &reported)
            .await
            .err()
            .expect("only a refused socket: an error");
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(e.to_string().contains(&format!("uid {other}")), "{e}");
        silent.abort();
        tx.send(true).unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), srv).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Bind and listen on `path` with THIS thread's effective uid switched to
    /// `uid`, then switch back. A raw `setresuid` changes only the calling
    /// thread, and the real and saved uids stay root's, so the way back is
    /// allowed. The kernel records the listener's credentials at `listen()`.
    #[cfg(target_os = "linux")]
    fn listen_as(
        path: &std::path::Path,
        uid: u32,
    ) -> std::io::Result<std::os::unix::net::UnixListener> {
        const KEEP: libc::c_long = -1;
        // SAFETY: the raw syscall changes only this thread's ids.
        if unsafe { libc::syscall(libc::SYS_setresuid, KEEP, uid as libc::c_long, KEEP) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let bound = std::os::unix::net::UnixListener::bind(path);
        // SAFETY: as above; the saved uid is root's.
        let back = unsafe { libc::syscall(libc::SYS_setresuid, KEEP, 0 as libc::c_long, KEEP) };
        assert_eq!(back, 0, "this thread is root again");
        bound
    }

    /// Root only (CI's sudo step; skipped otherwise, unless
    /// `ROOMLERD_TEST_REQUIRE_ROOT` says it must run): a socket a real other
    /// uid serves is refused by the kernel's credentials, and the client
    /// still reaches root's socket after it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn as_root_a_socket_another_uid_serves_is_refused_and_roots_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid never fails.
        if unsafe { libc::geteuid() } != 0 {
            assert!(
                std::env::var_os("ROOMLERD_TEST_REQUIRE_ROOT").is_none(),
                "ROOMLERD_TEST_REQUIRE_ROOT is set: this test must run as root"
            );
            return;
        }
        const NOBODY: u32 = 65534;
        let dir = std::env::temp_dir().join(format!("roomler-3736-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("other")).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(dir.join("other"), std::fs::Permissions::from_mode(0o777))
            .unwrap();
        let other = dir.join("other").join("roomler.sock");
        let system = dir.join("roomler.sock");
        let o = other.clone();
        let std_listener = std::thread::spawn(move || listen_as(&o, NOBODY))
            .join()
            .unwrap()
            .expect("listen as another uid");
        std_listener.set_nonblocking(true).unwrap();
        let silent = hold_silently(tokio::net::UnixListener::from_std(std_listener).unwrap());
        let (tx, srv) = serve_mock_at(system.clone()).await;

        let e = connect_unix_checked(other.clone(), 0)
            .await
            .err()
            .expect("another uid's socket is refused");
        assert!(e.to_string().contains(&format!("uid {NOBODY}")), "{e}");
        let mut client = connect_first_trusted(vec![other.clone(), system.clone()], 0, |_, s| {
            Ok(s.peer_cred()?.uid())
        })
        .await
        .expect("root's socket is reached");
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), client.status())
            .await
            .expect("answered by root's socket")
            .unwrap();
        assert_eq!(status.name, "devbox");
        silent.abort();
        tx.send(true).unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), srv).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A client keeps a pipe only when SYSTEM, the Administrators group or
    /// its own account owns it.
    #[test]
    fn a_pipe_another_account_owns_is_not_trusted() {
        let person = "S-1-5-21-1-2-3-1000";
        assert!(
            !pipe_owner_trusted("S-1-5-21-1-2-3-1001", person),
            "another person's pipe"
        );
        assert!(!pipe_owner_trusted("S-1-5-19", person), "LocalService");
        assert!(
            !pipe_owner_trusted(person, "S-1-5-18"),
            "SYSTEM never keeps a person's pipe"
        );
        assert!(
            !pipe_owner_trusted("", person),
            "an owner that could not be read"
        );
        assert!(
            !pipe_owner_trusted("", ""),
            "two unknowns are not one account"
        );
    }

    /// Controls: SYSTEM's, the Administrators group's and the caller's own.
    #[test]
    fn system_administrators_and_the_callers_own_pipe_are_trusted() {
        let person = "S-1-5-21-1-2-3-1000";
        assert!(pipe_owner_trusted("S-1-5-18", person), "SYSTEM");
        assert!(pipe_owner_trusted("S-1-5-32-544", person), "Administrators");
        assert!(pipe_owner_trusted(person, person), "the caller's own");
        assert!(pipe_owner_trusted("S-1-5-18", "S-1-5-18"), "SYSTEM's own");
    }

    /// This process's own account, as `S-1-…` text.
    #[cfg(windows)]
    fn own_sid() -> String {
        process_token(std::process::id())
            .and_then(|t| t.sid)
            .expect("this process's SID")
    }

    /// Serve the mock daemon once on a pipe that `owner_sid` owns.
    #[cfg(windows)]
    fn serve_pipe_owned_by(pipe: &str, owner_sid: &str) -> tokio::task::JoinHandle<()> {
        use tokio::net::windows::named_pipe::ServerOptions;
        let mut sec = PipeSecurity::new(&format!("O:{owner_sid}D:(A;;GA;;;WD)")).unwrap();
        // SAFETY: `sec` outlives the create, and the kernel copies the descriptor.
        let server = unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .create_with_security_attributes_raw(pipe, sec.as_ptr())
        }
        .unwrap();
        tokio::spawn(async move {
            let _sec = sec;
            if server.connect().await.is_ok() {
                let _ = serve_connection(server, &Mock).await;
            }
        })
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn connect_refuses_a_pipe_another_account_owns() {
        let me = own_sid();
        let pipe = format!(r"\\.\pipe\roomler-test-3736-other-{}", std::process::id());
        let _srv = serve_pipe_owned_by(&pipe, &me);
        let e = connect_windows_checked(&pipe, "S-1-5-21-1-2-3-4242")
            .await
            .err()
            .expect("a pipe another account owns is refused");
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        let text = e.to_string();
        assert!(
            text.contains(&pipe) && text.contains(&me),
            "names the pipe and its owner: {text}"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn connect_keeps_a_pipe_its_own_account_owns() {
        let me = own_sid();
        let pipe = format!(r"\\.\pipe\roomler-test-3736-own-{}", std::process::id());
        let _srv = serve_pipe_owned_by(&pipe, &me);
        let mut client = connect_windows_checked(&pipe, &me)
            .await
            .expect("its own account's pipe");
        assert_eq!(client.status().await.unwrap().name, "devbox");
    }

    /// #3736 — who may add an instance of the LocalAPI pipe: SYSTEM, the
    /// Administrators group and the pipe's owner (OWNER RIGHTS, the daemon's
    /// own account), never an interactive user, who reads and writes data and
    /// reads the owner: exactly what a client opens with.
    #[cfg(windows)]
    #[test]
    fn interactive_users_read_and_write_the_pipe_and_never_add_an_instance() {
        use windows_sys::Win32::Security::{
            ACCESS_ALLOWED_ACE, ACL, GENERIC_MAPPING, GetAce, GetSecurityDescriptorDacl,
            IsWellKnownSid, MapGenericMask, PSID, WinBuiltinAdministratorsSid,
            WinCreatorOwnerRightsSid, WinInteractiveSid, WinLocalSystemSid,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ALL_ACCESS, FILE_APPEND_DATA, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ,
            FILE_GENERIC_WRITE,
        };
        // FILE_APPEND_DATA is FILE_CREATE_PIPE_INSTANCE on a pipe.
        const CREATE_INSTANCE: u32 = FILE_APPEND_DATA;
        let sec = PipeSecurity::new(LOCALAPI_SDDL).expect("the SDDL parses");
        let (mut present, mut defaulted) = (0, 0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: the descriptor PipeSecurity owns, alive for this test; valid
        // out-params.
        let ok =
            unsafe { GetSecurityDescriptorDacl(sec.psd, &mut present, &mut dacl, &mut defaulted) };
        assert!(ok != 0 && present != 0 && !dacl.is_null(), "a DACL");
        let mapping = GENERIC_MAPPING {
            GenericRead: FILE_GENERIC_READ,
            GenericWrite: FILE_GENERIC_WRITE,
            GenericExecute: FILE_GENERIC_EXECUTE,
            GenericAll: FILE_ALL_ACCESS,
        };
        let mut masks = std::collections::HashMap::new();
        // SAFETY: `dacl` is valid while `sec` lives.
        let count = u32::from(unsafe { (*dacl).AceCount });
        for i in 0..count {
            let mut ace = std::ptr::null_mut();
            // SAFETY: an index below the ACL's own count.
            assert_ne!(unsafe { GetAce(dacl, i, &mut ace) }, 0);
            let ace = ace as *const ACCESS_ALLOWED_ACE;
            // SAFETY: the SDDL holds only allow (`A`) entries, so each ACE is an
            // ACCESS_ALLOWED_ACE whose SID starts at `SidStart`.
            let (sid, mut mask) = unsafe { ((&raw const (*ace).SidStart) as PSID, (*ace).Mask) };
            // SAFETY: a valid mask and mapping.
            unsafe { MapGenericMask(&mut mask, &mapping) };
            for (kind, name) in [
                (WinLocalSystemSid, "SY"),
                (WinBuiltinAdministratorsSid, "BA"),
                (WinCreatorOwnerRightsSid, "OW"),
                (WinInteractiveSid, "IU"),
            ] {
                // SAFETY: `sid` points into the ACE, alive with `sec`.
                if unsafe { IsWellKnownSid(sid, kind) } != 0 {
                    masks.insert(name, mask);
                }
            }
        }
        let iu = masks["IU"];
        assert_eq!(
            iu & CREATE_INSTANCE,
            0,
            "an interactive user never adds an instance: {iu:#x}"
        );
        assert_eq!(
            iu,
            (PIPE_CLIENT_ACCESS & !windows_sys::Win32::Foundation::GENERIC_READ)
                | FILE_GENERIC_READ,
            "an interactive user gets exactly what a client opens with: {iu:#x}"
        );
        for name in ["SY", "BA", "OW"] {
            assert_ne!(masks[name] & CREATE_INSTANCE, 0, "{name} adds instances");
        }
    }

    /// The pipe client asks for reading and writing data, nothing that
    /// creates an instance or changes the pipe, at identification level, so
    /// the server can tell who it is and never act as it.
    #[cfg(windows)]
    #[test]
    fn the_pipe_client_opens_with_read_and_write_data_at_identification_level() {
        use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_APPEND_DATA, FILE_FLAG_OVERLAPPED, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
            FILE_WRITE_EA, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        };
        assert_eq!(PIPE_CLIENT_ACCESS, GENERIC_READ | FILE_WRITE_DATA);
        assert_eq!(
            PIPE_CLIENT_ACCESS
                & (GENERIC_WRITE | FILE_APPEND_DATA | FILE_WRITE_ATTRIBUTES | FILE_WRITE_EA),
            0,
            "never the create-instance right, nor a right to change the pipe"
        );
        assert_eq!(
            PIPE_CLIENT_FLAGS,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION
        );
    }

    // ─── srflx health ────────────────────────────────────────────────

    #[test]
    fn srflx_health_is_candidate_presence() {
        // The whole point of the field: "no candidates" is the failure, and it
        // must be readable without interpreting an error string.
        assert!(!SrflxStatus::default().is_healthy());
        assert!(
            !SrflxStatus {
                stun_server: Some("1.2.3.4:3478".into()),
                error: Some("timed out".into()),
                ..Default::default()
            }
            .is_healthy()
        );
        assert!(
            SrflxStatus {
                candidates: vec!["94.130.141.98:43649".into()],
                nat: Some("cone".into()),
                ..Default::default()
            }
            .is_healthy()
        );
    }

    #[test]
    fn srflx_absent_and_empty_are_different_on_the_wire() {
        // A daemon that predates the field omits `srflx` entirely; a daemon
        // that MEASURED zero candidates sends an empty list. Collapsing those
        // two would turn "we don't know" into "it's broken" for every older
        // node in the fleet.
        let mut s: NodeStatus = serde_json::from_str(
            r#"{"node_id":"n","name":"x","version":"v","mode":"service","connected":true}"#,
        )
        .unwrap();
        assert!(s.srflx.is_none(), "absent must decode to None");
        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("srflx"), "None must not serialise: {json}");

        s.srflx = Some(SrflxStatus::default());
        let json = serde_json::to_string(&s).unwrap();
        assert!(
            json.contains(r#""srflx":{"candidates":[]}"#),
            "a measured zero MUST serialise: {json}"
        );
        let back: NodeStatus = serde_json::from_str(&json).unwrap();
        assert!(!back.srflx.unwrap().is_healthy());
    }

    /// Multi-org — the consent modal's `org` line is ADDITIVE: a daemon that
    /// predates it (no `org` key) must still deserialize, and a single-org
    /// device must not ship an empty string that renders a blank "On behalf
    /// of" row.
    #[test]
    fn consent_request_org_is_additive_and_omitted_when_empty() {
        // An older daemon's payload — no `org` key at all.
        let legacy: ConsentRequest = serde_json::from_str(
            r#"{"session_id":"abc","controller_name":"Alice","permissions":"VIEW_SCREEN","timeout_secs":30}"#,
        )
        .expect("a pre-org payload must still parse");
        assert_eq!(legacy.org, "");

        // A single-org device omits the key entirely rather than sending "".
        let single = ConsentRequest {
            session_id: "abc".into(),
            controller_name: "Alice".into(),
            permissions: "VIEW_SCREEN".into(),
            timeout_secs: 30,
            kind: String::new(),
            detail: String::new(),
            expires_at_ms: 0,
            surface: String::new(),
            org: String::new(),
        };
        let json = serde_json::to_string(&single).unwrap();
        assert!(
            !json.contains("\"org\""),
            "empty org must not be serialized: {json}"
        );

        // A multi-org device names the asking organization.
        let multi = ConsentRequest {
            org: "Acme GmbH".into(),
            ..single
        };
        let round: ConsentRequest =
            serde_json::from_str(&serde_json::to_string(&multi).unwrap()).unwrap();
        assert_eq!(round.org, "Acme GmbH");
    }

    /// FR-27 — `kind` / `detail` / `expires_at_ms` are additive in exactly the
    /// same way, and for the same reason: the desktop app and the daemon do not
    /// step forward in the same instant.
    ///
    /// The empty defaults are load-bearing, not incidental. A pre-FR-27 daemon
    /// wrote only remote-control prompts, so an absent `kind` MUST read as
    /// `rc` at the UI — an empty string rendered literally would label a real
    /// screen-control request with a blank type.
    #[test]
    fn consent_request_kind_and_detail_are_additive() {
        let legacy: ConsentRequest = serde_json::from_str(
            r#"{"session_id":"abc","controller_name":"Alice","permissions":"VIEW_SCREEN","timeout_secs":30}"#,
        )
        .expect("a pre-FR-27 payload must still parse");
        assert_eq!(legacy.kind, "");
        assert_eq!(legacy.detail, "");
        assert_eq!(legacy.expires_at_ms, 0);

        // An rc prompt carries no detail and must not ship empty keys.
        let rc = ConsentRequest {
            session_id: "abc".into(),
            controller_name: "Alice".into(),
            permissions: "VIEW".into(),
            timeout_secs: 30,
            kind: "rc".into(),
            detail: String::new(),
            expires_at_ms: 0,
            surface: String::new(),
            org: String::new(),
        };
        let json = serde_json::to_string(&rc).unwrap();
        assert!(
            !json.contains("\"detail\""),
            "empty detail must be omitted: {json}"
        );
        assert!(
            !json.contains("\"expires_at_ms\""),
            "an unknown deadline must be omitted, not sent as 0: {json}"
        );

        // An exec prompt carries the whole point of the change: what is about
        // to run, and until when.
        let exec = ConsentRequest {
            kind: "exec".into(),
            detail: "systemctl restart roomlerd".into(),
            expires_at_ms: 1_700_000_000_000,
            surface: String::new(),
            ..rc
        };
        let round: ConsentRequest =
            serde_json::from_str(&serde_json::to_string(&exec).unwrap()).unwrap();
        assert_eq!(round.kind, "exec");
        assert_eq!(round.detail, "systemctl restart roomlerd");
        assert_eq!(round.expires_at_ms, 1_700_000_000_000);
    }

    /// FR-27 — `surface` decides whether a UI RENDERS a prompt or merely lists
    /// it. The daemon writes a marker even when its own native panel is up
    /// (this list is also what `roomlerd consent --list` reads), so a UI that
    /// ignored the field would put a SECOND Approve button in front of one
    /// decision.
    ///
    /// The absent case is the load-bearing one: a pre-FR-27 daemon had no
    /// native panel at all, so "" must mean "nobody is showing it" — i.e. the
    /// companion should — and never be mistaken for "native".
    #[test]
    fn consent_request_surface_defaults_to_the_companion() {
        let legacy: ConsentRequest = serde_json::from_str(
            r#"{"session_id":"abc","controller_name":"Alice","permissions":"VIEW","timeout_secs":30}"#,
        )
        .expect("a pre-FR-27 payload must still parse");
        assert_eq!(legacy.surface, "");
        assert_ne!(legacy.surface, "native", "absent must never read as native");

        let native = ConsentRequest {
            session_id: "abc".into(),
            controller_name: "Alice".into(),
            permissions: "VIEW".into(),
            timeout_secs: 30,
            kind: "rc".into(),
            detail: String::new(),
            expires_at_ms: 0,
            surface: "native".into(),
            org: String::new(),
        };
        let round: ConsentRequest =
            serde_json::from_str(&serde_json::to_string(&native).unwrap()).unwrap();
        assert_eq!(round.surface, "native");

        // A companion-served prompt omits the key rather than shipping the
        // default spelling, exactly as `org` does.
        let companion = ConsentRequest {
            surface: String::new(),
            ..native
        };
        let json = serde_json::to_string(&companion).unwrap();
        assert!(
            !json.contains("\"surface\""),
            "an empty surface must be omitted: {json}"
        );
    }

    /// FR-52 — the password cannot be printed, not even through the request
    /// that carries it.
    ///
    /// The second half is the one that matters. `Secret`'s own `Debug` is easy
    /// to get right; the leak that would actually happen is someone adding
    /// `tracing::debug!(?req)` to `serve_connection` while chasing a client bug,
    /// and that path goes through `Request`'s DERIVED `Debug`. This asserts the
    /// derive is safe, so the tempting debugging line stays safe to write.
    #[test]
    fn a_password_never_prints_itself_through_debug() {
        // Built, not written: a secret scanner cannot tell a test fixture from a
        // leaked credential, and it is right not to try.
        let marker = format!("fr52-{}-not-a-credential", "marker");

        let s = Secret(marker.clone());
        assert!(!format!("{s:?}").contains(&marker), "Secret's own Debug");
        assert_eq!(s.expose(), marker, "but it is still readable on purpose");

        let req = Request::ExternalPasswordSet {
            password: Secret(marker.clone()),
        };
        let printed = format!("{req:?}");
        assert!(
            !printed.contains(&marker),
            "Request's derived Debug leaked the password: {printed}"
        );
        // Not the length either — it narrows a brute force and no debugging
        // session needs it.
        assert!(!printed.contains(&marker.len().to_string()));
    }

    /// FR-52 — the three verbs and their response survive the wire, and the
    /// password travels as a BARE STRING.
    ///
    /// `Secret` is `#[serde(transparent)]` on purpose: the redaction is a `Debug`
    /// property, not a wire format. If it ever serialised as `{"0": "…"}` the
    /// daemon would still parse it (same type both sides) while every other
    /// client of this protocol — the desktop companion, a future tray — would
    /// break, and the test that caught it would be someone else's field report.
    #[test]
    fn the_external_password_verbs_round_trip() {
        let marker = format!("fr52-{}-not-a-credential", "wire");
        let set = Request::ExternalPasswordSet {
            password: Secret(marker.clone()),
        };
        let json = serde_json::to_string(&set).unwrap();
        assert!(
            json.contains(&format!(r#""d":{{"password":"{marker}"}}"#)),
            "the password must be a bare string on the wire: {json}"
        );
        assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), set);

        for req in [
            Request::ExternalPasswordClear,
            Request::ExternalPasswordStatus,
        ] {
            let json = serde_json::to_string(&req).unwrap();
            assert_eq!(serde_json::from_str::<Request>(&json).unwrap(), req);
        }

        let state = ExternalPasswordState {
            supported: true,
            password_set: true,
            enabled: false,
            consent_mode: Some("always-ask".into()),
            max_permissions: None,
        };
        let json = serde_json::to_string(&Response::ExternalPassword(state.clone())).unwrap();
        assert!(
            !json.contains("max_permissions"),
            "an unset ceiling is omitted, not null: {json}"
        );
        match serde_json::from_str::<Response>(&json).unwrap() {
            Response::ExternalPassword(back) => assert_eq!(back, state),
            other => panic!("wrong response: {other:?}"),
        }
    }

    /// FR-52 — an older daemon answers the status verb rather than erroring.
    ///
    /// A client's first question is "does this device support external access at
    /// all", and `supported: false` is an answer it can render. An `Error` would
    /// make the question unanswerable and indistinguishable from a daemon that
    /// is simply broken — while `set` and `clear` DO default to an error, because
    /// there the caller asked for a change that did not happen.
    #[tokio::test]
    async fn an_older_daemon_still_answers_the_status_verb() {
        // `Mock` predates these verbs and overrides none of them, which is
        // exactly the shape of the daemon this is about.
        match Mock.external_password_status().await {
            Response::ExternalPassword(s) => {
                assert!(!s.supported);
                assert!(!s.password_set);
                assert!(!s.enabled);
            }
            other => panic!("status must not be an error on an older daemon: {other:?}"),
        }
        for r in [
            Mock.external_password_set(&Secret("x".into())).await,
            Mock.external_password_clear().await,
        ] {
            assert!(
                matches!(r, Response::Error { .. }),
                "a change that did not happen must be an error, got {r:?}"
            );
        }
    }

    /// #4591 — `overlay_v4_blocks` is additive both ways. A daemon older than
    /// the field sends no key, which reads as no blocks (a two-row Mac's
    /// per-user half then records the root half's `overlay_ip` as a `/32`). A
    /// daemon with no blocks sends no key either, so its JSON is unchanged. And
    /// a reader older than the field, a per-user half from before #4591 among
    /// them, skips the key: `NodeStatus` has never refused an unknown one. At
    /// the end of the file, so no line above moves.
    #[test]
    fn overlay_v4_blocks_is_additive_both_ways() {
        let old = r#"{"node_id":"d","name":"mac-d","version":"0.4.240","mode":"service","connected":true,"overlay_ip":"100.65.4.34"}"#;
        let st: NodeStatus = serde_json::from_str(old).unwrap();
        assert!(st.overlay_v4_blocks.is_empty(), "an older root: no blocks");
        assert_eq!(st.overlay_ip.as_deref(), Some("100.65.4.34"));
        assert!(
            !serde_json::to_string(&st)
                .unwrap()
                .contains("overlay_v4_blocks"),
            "no blocks, no key"
        );

        let served = NodeStatus {
            overlay_v4_blocks: vec!["100.65.4.0/22".into(), "100.65.8.0/22".into()],
            ..st
        };
        let wire = serde_json::to_string(&served).unwrap();
        assert!(
            wire.contains(r#""overlay_v4_blocks":["100.65.4.0/22","100.65.8.0/22"]"#),
            "{wire}"
        );
        let back: NodeStatus = serde_json::from_str(&wire).unwrap();
        assert_eq!(back.overlay_v4_blocks, served.overlay_v4_blocks);

        /// `NodeStatus` as a per-user half from before #4591 reads its root
        /// half's: the fields `with_machine_network` lends.
        #[derive(Deserialize)]
        struct Before4591 {
            node_id: String,
            overlay_ip: Option<String>,
            connected: bool,
        }
        let older: Before4591 = serde_json::from_str(&wire).unwrap();
        assert_eq!(
            (
                older.node_id.as_str(),
                older.overlay_ip.as_deref(),
                older.connected
            ),
            ("d", Some("100.65.4.34"), true)
        );
        // And this version skips a key from a later one the same way.
        let later = wire.replacen('{', r#"{"a_key_from_a_later_daemon":[1,2],"#, 1);
        let read: NodeStatus = serde_json::from_str(&later).unwrap();
        assert_eq!(read.overlay_v4_blocks, served.overlay_v4_blocks);
    }
}
