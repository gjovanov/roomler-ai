// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! netstate — the process-wide network-state subsystem.
//!
//! ONE owner of the OS network-change signal, typed state, and non-blocking
//! fan-out; everything else is a subscriber that reconciles against
//! snapshots. Replaces the per-runtime string-typed `route_events`
//! subscription (which registered the OS callbacks once PER ORG and told its
//! consumer nothing beyond `starts_with("addr")`).
//!
//! Design (docs/… "netstate", 2026-08-16):
//! * **Backend** (per OS) pushes raw `(RawSignal, detail)` pairs from the OS
//!   callbacks into an unbounded channel — never blocks, never allocates
//!   beyond the tiny detail string, exactly the discipline `route_events`
//!   established. Windows = the three IP-Helper registrations
//!   (`NotifyRouteChange2` / `NotifyUnicastIpAddressChange` /
//!   `NotifyIpInterfaceChange`), registered ONCE per process. Linux =
//!   `ip -o monitor route addr link` (all three classes); macOS =
//!   `route -n monitor` (the PF_ROUTE socket's line-per-message view).
//! * **Monitor** debounces bursts (a Check Point connect injects dozens of
//!   routes in one gulp), samples a [`NetSnapshot`] on the blocking pool
//!   (#3018: the sample shells out to `route`/`ip`), diffs it against the
//!   previous one, and publishes a [`NetDelta`] with a severity verdict.
//! * **Fan-out**: `watch<Arc<NetSnapshot>>` (latest state — always readable)
//!   plus `broadcast<NetDelta>` (wake-ups). A lagged subscriber loses only
//!   wake-ups, never state: on `Lagged` it reconciles from the watch. The
//!   monitor never waits on any subscriber.
//!
//! The subsystem is spawned lazily on first [`handle`] call and lives for
//! the process (the OS registration is cancelled at process exit, not per
//! overlay-runtime rebuild — subscribers come and go via handles).
//!
//! Config: `overlay_netmon` (default ON) + `overlay_netmon_debounce_ms`
//! (default 750, clamped 100–5000) via the standard env bridge
//! (`ROOMLERD_OVERLAY_NETMON*`).

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, info, warn};

/// Master switch (`ROOMLERD_OVERLAY_NETMON`, default ON).
pub(crate) fn netmon_enabled() -> bool {
    crate::env::flag("OVERLAY_NETMON", true)
}

/// Minimum spacing between event-driven route re-assert waves (consumed by
/// the runtime's net-change arm; formerly `route_events`').
pub(crate) const ROUTE_WAVE_MIN_INTERVAL: Duration = Duration::from_secs(3);

/// `ROOMLERD_OVERLAY_ROUTE_EVENTS` — the legacy per-runtime consumer
/// kill-switch, still honored (default ON; `0`/`false`/`off` = the runtime
/// ignores net deltas and keeps the 2 s tick-only route guard, the pre-P4
/// behaviour). The subsystem-wide switch is [`netmon_enabled`].
pub(crate) fn route_events_enabled() -> bool {
    !matches!(
        crate::env::node_env("OVERLAY_ROUTE_EVENTS")
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0") | Some("false") | Some("off")
    )
}

/// Debounce window: further raw signals inside this quiet period are
/// absorbed into one delta (`ROOMLERD_OVERLAY_NETMON_DEBOUNCE_MS`).
fn debounce() -> Duration {
    let ms = crate::env::node_env("OVERLAY_NETMON_DEBOUNCE_MS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(750)
        .clamp(100, 5000);
    Duration::from_millis(ms)
}

/// A continuous signal storm must still emit periodically — cap the absorb
/// window so a delta lands at least this often while churn is ongoing.
const DEBOUNCE_CAP: Duration = Duration::from_secs(3);

/// #3018 — a sample slower than this is a WARN. A normal one takes
/// milliseconds: a few route lookups (`route -n get` on macOS, `ip route get`
/// on Linux, `GetBestRoute2` and `lan_repair`'s table read on Windows).
const SLOW_SAMPLE: Duration = Duration::from_secs(1);

/// Flap damping (field 2026-08-16 19:00Z, winhost-a IN-VPN): Check Point and
/// our own route-guard waves fight over the routing table, so the effective
/// default-route identity FLAPS (ifindex 26↔17, 134 raw signals in one
/// burst) — and every flip published a fresh MAJOR. Each Major fires the
/// heavy lanes (WS probe, path-evidence reset, forced sweep), so the flap
/// became a WS-cycling storm: reattach every 1-3 min, netmap/grant
/// starvation, every pair "blocked". At most one material MAJOR that moves
/// the control path, other than our own exit's capture, is published per
/// this window ([`spends_real_window`]); flips inside it are demoted to
/// Minor — subscribers still get the wake-up (route wave, snapshot refresh),
/// but the heavy lanes fire once per real transition, not once per flap. Any
/// other Major, our own exit's capture or an interface ending off the control
/// path, is published only with no Major at all in the window before it, so
/// at most two are published per window ([`major_demoted`]).
const MAJOR_PUBLISH_COOLDOWN: Duration = Duration::from_secs(120);

/// Pure decision for the demotion above (unit-tested).
fn major_cooldown_active(since_last_major: Option<Duration>) -> bool {
    since_last_major.is_some_and(|d| d < MAJOR_PUBLISH_COOLDOWN)
}

/// Raw change classes from the OS backend. Deliberately coarse — the
/// snapshot diff carries the real information; these only (a) label the
/// burst and (b) preserve the legacy `route_events` string classes for the
/// compat shim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RawSignal {
    Route,
    Addr,
    Iface,
    /// FR-156 P2b1b — not the OS: a control connection reached an address the
    /// monitor has no route for yet ([`note_control_peer`]). A burst of these
    /// alone looks up the new routes as baselines and publishes nothing.
    ControlPeer,
}

/// One interface's addresses, keyed by name in [`NetSnapshot::ifaces`].
/// `vpn_class` is the NAME-based deny-list verdict
/// ([`super::direct::lan_iface_denied`]) — a LABEL, not the Major-severity
/// input: the Check Point adapter is named just "Ethernet" and evades
/// name-only classification, which is exactly why severity keys on
/// default-route movement instead.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IfaceSnap {
    pub v4: Vec<std::net::Ipv4Addr>,
    pub v6_count: usize,
    pub vpn_class: bool,
    /// FR-156 D6 — the interface's index (`if_addrs`), which a route lookup
    /// names it by on Windows. `None` when no address carried one.
    pub index: Option<u32>,
}

/// The effective default route per family: where a packet to a far
/// destination actually leaves. Sampled via a route LOOKUP (`GetBestRoute2`
/// / `ip route get`), not a `/0`-table scan — a corp capture rarely touches
/// `/0` (Check Point injects `/1`s and supernets; our exits install `/1`s),
/// but the lookup sees through all of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultRoute {
    /// Interface identity: ifindex (Windows) or device name (Unix) as text.
    pub ifref: String,
    pub gateway: Option<IpAddr>,
}

/// FR-33 — a LAN prefix this host owns an address in, whose traffic the OS
/// routes through a DIFFERENT interface than the one that owns the address.
/// That is the corp-VPN split-prefix capture (Check Point installs
/// `192.168.68.0/25` + `.128/25` via its adapter at metric 1; AnyConnect
/// re-routes the whole prefix): LAN handshakes still ARRIVE on the owning
/// socket, our replies leave through the VPN and die, and every surface used
/// to say only `upgrading` / `relay` / `penalty`. Detected by a route
/// LOOKUP of a neighbour address inside the prefix — the same instrument as
/// [`DefaultRoute`], for the same reason (a capture rarely touches the
/// prefix's own route entry). Detect and report only: routing around it is
/// VPN policy evasion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanCapture {
    /// The captured prefix, `a.b.c.d/n`.
    pub prefix: String,
    /// The interface that owns the address (name).
    pub owner: String,
    /// The interface the lookup selected: ifindex on Windows, device name on
    /// Unix — the same identity space as [`DefaultRoute::ifref`].
    pub via_ifref: String,
    /// The selected interface's name when the identity maps to one.
    pub via_name: Option<String>,
}

impl LanCapture {
    /// Does `ip` fall inside the captured prefix? The runtime asks this per
    /// peer LAN candidate to feed the path monitor's FR-33 P2 gate; the
    /// prefix is kept as the string `status` prints, so parse here. An
    /// unparseable prefix (impossible from `detect_lan_captures`, but this is
    /// a public struct) reads as "not captured" — the gate fails OPEN, the
    /// direction in which a wrong answer only costs a futile probe.
    pub fn contains_v4(&self, ip: std::net::Ipv4Addr) -> bool {
        let Some((net, plen)) = self.prefix.split_once('/') else {
            return false;
        };
        let (Ok(net), Ok(plen)) = (net.parse::<std::net::Ipv4Addr>(), plen.parse::<u8>()) else {
            return false;
        };
        plen <= 32 && network_of(ip, plen) == network_of(net, plen)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NetSnapshot {
    pub ifaces: BTreeMap<String, IfaceSnap>,
    pub default_v4: Option<DefaultRoute>,
    pub default_v6: Option<DefaultRoute>,
    /// FR-97 N14 — per family, the uplink BENEATH our own adapter: the route
    /// the exit's carrier pins go through. It differs from the default only
    /// while the lookup lands on one of our adapters, which is what an exit's
    /// split-default `/1`s make every far lookup do. Without it, an uplink
    /// move under an active exit (a NIC down, Wi-Fi to Ethernet, a metric
    /// change) read as `default_moved=false`, no Major consumer ran, and the
    /// control WS sat dead until its keepalive's second strike: 56 s on the
    /// field's Linux client. Otherwise a copy of the default, so a host with
    /// no exit sees exactly what it saw before.
    pub uplink_v4: Option<DefaultRoute>,
    pub uplink_v6: Option<DefaultRoute>,
    /// FR-156 P2b1b — the route lookup toward each address a control
    /// connection of this process is connected to ([`note_control_peer`]), as
    /// `default_v4` is the lookup toward a far address: where a packet to the
    /// server itself leaves. `None` for a lookup that gave no answer. Empty
    /// with the switch off ([`server_route_enabled`]). A move of one is a move
    /// of the control path, and no Major ([`NetDelta::server_route_moved`]).
    pub server_routes: ServerRoutes,
    /// FR-33 — captured LAN prefixes, empty when none (or the probe is off).
    pub lan_captures: Vec<LanCapture>,
}

/// FR-156 P2b1b — a route lookup toward each server address, by address
/// ([`NetSnapshot::server_routes`]).
pub type ServerRoutes = BTreeMap<IpAddr, Option<DefaultRoute>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// The network materially moved: the effective default route changed
    /// identity, or addresses vanished (a socket bound to one is now dead).
    Major,
    /// Something changed but nothing our sockets/strategies key on.
    Minor,
}

/// One published change, derived purely from two snapshots + the burst's
/// raw-signal classes. `summary` is the one-line INFO evidence.
///
/// `material == false` = the burst changed NOTHING the snapshot models (no
/// default-route move, no address delta) — typically our own route re-assert
/// waves or a corp client rewriting specific routes. Still published as a
/// WAKE-UP: the route guard's whole P4 contract is re-asserting within
/// milliseconds of an erase, and an erased peer `/32` is exactly a
/// snapshot-invisible change. Severity-driven subscribers (PR-2) filter on
/// `material`/`severity`; churn-driven ones (route guard) act on every delta.
/// FR-156 P2b1b: a move of the route to the server and nothing else is
/// immaterial too, the same wake-up that burst always was, with
/// `control_path_moved` set: it moves no socket a subscriber reconciles, and
/// only the update gate waits it out.
#[derive(Debug, Clone)]
pub struct NetDelta {
    #[allow(dead_code)] // consumed by the PR-2 severity-driven subscribers
    pub severity: Severity,
    #[allow(dead_code)] // consumed by the PR-2 severity-driven subscribers
    pub material: bool,
    #[allow(dead_code)] // consumed by the PR-2 severity-driven subscribers
    pub default_route_moved: bool,
    #[allow(dead_code)] // consumed by the PR-2 severity-driven subscribers
    pub addrs_added: usize,
    #[allow(dead_code)] // consumed by the PR-2 severity-driven subscribers
    pub addrs_removed: usize,
    pub saw_addr_signal: bool,
    pub saw_iface_signal: bool,
    /// FR-97 N14 — the only movement was our own exit's capture coming or
    /// going: the lookup moved onto or off our adapter while the uplink beneath
    /// it stayed put, and no address was lost. Still a Major, as it always was,
    /// but one that must not spend the flap cooldown a real move after it
    /// needs ([`spends_real_window`]).
    pub own_capture_only: bool,
    /// FR-156 D6 — the control path moved: the far lookup or the uplink beneath
    /// an exit moved, the route to the server moved (FR-156 P2b1b,
    /// [`Self::server_route_moved`]), or an address was lost on an interface
    /// any of them leaves by ([`lost_on_control_path`]). The move the update
    /// gate waits out ([`last_control_path_move_within`]). Set before the flap
    /// cooldown, which never clears it. D6's causes are each a Major too; the
    /// route to the server's move alone is not. FR-165 P1: only a Major that
    /// sets it spends the window a real move needs ([`spends_real_window`]).
    pub control_path_moved: bool,
    /// FR-156 P2b1b — the route lookup toward an address a control connection
    /// is connected to moved, for an address both snapshots hold
    /// ([`NetSnapshot::server_routes`]): another interface, another gateway,
    /// or a lookup that newly fails or newly answers.
    pub server_route_moved: bool,
    pub summary: String,
}

/// Pure diff: `None` when nothing material changed and the route to the
/// server did not move (a burst of self-inflicted route churn — our own
/// re-assert waves — lands here). A summary of a change that lost an address
/// ends naming the interfaces that lost one (FR-165 P0, [`lost_suffix`]).
pub(crate) fn diff(
    prev: &NetSnapshot,
    next: &NetSnapshot,
    saw_addr: bool,
    saw_iface: bool,
) -> Option<NetDelta> {
    // FR-97 N14 — the uplink beneath an active exit moving is the network
    // moving, though the lookup still answers with our own TUN.
    let uplink_moved = prev.uplink_v4 != next.uplink_v4 || prev.uplink_v6 != next.uplink_v6;
    let default_route_moved =
        prev.default_v4 != next.default_v4 || prev.default_v6 != next.default_v6 || uplink_moved;
    // FR-33 — a capture appearing or clearing is MATERIAL (it decides whether
    // the LAN tier can ever work) but keys no socket, so it never lifts the
    // severity on its own; it is named in the summary either way, which is
    // the one onset / one clear line the operator gets.
    let captures_changed = prev.lan_captures != next.lan_captures;
    let count =
        |s: &NetSnapshot| -> usize { s.ifaces.values().map(|i| i.v4.len() + i.v6_count).sum() };
    let (mut added, mut removed) = (0usize, 0usize);
    for (name, ni) in &next.ifaces {
        match prev.ifaces.get(name) {
            Some(pi) => {
                added += ni.v4.iter().filter(|a| !pi.v4.contains(a)).count();
                removed += pi.v4.iter().filter(|a| !ni.v4.contains(a)).count();
                added += ni.v6_count.saturating_sub(pi.v6_count);
                removed += pi.v6_count.saturating_sub(ni.v6_count);
            }
            None => added += ni.v4.len() + ni.v6_count,
        }
    }
    for (name, pi) in &prev.ifaces {
        if !next.ifaces.contains_key(name) {
            removed += pi.v4.len() + pi.v6_count;
        }
    }
    // FR-156 P2b1b — the route toward a server address both snapshots hold
    // moved: another interface, another gateway, or a lookup that newly fails
    // or newly answers. An address in one snapshot only moved nothing: it is a
    // new address's baseline, or one no longer kept.
    let server_route_move = next
        .server_routes
        .iter()
        .find(|(addr, now)| prev.server_routes.get(*addr).is_some_and(|was| was != *now));
    let server_route_moved = server_route_move.is_some();
    let material = default_route_moved || added > 0 || removed > 0 || captures_changed;
    if !material && !server_route_moved {
        return None;
    }
    let severity = if default_route_moved || removed > 0 {
        Severity::Major
    } else {
        Severity::Minor
    };
    let server_note = match server_route_move {
        Some((addr, now)) => format!(
            " server={addr} via {}",
            now.as_ref().map(|d| d.ifref.as_str()).unwrap_or("-")
        ),
        None => String::new(),
    };
    let capture_note = if captures_changed {
        match next.lan_captures.first() {
            Some(c) => format!(
                " lan_capture={} via {}",
                c.prefix,
                c.via_name.as_deref().unwrap_or(c.via_ifref.as_str())
            ),
            None => " lan_capture=clear".to_string(),
        }
    } else {
        String::new()
    };
    // Named only while it differs from the default (an exit is active), so a
    // host without one logs exactly what it logged before.
    let uplink_note = if next.uplink_v4 == next.default_v4 {
        String::new()
    } else {
        format!(
            " uplink={}",
            next.uplink_v4
                .as_ref()
                .map(|d| d.ifref.as_str())
                .unwrap_or("-")
        )
    };
    // FR-165 P0 — which interfaces lost an address, last, so every word before
    // it reads as it did.
    let lost_note = lost_suffix(prev, next);
    let summary = format!(
        "default_moved={default_route_moved} v4_default={}{uplink_note} addrs +{added}/-{removed} ifaces={} (was {}, addrs {}→{}){capture_note}{server_note}{lost_note}",
        next.default_v4
            .as_ref()
            .map(|d| d.ifref.as_str())
            .unwrap_or("-"),
        next.ifaces.len(),
        prev.ifaces.len(),
        count(prev),
        count(next),
    );
    Some(NetDelta {
        severity,
        material,
        default_route_moved,
        addrs_added: added,
        addrs_removed: removed,
        saw_addr_signal: saw_addr,
        saw_iface_signal: saw_iface,
        own_capture_only: default_route_moved && !uplink_moved && removed == 0,
        control_path_moved: default_route_moved
            || server_route_moved
            || lost_on_control_path(prev, next),
        server_route_moved,
        summary,
    })
}

/// FR-165 P0 — the interfaces that lost an address between two snapshots, in
/// name order. An interface that ended lost every address it held; one that
/// stayed lost an IPv4 address, or some of its IPv6 ones.
fn lost_ifaces<'a>(
    prev: &'a NetSnapshot,
    next: &'a NetSnapshot,
) -> impl Iterator<Item = (&'a String, &'a IfaceSnap)> + 'a {
    prev.ifaces
        .iter()
        .filter(move |(name, was)| match next.ifaces.get(*name) {
            Some(now) => was.v4.iter().any(|a| !now.v4.contains(a)) || now.v6_count < was.v6_count,
            None => !was.v4.is_empty() || was.v6_count > 0,
        })
}

/// FR-165 P0 — how many of the interfaces that lost an address a summary
/// names before it counts the rest.
const LOST_NAMED: usize = 2;

/// FR-165 P0 — the summary's ` lost=<iface>[,<iface>][,+n]`: the interfaces
/// that lost an address ([`lost_ifaces`]), [`LOST_NAMED`] of them by name and
/// then how many more. Empty when none did. Log text only: no verdict reads
/// it, and a change that lost nothing logs exactly what it logged before.
fn lost_suffix(prev: &NetSnapshot, next: &NetSnapshot) -> String {
    let lost: Vec<&str> = lost_ifaces(prev, next)
        .map(|(name, _)| name.as_str())
        .collect();
    if lost.is_empty() {
        return String::new();
    }
    let named = lost[..lost.len().min(LOST_NAMED)].join(",");
    match lost.len().saturating_sub(LOST_NAMED) {
        0 => format!(" lost={named}"),
        more => format!(" lost={named},+{more}"),
    }
}

/// FR-156 D6 — was an address lost on an interface the control path leaves
/// by: the far lookup's, the uplink's, for either family, or (FR-156 P2b1b)
/// a route to the server's, before or after the change? An interface that
/// ended lost every address it held ([`lost_ifaces`]). A container's, a pod's
/// or a WSL adapter's interface carries none of them, so its end is a Major
/// (any address lost) and no move of the control path.
fn lost_on_control_path(prev: &NetSnapshot, next: &NetSnapshot) -> bool {
    let path: Vec<&str> = [prev, next]
        .into_iter()
        .flat_map(|s| {
            [&s.default_v4, &s.default_v6, &s.uplink_v4, &s.uplink_v6]
                .into_iter()
                .chain(s.server_routes.values())
        })
        .flatten()
        .map(|d| d.ifref.as_str())
        .collect();
    lost_ifaces(prev, next).any(|(name, was)| path.contains(&iface_ref(name, was.index).as_str()))
}

/// FR-165 P1's switch, `ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN` (default on).
/// Off, the flap cooldown is split as it was before P1: every Major that is
/// not only our own exit's capture spends the window a real move needs
/// ([`spends_real_window`]).
fn path_cooldown_enabled() -> bool {
    crate::env::flag(crate::env::OVERLAY_NETMON_PATH_COOLDOWN, true)
}

/// FR-165 P1 — does this Major spend the window a real move needs? A real
/// move does: one that moved the control path
/// ([`NetDelta::control_path_moved`]) and was not only our own exit's capture
/// ([`NetDelta::own_capture_only`]). An interface ending off the control path,
/// a container's veth, a pod's or a WSL switch, is still a Major, but no move
/// of the control path. Before P1 it spent the window all the same, and a
/// full-tunnel VPN that connected in the next 120 s was demoted to a Minor,
/// which the heavy lanes skip. With `path_cooldown` off
/// ([`path_cooldown_enabled`]) every Major that is not only our own capture
/// spends it, as before.
fn spends_real_window(
    own_capture_only: bool,
    control_path_moved: bool,
    path_cooldown: bool,
) -> bool {
    !own_capture_only && (control_path_moved || !path_cooldown)
}

/// FR-97 N14, FR-165 P1 — does the flap cooldown demote this Major? A real
/// move ([`spends_real_window`]) is damped by the last real move alone, so a
/// default route that flaps, every flip of it a real move, still publishes
/// one Major per window. Every other Major, our own exit's capture coming or
/// going and an interface ending off the control path alike, is damped by ANY
/// recent Major and opens no window for a real move: a storm of them
/// publishes one per window, and a real move after one is published. So at
/// most two are published per window, the bound N14 already allowed. Before
/// N14 the exit's own activation spent the window: on the field's Linux
/// client an uplink move 13 s later was demoted, and the control WS waited
/// 59 s for its keepalive instead of being probed at once.
fn major_demoted(real: bool, since_any: Option<Duration>, since_real: Option<Duration>) -> bool {
    major_cooldown_active(if real { since_real } else { since_any })
}

/// When netstate last saw each kind of move, in millis since [`mono_base`]; 0 =
/// never. Plain atomics (not part of the handle) so non-subscribers — the
/// self-updater's defer gate — can ask "did the network just move?" without
/// holding a broadcast receiver. The monitor writes them itself, before it
/// sends the delta, so a reader of them cannot lag. The process has one
/// ([`STAMPS`]); a test hands its monitor its own.
struct Stamps {
    /// The last material MAJOR delta, as published: after the flap cooldown.
    major: std::sync::atomic::AtomicU64,
    /// FR-156 D6 — the last delta that moved the control path
    /// ([`NetDelta::control_path_moved`]).
    control_path: std::sync::atomic::AtomicU64,
}

static STAMPS: Stamps = Stamps::new();

impl Stamps {
    const fn new() -> Self {
        Self {
            major: std::sync::atomic::AtomicU64::new(0),
            control_path: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn stamp(at: &std::sync::atomic::AtomicU64) {
        let ms = mono_base().elapsed().as_millis() as u64;
        // ms == 0 only within the first millisecond of process life; saturate to
        // 1 so "never" (0) stays unambiguous.
        at.store(ms.max(1), std::sync::atomic::Ordering::Relaxed);
    }

    fn within(at: &std::sync::atomic::AtomicU64, window: Duration) -> bool {
        let ms = at.load(std::sync::atomic::Ordering::Relaxed);
        if ms == 0 {
            return false;
        }
        mono_base()
            .elapsed()
            .saturating_sub(Duration::from_millis(ms))
            < window
    }

    fn major_within(&self, window: Duration) -> bool {
        Self::within(&self.major, window)
    }

    fn control_path_within(&self, window: Duration) -> bool {
        Self::within(&self.control_path, window)
    }
}

fn mono_base() -> std::time::Instant {
    static BASE: OnceLock<std::time::Instant> = OnceLock::new();
    *BASE.get_or_init(std::time::Instant::now)
}

/// `true` when a material MAJOR network change was published within
/// `window`. `false` when netstate is off or no Major was ever seen. R5b read
/// it until FR-156 D6, which reads [`last_control_path_move_within`] instead
/// unless its switch is off.
pub fn last_major_within(window: Duration) -> bool {
    STAMPS.major_within(window)
}

/// FR-156 D6 — `true` when the control path moved within `window`
/// ([`NetDelta::control_path_moved`]). R5b's reader: the self-updater defers a
/// daemon restart while a transition is fresh — a restart there forfeits every
/// ESTABLISHED (grandfathered) flow and, on a corp path that blackholes fresh
/// TLS, locks the machine out until the next transition (field 2026-08-16).
/// `false` when netstate is off or the control path never moved.
pub fn last_control_path_move_within(window: Duration) -> bool {
    STAMPS.control_path_within(window)
}

// ── FR-156 P2b1b: the route to the server ────────────────────────────────

/// FR-156 P2b1b's switch, `ROOMLERD_UPDATE_SERVER_ROUTE` (default on). Off,
/// netstate keeps no control connection's address and looks up no route
/// toward one, and the control path is P2b1's: the far lookup and the uplink
/// beneath an exit.
fn server_route_enabled() -> bool {
    crate::env::flag(crate::env::UPDATE_SERVER_ROUTE, true)
}

/// FR-156 P2b1b — the most servers whose addresses are kept, and so the most
/// route lookups toward a server one sample adds. A process dials one server
/// per organization it is enrolled in, most often the same one for all.
const CONTROL_PEERS_CAP: usize = 8;

/// FR-156 P2b1b — the address each server's control connection last reached,
/// by the server's `host:port`, the server connected longest ago first.
#[derive(Debug, Default)]
struct ControlPeers(Vec<(String, IpAddr)>);

impl ControlPeers {
    /// A control connection to `server` reached `peer`. It replaces the
    /// address that server had: a closed socket's address stays until then,
    /// since the redial goes where the last connect went. A new server past
    /// [`CONTROL_PEERS_CAP`] pushes out the one connected longest ago. A
    /// loopback address is no route off the host (a one-row Mac's GUI worker
    /// dials its stand-in there, FR-43 P3a), so it is not kept. An IPv4
    /// address a dual-stack socket reports as IPv6 is kept as the IPv4 one it
    /// is, the address a route lookup takes. `true` when `peer` is new to the
    /// addresses kept: its route needs a baseline.
    fn note(&mut self, server: &str, peer: IpAddr) -> bool {
        let peer = peer.to_canonical();
        if peer.is_loopback() || peer.is_unspecified() {
            return false;
        }
        let new = !self.0.iter().any(|(_, kept)| *kept == peer);
        self.0.retain(|(kept, _)| kept != server);
        self.0.push((server.to_string(), peer));
        if self.0.len() > CONTROL_PEERS_CAP {
            self.0.remove(0);
        }
        new
    }

    /// The addresses kept, each once.
    fn addrs(&self) -> Vec<IpAddr> {
        let mut out: Vec<IpAddr> = Vec::with_capacity(self.0.len());
        for (_, peer) in &self.0 {
            if !out.contains(peer) {
                out.push(*peer);
            }
        }
        out
    }
}

fn control_peers() -> &'static std::sync::Mutex<ControlPeers> {
    static PEERS: OnceLock<std::sync::Mutex<ControlPeers>> = OnceLock::new();
    PEERS.get_or_init(Default::default)
}

/// The monitor's raw feed, held weakly: it must never keep the feed open,
/// since the monitor stops when its OS backend's sender goes (#4435), and a
/// connect after that has no monitor to ask.
static FEED: OnceLock<mpsc::WeakUnboundedSender<(RawSignal, String)>> = OnceLock::new();

/// FR-156 P2b1b — a control connection of this process, to `server`
/// (`host:port`), is connected to `peer`: its TCP peer, the server's own
/// address. netstate looks up the route toward it at each sample, beside the
/// far lookup ([`NetSnapshot::server_routes`]). An address new to netstate is
/// looked up at once, as its baseline: netstate starts before the first
/// connect, and the next OS change may be the very move the update gate
/// waits out. Nothing with the switch off ([`server_route_enabled`]).
pub fn note_control_peer(server: &str, peer: std::net::SocketAddr) {
    if !server_route_enabled() {
        return;
    }
    let new = control_peers()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .note(server, peer.ip());
    if new && let Some(feed) = FEED.get().and_then(|weak| weak.upgrade()) {
        let _ = feed.send((RawSignal::ControlPeer, String::new()));
    }
}

/// The route lookup toward each address [`note_control_peer`] keeps, as a
/// sample takes it: none with the switch off.
fn sample_server_routes() -> ServerRoutes {
    let addrs = control_peers()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .addrs();
    server_lookups(server_route_enabled(), &addrs, route_lookup)
}

/// `lookup` toward each of `addrs`, once each; none at all when `on` is false
/// (the switch off).
fn server_lookups(
    on: bool,
    addrs: &[IpAddr],
    lookup: impl Fn(IpAddr) -> Option<DefaultRoute>,
) -> ServerRoutes {
    if !on {
        return ServerRoutes::new();
    }
    addrs.iter().map(|&addr| (addr, lookup(addr))).collect()
}

/// `prev` with the routes of `looked_up` it holds none for: the baselines of
/// new addresses. A route it holds stays as it was, so a move since it was
/// sampled is still the next sample's to see.
fn with_baselines(prev: &NetSnapshot, looked_up: ServerRoutes) -> NetSnapshot {
    let mut base = prev.clone();
    for (addr, route) in looked_up {
        base.server_routes.entry(addr).or_insert(route);
    }
    base
}

/// A subscriber's view: the latest snapshot (always readable) + the delta
/// wake-up stream. On `broadcast::error::RecvError::Lagged`, reconcile from
/// [`Self::snapshot`] — state is never lost, only wake-ups.
pub struct NetstateHandle {
    snap_rx: watch::Receiver<Arc<NetSnapshot>>,
    deltas: broadcast::Sender<NetDelta>,
}

impl NetstateHandle {
    pub fn subscribe(&self) -> broadcast::Receiver<NetDelta> {
        self.deltas.subscribe()
    }
    #[allow(dead_code)] // consumed by the PR-2 subscribers
    pub fn snapshot(&self) -> Arc<NetSnapshot> {
        self.snap_rx.borrow().clone()
    }
}

/// Yield the summary of the next MATERIAL+MAJOR delta on `rx`; pend forever
/// when there is no subscription (or after the monitor closes — `rx` is set
/// to `None` so callers stop polling a dead channel). Minor/immaterial
/// deltas are absorbed. `Lagged` is treated AS a Major ("we may have missed
/// one" — the conservative read for consumers that use this to react
/// FASTER; a spurious early retry costs one attempt, a missed transition
/// costs the whole backoff). Cancel-safe (broadcast `recv` is cancel-safe),
/// so it can sit in a `tokio::select!` arm against a backoff sleep — the
/// tunnel flow supervisor + route reconciler pattern (R1, 2026-08-25).
pub async fn next_major(rx: &mut Option<broadcast::Receiver<NetDelta>>) -> String {
    use tokio::sync::broadcast::error::RecvError;
    while let Some(r) = rx.as_mut() {
        let read = r.recv().await;
        if matches!(read, Err(RecvError::Closed)) {
            *rx = None;
            break;
        }
        if MoveKind::Major.seen_in(&read) {
            return match read {
                Ok(d) => d.summary,
                Err(_) => "netstate deltas lagged — assuming a Major happened".to_string(),
            };
        }
    }
    std::future::pending().await
}

/// FR-156 D6 — the two moves a reader of the delta stream can wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveKind {
    /// A material MAJOR, as published (after the flap cooldown): the move
    /// every subscriber reads.
    Major,
    /// A move of the control path ([`NetDelta::control_path_moved`]): the
    /// move the update gate waits out ([`last_control_path_move_within`]).
    ControlPath,
}

impl MoveKind {
    /// Did this read of the delta stream see a move of this kind? A lag counts
    /// as one of either kind, the conservative read: a delta lost to it may
    /// have been one. A closed stream is none. A move of the route to the
    /// server alone is immaterial and a move of the control path (FR-156
    /// P2b1b).
    pub fn seen_in(self, read: &Result<NetDelta, broadcast::error::RecvError>) -> bool {
        use tokio::sync::broadcast::error::RecvError;
        match read {
            Ok(d) => match self {
                MoveKind::Major => d.material && d.severity == Severity::Major,
                MoveKind::ControlPath => d.control_path_moved,
            },
            Err(RecvError::Lagged(_)) => true,
            Err(RecvError::Closed) => false,
        }
    }
}

/// The process-wide instance, spawned lazily on first call (needs a tokio
/// context). `None` = disabled by config or the OS backend failed to
/// register — subscribers keep their timer fallbacks.
pub fn handle() -> Option<&'static NetstateHandle> {
    static INSTANCE: OnceLock<Option<NetstateHandle>> = OnceLock::new();
    INSTANCE.get_or_init(spawn).as_ref()
}

fn spawn() -> Option<NetstateHandle> {
    if !netmon_enabled() {
        debug!("netstate: disabled (ROOMLERD_OVERLAY_NETMON=0)");
        return None;
    }
    let (raw_tx, raw_rx) = mpsc::unbounded_channel();
    // FR-156 P2b1b — a connect asks for its new address's baseline here.
    let _ = FEED.set(raw_tx.downgrade());
    let _guard = backend::spawn(raw_tx)?;
    let initial = Arc::new(sample_snapshot());
    let (snap_tx, snap_rx) = watch::channel(initial.clone());
    let (delta_tx, _keepalive_rx) = broadcast::channel(16);
    info!(
        ifaces = initial.ifaces.len(),
        v4_default = initial
            .default_v4
            .as_ref()
            .map(|d| d.ifref.as_str())
            .unwrap_or("-"),
        "netstate: network monitor up (one OS registration, process-wide)"
    );
    tokio::spawn(monitor(raw_rx, snap_tx, delta_tx.clone(), _guard, initial));
    Some(NetstateHandle {
        snap_rx,
        deltas: delta_tx,
    })
}

async fn monitor(
    raw_rx: mpsc::UnboundedReceiver<(RawSignal, String)>,
    snap_tx: watch::Sender<Arc<NetSnapshot>>,
    delta_tx: broadcast::Sender<NetDelta>,
    _guard: backend::BackendGuard,
    prev: Arc<NetSnapshot>,
) {
    run_monitor(raw_rx, snap_tx, delta_tx, prev, sample_snapshot).await
}

/// The monitor loop, with the sampler passed in so a test can stand in a slow
/// one. `monitor` keeps the OS registration alive for exactly as long as this
/// runs.
async fn run_monitor(
    raw_rx: mpsc::UnboundedReceiver<(RawSignal, String)>,
    snap_tx: watch::Sender<Arc<NetSnapshot>>,
    delta_tx: broadcast::Sender<NetDelta>,
    prev: Arc<NetSnapshot>,
    sampler: fn() -> NetSnapshot,
) {
    let stop = stop_mark().subscribe();
    run_monitor_until(
        raw_rx,
        snap_tx,
        delta_tx,
        prev,
        sampler,
        sample_server_routes,
        path_cooldown_enabled,
        stop,
        &STAMPS,
    )
    .await
}

/// [`run_monitor`], with the server lookups a new control address's baseline
/// takes, FR-165 P1's switch it reads on each delta, the stop mark it reads
/// and the stamps it writes passed in. A test stands in its own, because the
/// process's mark is never cleared, its stamps are the update gate's, and its
/// switch is the process's environment.
#[allow(clippy::too_many_arguments)]
async fn run_monitor_until(
    mut raw_rx: mpsc::UnboundedReceiver<(RawSignal, String)>,
    snap_tx: watch::Sender<Arc<NetSnapshot>>,
    delta_tx: broadcast::Sender<NetDelta>,
    mut prev: Arc<NetSnapshot>,
    sampler: fn() -> NetSnapshot,
    server_sampler: fn() -> ServerRoutes,
    path_cooldown: fn() -> bool,
    stop: watch::Receiver<bool>,
    stamps: &'static Stamps,
) {
    let quiet = debounce();
    let mut last_major_pub: Option<tokio::time::Instant> = None;
    // FR-97 N14, FR-165 P1 — the last Major that spent the real window.
    let mut last_real_major_pub: Option<tokio::time::Instant> = None;
    loop {
        let Some((first, _detail)) = raw_rx.recv().await else {
            feed_closed(*stop.borrow(), false);
            return;
        };
        let mut saw_addr = first == RawSignal::Addr;
        let mut saw_iface = first == RawSignal::Iface;
        // FR-156 P2b1b — a signal from the OS, and not only a control
        // connection's new address.
        let mut saw_os = first != RawSignal::ControlPeer;
        let mut absorbed = 0usize;
        let cap = tokio::time::Instant::now() + DEBOUNCE_CAP;
        loop {
            match tokio::time::timeout(quiet, raw_rx.recv()).await {
                Ok(Some((sig, _))) => {
                    saw_addr |= sig == RawSignal::Addr;
                    saw_iface |= sig == RawSignal::Iface;
                    saw_os |= sig != RawSignal::ControlPeer;
                    absorbed += 1;
                    if tokio::time::Instant::now() >= cap {
                        break;
                    }
                }
                Ok(None) => {
                    feed_closed(*stop.borrow(), true);
                    return;
                }
                Err(_) => break, // quiet period elapsed
            }
        }
        if !saw_os {
            // FR-156 P2b1b — only control connections' new addresses: their
            // routes are looked up now, on the blocking pool as a sample is,
            // as their baselines. The OS said nothing, so nothing else is
            // sampled, and nothing is published.
            let looked_up = match tokio::task::spawn_blocking(server_sampler).await {
                Ok(routes) => routes,
                Err(e) if e.is_panic() => {
                    warn!(
                        "netstate: the network sample panicked — monitor stopping (subscribers degrade to timers)"
                    );
                    return;
                }
                Err(_) => {
                    debug!("netstate: the runtime is shutting down — monitor stopping");
                    return;
                }
            };
            debug!(
                servers = looked_up.len(),
                absorbed,
                "netstate: a control connection reached a new address — its route is looked up as a baseline"
            );
            prev = Arc::new(with_baselines(&prev, looked_up));
            continue;
        }
        // #3018 — sampled on the blocking pool, never on a runtime worker. The
        // sample runs `route -n get` (macOS) or `ip route get` (Linux) two to
        // six times, and on Windows reads the route table and may repair a LAN
        // route; inline, every burst of a carrier flap held a worker through all
        // of it.
        let started = std::time::Instant::now();
        let next = match tokio::task::spawn_blocking(sampler).await {
            Ok(snapshot) => Arc::new(snapshot),
            // The monitor stops, as it did when the sample panicked inline. The
            // panic hook has recorded it once; a sampler that panics on every
            // burst must not record a crash on every burst.
            Err(e) if e.is_panic() => {
                warn!(
                    "netstate: the network sample panicked — monitor stopping (subscribers degrade to timers)"
                );
                return;
            }
            Err(_) => {
                debug!("netstate: the runtime is shutting down — monitor stopping");
                return;
            }
        };
        let took = started.elapsed();
        let sample_ms = took.as_millis() as u64;
        if took >= SLOW_SAMPLE {
            warn!(
                sample_ms,
                absorbed, "netstate: a network sample was slow (normally milliseconds)"
            );
        }
        match diff(&prev, &next, saw_addr, saw_iface) {
            Some(mut delta) => {
                // FR-165 P1 — which window this Major spends, read after the
                // diff and before the cooldown decides.
                let real = spends_real_window(
                    delta.own_capture_only,
                    delta.control_path_moved,
                    path_cooldown(),
                );
                // Flap damping — see MAJOR_PUBLISH_COOLDOWN. Demotion keeps
                // the wake-up flowing; only the heavy lanes are spared.
                if delta.material
                    && delta.severity == Severity::Major
                    && major_demoted(
                        real,
                        last_major_pub.map(|t| t.elapsed()),
                        last_real_major_pub.map(|t| t.elapsed()),
                    )
                {
                    delta.severity = Severity::Minor;
                    delta.summary = format!("{} [major demoted: flap cooldown]", delta.summary);
                }
                // FR-156 P2b1b — a move of the route to the server alone is
                // immaterial, and says so on a line of its own: every
                // "network changed" line stays a material change, as
                // `scripts/fr65-stall-census.cjs` reads them.
                // FR-165 P1 — `real_move` is `real`: which window this change
                // spends under the policy in force. True for a real move: as
                // a published Major it spent the window a real move needs,
                // and a demoted one was damped by that window. False for our
                // own exit's capture and an end off the control path, which
                // spend only the window of any Major. A Minor spends neither,
                // and the field names its class alone. With the switch off it
                // reads the split from before P1: every Major but our own
                // exit's capture is a real move.
                if delta.material {
                    info!(
                        severity = ?delta.severity,
                        control_path = delta.control_path_moved,
                        real_move = real,
                        server_route = delta.server_route_moved,
                        absorbed,
                        sample_ms,
                        %delta.summary,
                        "netstate: network changed"
                    );
                } else {
                    info!(
                        severity = ?delta.severity,
                        control_path = delta.control_path_moved,
                        real_move = real,
                        server_route = delta.server_route_moved,
                        absorbed,
                        sample_ms,
                        %delta.summary,
                        "netstate: the route to the server moved"
                    );
                }
                if delta.material && delta.severity == Severity::Major {
                    let now = tokio::time::Instant::now();
                    last_major_pub = Some(now);
                    if real {
                        last_real_major_pub = Some(now);
                    }
                    Stamps::stamp(&stamps.major);
                }
                // FR-156 D6 — not damped. The cooldown spares the heavy lanes
                // a storm of Majors; this stamp fires nothing, and damped, a
                // move of the control path would hide behind a Major inside
                // its window: a second move of the lookup, or our own exit's
                // capture after a container's end (FR-165 P1).
                // FR-156 P2b1b: nor does it ask for a material change, since a
                // move of the route to the server alone is immaterial.
                if delta.control_path_moved {
                    Stamps::stamp(&stamps.control_path);
                }
                let _ = snap_tx.send(next.clone());
                let _ = delta_tx.send(delta); // no receivers = fine
            }
            None => {
                // Snapshot-invisible churn (an erased peer /32, our own
                // re-assert wave) — still a wake-up, flagged immaterial.
                debug!(
                    absorbed,
                    sample_ms, "netstate: signal burst with no snapshot-visible change"
                );
                let _ = delta_tx.send(NetDelta {
                    severity: Severity::Minor,
                    material: false,
                    default_route_moved: false,
                    addrs_added: 0,
                    addrs_removed: 0,
                    saw_addr_signal: saw_addr,
                    saw_iface_signal: saw_iface,
                    own_capture_only: false,
                    control_path_moved: false,
                    server_route_moved: false,
                    summary: format!("route churn, no snapshot delta ({} signals)", absorbed + 1),
                });
            }
        }
        prev = next;
    }
}

/// #4435 — the monitor's feed closed, and the monitor stops. At the process's
/// stop that is the stop's own doing, and one line at INFO says so: the unix
/// backend's supervisor ends its reader, the feed's only sender, once it has
/// read the stop mark (`STOP_GRACE`), and the runtime's shutdown, which drops
/// that reader too, comes after the daemon's run loop has marked the stop
/// ([`note_stopping`]). So the mark is set before the close can be seen, and
/// this reads it after. While the process runs, a closed feed is a failure,
/// and subscribers fall back to their timers: the WARN, in its words as
/// before, so a grep for it still finds it.
fn feed_closed(stopping: bool, mid_burst: bool) {
    if stopping {
        info!(
            mid_burst,
            "netstate: the network monitor stops with the process (#4435)"
        );
    } else if mid_burst {
        warn!("netstate: OS backend channel closed mid-burst — monitor stopping");
    } else {
        warn!(
            "netstate: OS backend channel closed — monitor stopping (subscribers degrade to timers)"
        );
    }
}

/// Sample the CURRENT network state. Interfaces via `if_addrs` (portable);
/// effective default routes via a route lookup per family.
pub fn sample_snapshot() -> NetSnapshot {
    let mut ifaces: BTreeMap<String, IfaceSnap> = BTreeMap::new();
    // FR-33 — (name, ifindex, address, prefix length) per LAN v4 address, for
    // the capture probe below.
    let mut lan_v4: Vec<(String, Option<u32>, std::net::Ipv4Addr, u8)> = Vec::new();
    if let Ok(addrs) = if_addrs::get_if_addrs() {
        for a in addrs {
            let slot = ifaces.entry(a.name.clone()).or_default();
            slot.vpn_class = super::direct::lan_iface_denied(&a.name, "");
            slot.index = slot.index.or(a.index);
            match a.addr {
                if_addrs::IfAddr::V4(v4) => {
                    if !v4.ip.is_loopback() {
                        slot.v4.push(v4.ip);
                        lan_v4.push((a.name.clone(), a.index, v4.ip, v4.prefixlen));
                    }
                }
                if_addrs::IfAddr::V6(v6) => {
                    if !v6.ip.is_loopback() {
                        slot.v6_count += 1;
                    }
                }
            }
        }
        for s in ifaces.values_mut() {
            s.v4.sort_unstable();
        }
    }
    // A LAN interface whose OWN prefix route is dead (its next hop is not on
    // that LAN) is repaired first, so the capture probe below sees the table
    // as it now is. Narrow by construction: it never routes around another
    // interface's capture (`lan_repair` module docs).
    #[cfg(windows)]
    {
        let lan_only: Vec<_> = lan_v4
            .iter()
            .filter(|(name, ..)| !ifaces.get(name).is_some_and(|i| i.vpn_class))
            .cloned()
            .collect();
        super::lan_repair::reconcile(&lan_only);
    }
    let lan_captures = if crate::env::flag("OVERLAY_LAN_CAPTURE_PROBE", true) {
        detect_lan_captures(&lan_v4, &ifaces)
    } else {
        Vec::new()
    };
    let default_v4 = default_route(false);
    let default_v6 = default_route(true);
    NetSnapshot {
        ifaces,
        uplink_v4: uplink_beneath_own(default_v4.as_ref(), false),
        uplink_v6: uplink_beneath_own(default_v6.as_ref(), true),
        default_v4,
        default_v6,
        server_routes: sample_server_routes(),
        lan_captures,
    }
}

/// FR-97 N14 — the route beneath our own adapter when the default lookup
/// lands on one ([`NetSnapshot::uplink_v4`]), else the default itself. Read
/// by the code the exemption pins use (`tun::uplink_beneath`), so the
/// network monitor and the pins agree on what the uplink is.
/// `ROOMLERD_OVERLAY_NETMON_UPLINK=0` puts netstate back to the lookup alone.
fn uplink_beneath_own(default: Option<&DefaultRoute>, v6: bool) -> Option<DefaultRoute> {
    #[cfg(feature = "overlay-l3")]
    if let Some(d) = default
        && crate::env::flag("OVERLAY_NETMON_UPLINK", true)
        && super::tun::is_own_ifref(&d.ifref)
    {
        return super::tun::uplink_beneath(v6)
            .map(|(ifref, gateway)| DefaultRoute { ifref, gateway });
    }
    #[cfg(not(feature = "overlay-l3"))]
    let _ = v6;
    default.cloned()
}

/// FR-33 — one route lookup per LAN v4 address: does a packet to a neighbour
/// inside our own prefix leave through the interface that owns the address?
/// Link-local, loopback, point-to-point (/31, /32) and name-classified VPN
/// adapters are skipped: none of them is a LAN a peer could be on.
fn detect_lan_captures(
    lan_v4: &[(String, Option<u32>, std::net::Ipv4Addr, u8)],
    ifaces: &BTreeMap<String, IfaceSnap>,
) -> Vec<LanCapture> {
    let mut out: Vec<LanCapture> = Vec::new();
    for (name, index, ip, plen) in lan_v4 {
        if *plen == 0 || *plen >= 31 || ip.is_link_local() || ip.is_loopback() {
            continue;
        }
        if ifaces.get(name).is_some_and(|i| i.vpn_class) {
            continue;
        }
        let Some(hit) = route_lookup(IpAddr::V4(neighbour_in_prefix(*ip, *plen))) else {
            continue;
        };
        let owner_ref = owner_ifref(name, *index);
        if hit.ifref == owner_ref {
            continue;
        }
        // A SIBLING is not a capture: a docked laptop with Wi-Fi and Ethernet
        // on the same LAN routes the neighbour through whichever the OS
        // prefers, and that interface reaches the LAN just as well. What
        // makes a capture is the selected interface holding NO address in
        // the prefix — a VPN adapter's tunnel address never does. Load-
        // bearing since P2 turned the verdict into an eligibility gate.
        if selected_holds_prefix(&hit.ifref, *ip, *plen, lan_v4) {
            continue;
        }
        let prefix = format!("{}/{}", network_of(*ip, *plen), plen);
        if out.iter().any(|c| c.prefix == prefix && &c.owner == name) {
            continue;
        }
        let via_name = name_for_ifref(&hit.ifref, lan_v4);
        out.push(LanCapture {
            prefix,
            owner: name.clone(),
            via_ifref: hit.ifref,
            via_name,
        });
    }
    out
}

/// Does the interface [`route_lookup`] selected (`ifref`) itself hold an
/// address inside `ip/plen`? True for a same-LAN sibling (Wi-Fi + Ethernet on
/// one switch); false for a VPN adapter, whose address lives in the corporate
/// pool — the discriminator between "the OS prefers the other NIC" and "the
/// tunnel swallowed the LAN".
fn selected_holds_prefix(
    ifref: &str,
    ip: std::net::Ipv4Addr,
    plen: u8,
    lan_v4: &[(String, Option<u32>, std::net::Ipv4Addr, u8)],
) -> bool {
    let net = network_of(ip, plen);
    lan_v4
        .iter()
        .any(|(n, i, a, _)| owner_ifref(n, *i) == ifref && network_of(*a, plen) == net)
}

/// The identity [`route_lookup`] reports for an interface: ifindex on Windows
/// (falling back to the name when `if_addrs` has none), the name elsewhere.
#[cfg(windows)]
fn owner_ifref(name: &str, index: Option<u32>) -> String {
    index
        .map(|i| i.to_string())
        .unwrap_or_else(|| name.to_string())
}
#[cfg(not(windows))]
fn owner_ifref(name: &str, _index: Option<u32>) -> String {
    name.to_string()
}

/// FR-156 D6 — the identity [`route_lookup`] names the interface of a
/// [`NetSnapshot::ifaces`] key by: [`owner_ifref`]'s, except that on Linux an
/// alias's key (`eth0:1`, `if_addrs`' name for an address labelled on `eth0`)
/// names its device. A device's name never holds a colon, and `ip route get`
/// names the device.
#[cfg(windows)]
fn iface_ref(name: &str, index: Option<u32>) -> String {
    owner_ifref(name, index)
}
#[cfg(not(windows))]
fn iface_ref(name: &str, index: Option<u32>) -> String {
    let device = name.split_once(':').map_or(name, |(device, _label)| device);
    owner_ifref(device, index)
}

/// Map a lookup's `ifref` back to an interface name where the identity is an
/// index (Windows); on Unix the ref already IS the name.
#[cfg(windows)]
fn name_for_ifref(
    ifref: &str,
    lan_v4: &[(String, Option<u32>, std::net::Ipv4Addr, u8)],
) -> Option<String> {
    let idx: u32 = ifref.parse().ok()?;
    lan_v4
        .iter()
        .find(|(_, i, _, _)| *i == Some(idx))
        .map(|(n, _, _, _)| n.clone())
}
#[cfg(not(windows))]
fn name_for_ifref(
    ifref: &str,
    _lan_v4: &[(String, Option<u32>, std::net::Ipv4Addr, u8)],
) -> Option<String> {
    Some(ifref.to_string())
}

/// The network address of `ip/plen`.
fn network_of(ip: std::net::Ipv4Addr, plen: u8) -> std::net::Ipv4Addr {
    let mask: u32 = if plen == 0 {
        0
    } else {
        u32::MAX << (32 - plen as u32)
    };
    std::net::Ipv4Addr::from(u32::from(ip) & mask)
}

/// A host address inside our own prefix that is neither us, the network nor
/// the broadcast: flip the lowest bit, and if that lands on the network or
/// broadcast address, flip the second bit instead. A fixed target inside the
/// prefix is what makes the lookup answer "where would a LAN peer's packet
/// go" without depending on any peer actually existing.
fn neighbour_in_prefix(ip: std::net::Ipv4Addr, plen: u8) -> std::net::Ipv4Addr {
    let net = u32::from(network_of(ip, plen));
    let bcast = net | (u32::MAX >> plen as u32);
    let a = u32::from(ip) ^ 1;
    let pick = if a == net || a == bcast {
        u32::from(ip) ^ 2
    } else {
        a
    };
    std::net::Ipv4Addr::from(pick)
}

/// The fixed public destination the default-route sample looks up.
fn far_destination(v6: bool) -> IpAddr {
    if v6 {
        IpAddr::V6("2001:4860:4860::8888".parse().expect("literal"))
    } else {
        IpAddr::V4(std::net::Ipv4Addr::new(8, 8, 8, 8))
    }
}

fn default_route(v6: bool) -> Option<DefaultRoute> {
    route_lookup(far_destination(v6))
}

/// Where a packet to `dest` would leave: a route LOOKUP (never a send), the
/// instrument behind both the default-route sample and the FR-33 capture probe.
#[cfg(windows)]
fn route_lookup(dest_ip: IpAddr) -> Option<DefaultRoute> {
    use windows_sys::Win32::Foundation::NO_ERROR;
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetBestRoute2, MIB_IPFORWARD_ROW2};
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, SOCKADDR_INET};
    // SAFETY: zeroed in/out structs + the documented GetBestRoute2 call
    // shape; the row is only read on NO_ERROR. The lookup never sends a
    // packet.
    unsafe {
        let mut dest: SOCKADDR_INET = core::mem::zeroed();
        match dest_ip {
            IpAddr::V6(v6) => {
                dest.Ipv6.sin6_family = AF_INET6;
                dest.Ipv6.sin6_addr.u.Byte = v6.octets();
            }
            IpAddr::V4(v4) => {
                dest.Ipv4.sin_family = AF_INET;
                dest.Ipv4.sin_addr.S_un.S_addr = u32::from(v4).to_be();
            }
        }
        let mut row: MIB_IPFORWARD_ROW2 = core::mem::zeroed();
        let mut src: SOCKADDR_INET = core::mem::zeroed();
        if GetBestRoute2(
            core::ptr::null_mut(),
            0,
            core::ptr::null(),
            &dest,
            0,
            &mut row,
            &mut src,
        ) != NO_ERROR
        {
            return None;
        }
        let gw = match row.NextHop.si_family {
            f if f == AF_INET => {
                let o = row.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes();
                let ip = std::net::Ipv4Addr::new(o[0], o[1], o[2], o[3]);
                (!ip.is_unspecified()).then_some(IpAddr::V4(ip))
            }
            f if f == AF_INET6 => {
                let ip = std::net::Ipv6Addr::from(row.NextHop.Ipv6.sin6_addr.u.Byte);
                (!ip.is_unspecified()).then_some(IpAddr::V6(ip))
            }
            _ => None,
        };
        Some(DefaultRoute {
            ifref: row.InterfaceIndex.to_string(),
            gateway: gw,
        })
    }
}

#[cfg(target_os = "linux")]
fn route_lookup(dest_ip: IpAddr) -> Option<DefaultRoute> {
    // One-shot lookup, matching the existing shelled-`ip` style: cheap,
    // dependency-free, and correct through policy routing.
    let mut cmd = std::process::Command::new("ip");
    let dest = dest_ip.to_string();
    if dest_ip.is_ipv6() {
        cmd.args(["-6", "-o", "route", "get", dest.as_str()]);
    } else {
        cmd.args(["-o", "route", "get", dest.as_str()]);
    }
    let out = cmd.output().ok()?;
    let line = String::from_utf8_lossy(&out.stdout);
    let mut toks = line.split_whitespace().peekable();
    let (mut dev, mut via) = (None, None);
    while let Some(t) = toks.next() {
        match t {
            "dev" => dev = toks.peek().map(|s| s.to_string()),
            "via" => via = toks.peek().and_then(|s| s.parse::<IpAddr>().ok()),
            _ => {}
        }
    }
    dev.map(|d| DefaultRoute {
        ifref: d,
        gateway: via,
    })
}

/// #3080 — `route -n get` answers in milliseconds. This bounds the read that
/// waits for it.
#[cfg(target_os = "macos")]
const ROUTE_GET_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(target_os = "macos")]
fn route_lookup(dest_ip: IpAddr) -> Option<DefaultRoute> {
    // `route -n get` — the BSD twin of `ip route get`; multi-line
    // `key: value` output ("interface: en0" / "gateway: 192.168.68.1").
    let mut cmd = std::process::Command::new("route");
    let dest = dest_ip.to_string();
    if dest_ip.is_ipv6() {
        cmd.args(["-n", "get", "-inet6", dest.as_str()]);
    } else {
        cmd.args(["-n", "get", dest.as_str()]);
    }
    // #3080 — read until `route` exits, not until EOF: a long-lived child
    // spawned on another thread may hold this pipe too.
    let out = crate::child::output_bounded(&mut cmd, ROUTE_GET_DEADLINE).ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (mut ifname, mut gw) = (None, None);
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("interface:") {
            ifname = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("gateway:") {
            gw = v.trim().parse::<IpAddr>().ok();
        }
    }
    ifname.map(|d| DefaultRoute {
        ifref: d,
        gateway: gw,
    })
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn route_lookup(_dest_ip: IpAddr) -> Option<DefaultRoute> {
    None
}

/// macOS — classify one line of `route -n monitor`; `None` for every line that
/// is not a routing-table CHANGE (#1856).
///
/// `route -n monitor` prints a six-line block per routing message: a blank, a
/// `got message of size … on <date>` banner, the `RTM_…:` header, then
/// `locks:`, `sockaddrs:` and the addresses. Every line used to count as a
/// signal, `RTM_GET` included, and an `RTM_GET` is only somebody's LOOKUP:
/// ours too. `sample_snapshot` runs `route -n get` after every burst, and the
/// route guard re-asserts after every delta, so on macOS the monitor fed
/// itself. The field MacBook ran a route wave every 3 s for as long as it was
/// up (tick 22512 / event 8 over 18 h), each one a delete-then-add of every
/// peer `/32`.
#[cfg(any(target_os = "macos", test))]
fn classify_bsd_monitor_line(line: &str) -> Option<RawSignal> {
    let kind = line.split(':').next()?.trim();
    if !kind.starts_with("RTM_") {
        return None;
    }
    match kind {
        // A lookup's answer, a failed lookup, and TCP's "this route may be
        // failing" advisory: none of them changes the table.
        "RTM_GET" | "RTM_GET2" | "RTM_GET_SILENT" | "RTM_GET_EXT" | "RTM_MISS" | "RTM_LOSING" => {
            None
        }
        "RTM_NEWADDR" | "RTM_DELADDR" => Some(RawSignal::Addr),
        "RTM_IFINFO" | "RTM_IFINFO2" | "RTM_IFANNOUNCE" => Some(RawSignal::Iface),
        _ => Some(RawSignal::Route),
    }
}

/// The OS raw-signal backends — the `route_events` registrations, moved here
/// verbatim with the sender retyped to `(RawSignal, detail)`.
mod backend {
    use super::RawSignal;

    #[cfg(windows)]
    pub(super) use win::{BackendGuard, spawn};

    #[cfg(not(windows))]
    pub(super) use unix::{BackendGuard, spawn};

    #[cfg(all(test, not(windows)))]
    pub(super) use unix::{supervise, supervise_until};

    #[cfg(windows)]
    mod win {
        use super::RawSignal;
        use core::ffi::c_void;
        use tokio::sync::mpsc::UnboundedSender;
        use windows_sys::Win32::Foundation::{HANDLE, NO_ERROR};
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            CancelMibChangeNotify2, MIB_IPFORWARD_ROW2, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
            MIB_UNICASTIPADDRESS_ROW, NotifyIpInterfaceChange, NotifyRouteChange2,
            NotifyUnicastIpAddressChange,
        };
        use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

        struct Ctx {
            tx: UnboundedSender<(RawSignal, String)>,
        }

        pub(in super::super) struct BackendGuard {
            handle: HANDLE,
            addr_handle: HANDLE,
            iface_handle: HANDLE,
            ctx: *mut Ctx,
        }
        // Raw pointers are only touched in Drop, after CancelMibChangeNotify2
        // guarantees no callback is running.
        unsafe impl Send for BackendGuard {}

        unsafe extern "system" fn on_route_change(
            caller_context: *const c_void,
            _row: *const MIB_IPFORWARD_ROW2,
            notification_type: MIB_NOTIFICATION_TYPE,
        ) {
            if caller_context.is_null() {
                return;
            }
            let ctx = unsafe { &*(caller_context as *const Ctx) };
            let _ = ctx
                .tx
                .send((RawSignal::Route, format!("type={notification_type}")));
        }

        unsafe extern "system" fn on_addr_change(
            caller_context: *const c_void,
            _row: *const MIB_UNICASTIPADDRESS_ROW,
            notification_type: MIB_NOTIFICATION_TYPE,
        ) {
            if caller_context.is_null() {
                return;
            }
            let ctx = unsafe { &*(caller_context as *const Ctx) };
            let _ = ctx
                .tx
                .send((RawSignal::Addr, format!("type={notification_type}")));
        }

        unsafe extern "system" fn on_iface_change(
            caller_context: *const c_void,
            _row: *const MIB_IPINTERFACE_ROW,
            notification_type: MIB_NOTIFICATION_TYPE,
        ) {
            if caller_context.is_null() {
                return;
            }
            let ctx = unsafe { &*(caller_context as *const Ctx) };
            let _ = ctx
                .tx
                .send((RawSignal::Iface, format!("type={notification_type}")));
        }

        pub(in super::super) fn spawn(
            tx: UnboundedSender<(RawSignal, String)>,
        ) -> Option<BackendGuard> {
            let ctx = Box::into_raw(Box::new(Ctx { tx }));
            let mut handle: HANDLE = core::ptr::null_mut();
            let rc = unsafe {
                NotifyRouteChange2(
                    AF_UNSPEC,
                    Some(on_route_change),
                    ctx as *const c_void,
                    false,
                    &mut handle,
                )
            };
            if rc != NO_ERROR {
                tracing::warn!(rc, "netstate: NotifyRouteChange2 registration failed");
                drop(unsafe { Box::from_raw(ctx) });
                return None;
            }
            let mut addr_handle: HANDLE = core::ptr::null_mut();
            let rc = unsafe {
                NotifyUnicastIpAddressChange(
                    AF_UNSPEC,
                    Some(on_addr_change),
                    ctx as *const c_void,
                    false,
                    &mut addr_handle,
                )
            };
            if rc != NO_ERROR {
                tracing::warn!(
                    rc,
                    "netstate: NotifyUnicastIpAddressChange registration failed"
                );
                addr_handle = core::ptr::null_mut();
            }
            let mut iface_handle: HANDLE = core::ptr::null_mut();
            let rc = unsafe {
                NotifyIpInterfaceChange(
                    AF_UNSPEC,
                    Some(on_iface_change),
                    ctx as *const c_void,
                    false,
                    &mut iface_handle,
                )
            };
            if rc != NO_ERROR {
                tracing::warn!(rc, "netstate: NotifyIpInterfaceChange registration failed");
                iface_handle = core::ptr::null_mut();
            }
            Some(BackendGuard {
                handle,
                addr_handle,
                iface_handle,
                ctx,
            })
        }

        impl Drop for BackendGuard {
            fn drop(&mut self) {
                unsafe {
                    CancelMibChangeNotify2(self.handle);
                    if !self.addr_handle.is_null() {
                        CancelMibChangeNotify2(self.addr_handle);
                    }
                    if !self.iface_handle.is_null() {
                        CancelMibChangeNotify2(self.iface_handle);
                    }
                    drop(Box::from_raw(self.ctx));
                }
            }
        }
    }

    #[cfg(not(windows))]
    mod unix {
        use super::RawSignal;
        use std::process::Stdio;
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::sync::mpsc::UnboundedSender;

        /// Owns the supervising reader task, which owns the monitor child.
        /// Dropping the guard aborts the task, and dropping the task's
        /// `Child` (`kill_on_drop`) kills the monitor.
        pub(in super::super) struct BackendGuard {
            reader: tokio::task::JoinHandle<()>,
        }

        /// PR-3 — classify a monitor line. Linux `ip -o monitor route addr
        /// link` prints ONE line per message and labels sections
        /// `[ROUTE]`/`[ADDR]`/`[LINK]` when watching multiple objects.
        /// Unrecognized ⇒ Route — the snapshot diff carries the real
        /// information either way. macOS has its own classifier
        /// (`classify_bsd_monitor_line`): its monitor prints several lines
        /// per message, and lookups among them.
        #[cfg(not(target_os = "macos"))]
        fn classify(line: &str) -> Option<RawSignal> {
            Some(if line.contains("[ADDR]") {
                RawSignal::Addr
            } else if line.contains("[LINK]") {
                RawSignal::Iface
            } else {
                RawSignal::Route
            })
        }

        #[cfg(target_os = "macos")]
        fn classify(line: &str) -> Option<RawSignal> {
            super::super::classify_bsd_monitor_line(line)
        }

        /// PR-3 — full class coverage: routes + addresses + links on Linux
        /// (`notify_regather` and the LAN-set rebuild key on the addr/iface
        /// classes, which the route-only child never fired); `route -n
        /// monitor` on macOS (PF_ROUTE's socket, one block per kernel routing
        /// message).
        fn monitor_command() -> tokio::process::Command {
            #[cfg(target_os = "macos")]
            {
                let mut c = tokio::process::Command::new("route");
                c.args(["-n", "monitor"]);
                c
            }
            #[cfg(not(target_os = "macos"))]
            {
                let mut c = tokio::process::Command::new("ip");
                c.args(["-o", "monitor", "route", "addr", "link"]);
                c
            }
        }

        pub(in super::super) fn spawn(
            tx: UnboundedSender<(RawSignal, String)>,
        ) -> Option<BackendGuard> {
            supervise(
                monitor_command,
                tx,
                Duration::from_millis(250),
                Duration::from_secs(30),
            )
        }

        fn start(make: fn() -> tokio::process::Command) -> Option<tokio::process::Child> {
            let mut cmd = make();
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            // #3080 — the monitor lives as long as the daemon, so a pipe it
            // inherits from a spawn on another thread (macOS has no `pipe2`)
            // stays open that long, and that pipe's reader never sees EOF.
            // Field, 0.4.184: it held the GUI-worker supervisor's `ps` pipe,
            // and the Mac had no capture or input until a restart.
            #[cfg(target_os = "macos")]
            crate::child::inherit_only_stdio_async(&mut cmd);
            cmd.spawn().ok()
        }

        /// #4382 — after the child exits, the first part of the backoff waits
        /// for the process's own stop before anything is said. A service
        /// manager's stop (and restart, and a package upgrade's restart)
        /// signals every process of the unit at once: the packaged systemd
        /// units keep the default `KillMode`, so the stop's SIGTERM reaches
        /// this child as it reaches the daemon, and a terminal's Ctrl-C
        /// reaches the whole process group. The child is often gone before
        /// the daemon's run loop has heard the signal, and #1867's WARN went
        /// out at once on every restart (216 ms before the exit purge in one
        /// observed stop). A stop marked inside the grace
        /// ([`note_stopping`](super::super::note_stopping)) ends the wait at
        /// once: one line at INFO, and nothing respawned, however long the
        /// rest of the stop then takes. Carved out of the backoff and never
        /// longer than it, so a dead child comes back exactly when it did
        /// before.
        ///
        /// What is left: the daemon marks its stop when its run loop's arm
        /// first runs, not when the signal lands. A WARN can still go out at a
        /// stop if that arm runs later than the grace after the child's exit:
        /// 250 ms at a first death, 1 s at most.
        const STOP_GRACE: Duration = Duration::from_secs(1);

        /// #1867 — run the monitor child and RESPAWN it whenever it exits.
        ///
        /// It used to run once: when the child died (killed by an over-broad
        /// `pkill`, crashed, OOM-reaped) the reader hit EOF, the channel
        /// closed, and the monitor stopped for the life of the process. The
        /// broadcast sender lives on in the process-wide handle, so the
        /// runtime never even saw `Closed` and never fell back to its 2 s
        /// tick. It just ran without an OS change feed until the next restart
        /// (field: MacBook-1, 2026-10-08, 10:35Z until an update restarted it).
        ///
        /// The FIRST spawn must succeed. `None` tells the caller there is no
        /// subscription at all, which keeps the runtime on its blind tick.
        /// After that, a dead child is respawned with a capped backoff (reset
        /// after a long healthy run). Each respawn sends one synthetic Route
        /// signal, so the monitor re-samples whatever changed while nothing was
        /// watching and the route guard re-asserts against it.
        ///
        /// #4382 — except when the process stops: [`STOP_GRACE`].
        pub(in super::super) fn supervise(
            make: fn() -> tokio::process::Command,
            tx: UnboundedSender<(RawSignal, String)>,
            first: Duration,
            max: Duration,
        ) -> Option<BackendGuard> {
            supervise_until(make, tx, first, max, super::super::stop_mark().subscribe())
        }

        /// [`supervise`], with the stop mark it reads passed in. A test
        /// stands in its own, because the process's mark is never cleared.
        pub(in super::super) fn supervise_until(
            make: fn() -> tokio::process::Command,
            tx: UnboundedSender<(RawSignal, String)>,
            first: Duration,
            max: Duration,
            mut stop: tokio::sync::watch::Receiver<bool>,
        ) -> Option<BackendGuard> {
            let child = start(make)?;
            let reader = tokio::spawn(async move {
                let mut child = child;
                let mut backoff = first;
                loop {
                    let started = tokio::time::Instant::now();
                    if let Some(stdout) = child.stdout.take() {
                        let mut lines = BufReader::new(stdout).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            let Some(signal) = classify(&line) else {
                                continue;
                            };
                            if tx.send((signal, line)).is_err() {
                                return; // the monitor is gone: nobody to feed
                            }
                        }
                    }
                    // EOF: the child is gone or going. Reap it, or kill one that
                    // closed its stdout without exiting.
                    let status =
                        match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                            Ok(s) => s.ok(),
                            Err(_) => {
                                let _ = child.kill().await;
                                None
                            }
                        };
                    if started.elapsed() >= max {
                        backoff = first; // it ran for a while: a new failure, not a loop
                    }
                    // #4382 — nothing is said until the grace has passed
                    // without a stop.
                    let grace = STOP_GRACE.min(backoff);
                    if stopped_within(&mut stop, &tx, grace).await {
                        if *stop.borrow() {
                            tracing::info!(
                                ?status,
                                "netstate: the OS route monitor exited as the process stops — \
                                 not respawning it (#4382)"
                            );
                        }
                        return;
                    }
                    let mut wait = backoff.saturating_sub(grace);
                    tracing::warn!(
                        ?status,
                        retry_in_ms = wait.as_millis() as u64,
                        "netstate: the OS route monitor exited — respawning it (#1867); until it \
                         is back the route guard runs on its heartbeat alone"
                    );
                    loop {
                        if stopped_within(&mut stop, &tx, wait).await {
                            return;
                        }
                        backoff = (backoff * 2).min(max);
                        if let Some(c) = start(make) {
                            child = c;
                            break;
                        }
                        wait = backoff;
                    }
                    if tx
                        .send((RawSignal::Route, "netstate: backend respawned".into()))
                        .is_err()
                    {
                        return;
                    }
                    tracing::info!("netstate: OS route monitor respawned");
                }
            });
            Some(BackendGuard { reader })
        }

        /// #4382 — wait `d`, unless the process stops or nothing reads the
        /// feed any more: then `true`, at once. The mark is a `watch`, and
        /// `wait_for` reads the value it holds before it waits, so a mark set
        /// before this began is seen at once and one set during it wakes it.
        async fn stopped_within(
            stop: &mut tokio::sync::watch::Receiver<bool>,
            tx: &UnboundedSender<(RawSignal, String)>,
            d: Duration,
        ) -> bool {
            tokio::select! {
                () = async {
                    if stop.wait_for(|stopping| *stopping).await.is_err() {
                        // The mark's sender is gone (only a test's can go), so
                        // no stop can come.
                        std::future::pending::<()>().await;
                    }
                } => true,
                () = tx.closed() => true,
                () = tokio::time::sleep(d) => *stop.borrow() || tx.is_closed(),
            }
        }

        impl Drop for BackendGuard {
            fn drop(&mut self) {
                self.reader.abort();
            }
        }
    }
}

/// #4382 — the process is stopping. The daemon says so as the first thing each
/// arm of its run loop's `select!` does, before its teardown (`app.rs`,
/// `note_stopping`), and the route monitor's supervisor then reads its child's
/// exit as the stop's: one line at INFO, nothing respawned (the unix backend's
/// `STOP_GRACE`). Windows has no monitor child. #4435 — the network monitor
/// reads the mark too, on every OS, when its feed closes ([`feed_closed`]):
/// INFO at a stop, the WARN while the process runs.
///
/// ⚠️ Never cleared: it assumes that every arm it is called from ends the
/// process, as each does today. A future in-process re-run of the daemon would
/// have to clear it, or a dead monitor would never be respawned again.
pub fn note_stopping() {
    stop_mark().send_replace(true);
}

/// The process's stop mark ([`note_stopping`]). A `watch`, so a supervisor
/// waiting out a grace is woken by it, and one that starts after it sees it.
fn stop_mark() -> &'static watch::Sender<bool> {
    static MARK: OnceLock<watch::Sender<bool>> = OnceLock::new();
    MARK.get_or_init(|| watch::channel(false).0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn snap(ifaces: &[(&str, &[&str])], default_if: Option<&str>) -> NetSnapshot {
        let mut m = BTreeMap::new();
        for (name, addrs) in ifaces {
            m.insert(
                name.to_string(),
                IfaceSnap {
                    v4: addrs
                        .iter()
                        .map(|a| a.parse::<Ipv4Addr>().unwrap())
                        .collect(),
                    v6_count: 0,
                    vpn_class: super::super::direct::lan_iface_denied(name, ""),
                    index: None,
                },
            );
        }
        let default_v4 = default_if.map(|i| DefaultRoute {
            ifref: i.to_string(),
            gateway: Some("192.168.68.1".parse().unwrap()),
        });
        NetSnapshot {
            ifaces: m,
            uplink_v4: default_v4.clone(),
            default_v4,
            default_v6: None,
            uplink_v6: None,
            server_routes: ServerRoutes::new(),
            lan_captures: vec![],
        }
    }

    /// `snap` with an exit active: the lookup lands on our TUN, and the
    /// uplink beneath it is `uplink_if` via `gateway`.
    fn under_exit(ifaces: &[(&str, &[&str])], uplink_if: &str, gateway: &str) -> NetSnapshot {
        let mut s = snap(ifaces, Some("roomler0"));
        s.uplink_v4 = Some(DefaultRoute {
            ifref: uplink_if.to_string(),
            gateway: Some(gateway.parse().unwrap()),
        });
        s
    }

    /// FR-97 N14 — the field case: an exit is active, the client's uplink
    /// moves to its second NIC, and nothing else netstate models changes (the
    /// downed NIC keeps its address; the lookup answers with our TUN before
    /// and after). That has to be a Major, or the control WS probe and the
    /// carrier revalidation never run. The exit coming up over an unchanged
    /// uplink stays exactly the Major it always was, and a host with no exit
    /// logs nothing new.
    #[test]
    fn an_uplink_move_beneath_an_active_exit_is_a_major() {
        let nics: &[(&str, &[&str])] = &[("eth0", &["172.31.10.2"]), ("eth1", &["172.31.11.2"])];
        let on_eth0 = under_exit(nics, "eth0", "172.31.10.1");
        let on_eth1 = under_exit(nics, "eth1", "172.31.11.1");

        let d = diff(&on_eth0, &on_eth1, false, true).expect("the uplink moved");
        assert_eq!(d.severity, Severity::Major);
        assert!(d.default_route_moved);
        assert!(
            d.summary.contains("v4_default=roomler0 uplink=eth1"),
            "the log names the uplink beneath the TUN: {}",
            d.summary
        );
        assert!(
            diff(&on_eth1, &on_eth1.clone(), false, false).is_none(),
            "an exit holding still is no change"
        );

        // The exit coming up over the same uplink: the default moves to our
        // TUN while the uplink beneath it does not — one Major, as before.
        let mut plain = snap(nics, Some("eth0"));
        plain.uplink_v4 = on_eth0.uplink_v4.clone();
        plain.default_v4 = on_eth0.uplink_v4.clone();
        let d = diff(&plain, &on_eth0, false, false).expect("the exit came up");
        assert_eq!(d.severity, Severity::Major);

        // No exit: the uplink is the default, and the summary says nothing new.
        let d = diff(&plain, &snap(nics, Some("eth1")), false, false).expect("default moved");
        assert!(!d.summary.contains("uplink="), "{}", d.summary);
    }

    /// FR-97 N14 — off our own adapter the uplink IS the default: no table
    /// read, nothing that could make a host without an exit see a move.
    #[test]
    fn the_uplink_is_the_default_unless_the_lookup_lands_on_our_adapter() {
        let d = DefaultRoute {
            ifref: "203".into(),
            gateway: Some("192.168.68.1".parse().unwrap()),
        };
        assert_eq!(uplink_beneath_own(Some(&d), false), Some(d.clone()));
        assert_eq!(uplink_beneath_own(None, true), None);
    }

    /// FR-97 N14 — our own exit coming or going stays a Major, but it does
    /// not spend the cooldown a real move after it needs. An exit whose
    /// carrier flaps is still damped.
    #[test]
    fn our_exits_capture_does_not_spend_the_cooldown_a_real_move_needs() {
        let s = |n| Some(Duration::from_secs(n));
        // Our own capture moves the lookup, and so the control path.
        let own = spends_real_window(true, true, true);
        let real = spends_real_window(false, true, true);
        // The field case: the exit came up 13 s before the uplink moved.
        assert!(!major_demoted(real, s(13), None), "the real move publishes");
        // A real move 30 s after another real move is damped, as ever.
        assert!(major_demoted(real, s(30), s(30)));
        // The exit's own capture flapping is damped by any recent Major.
        assert!(major_demoted(own, s(13), None));
        assert!(major_demoted(own, s(40), s(40)));
        // The first Major of either kind publishes.
        assert!(!major_demoted(own, None, None));
        assert!(!major_demoted(real, None, None));
    }

    /// FR-165 P1 — an interface ending off the control path, a container's
    /// veth, a pod's or a WSL switch, stays a Major, but it does not spend the
    /// cooldown a real move after it needs: like our own exit's capture, it is
    /// damped by ANY recent Major and stamps only that window. A real move is
    /// damped by the last real move alone.
    #[test]
    fn an_interface_ending_off_the_control_path_does_not_spend_the_cooldown_a_real_move_needs() {
        let s = |n| Some(Duration::from_secs(n));
        // Which window each Major spends: (own capture only, control path moved).
        let off_path = spends_real_window(false, false, true);
        let real = spends_real_window(false, true, true);
        assert!(!off_path, "an off-path end spends the real window");
        assert!(real, "a real move does not spend the real window");
        // The field case: a container's veth ended 13 s before the lookup
        // moved. It stamped `since_any` alone, so the real move publishes.
        assert!(!major_demoted(real, s(13), None), "the real move publishes");
        // An off-path end 40 s after any Major is damped.
        assert!(major_demoted(off_path, s(40), None));
        assert!(major_demoted(off_path, s(40), s(40)));
        // The first of each publishes.
        assert!(!major_demoted(off_path, None, None));
        assert!(!major_demoted(real, None, None));
    }

    /// FR-165 P1's switch, as an argument: `ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN=0`
    /// puts back the split from before P1. Off, every Major that is not only
    /// our own exit's capture spends the real window, an interface ending off
    /// the control path included, so a container's end demotes a real move
    /// 13 s after it. On, the move publishes. Our own capture spends nothing
    /// and a real move spends it, either way.
    #[test]
    fn with_the_path_cooldown_switch_off_every_major_but_our_own_capture_spends_the_real_window() {
        let mut wrong = Vec::new();
        for own in [false, true] {
            for path in [false, true] {
                for on in [false, true] {
                    let want = !own && (path || !on);
                    if spends_real_window(own, path, on) != want {
                        wrong.push(format!(
                            "own capture only {own}, control path moved {path}, switch on {on}: \
                             spends the real window {}",
                            !want
                        ));
                    }
                }
            }
        }
        // A container's end is the first Major, so it publishes, and it
        // stamps the real window when it spends it. A real move 13 s later:
        let move_demoted = |on: bool| {
            let since_real =
                spends_real_window(false, false, on).then_some(Duration::from_secs(13));
            let real = spends_real_window(false, true, on);
            major_demoted(real, Some(Duration::from_secs(13)), since_real)
        };
        if !move_demoted(false) {
            wrong.push("the switch off: the container's end did not demote the move".into());
        }
        if move_demoted(true) {
            wrong.push("the switch on: the container's end demoted the move".into());
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-97 N14 — a delta says whether the only thing that moved was our
    /// own exit's capture.
    #[test]
    fn a_delta_says_whether_only_our_exits_capture_moved() {
        let nics: &[(&str, &[&str])] = &[("eth0", &["172.31.10.2"]), ("eth1", &["172.31.11.2"])];
        let on_eth0 = under_exit(nics, "eth0", "172.31.10.1");
        let mut plain = snap(nics, Some("eth0"));
        plain.default_v4 = on_eth0.uplink_v4.clone();
        plain.uplink_v4 = on_eth0.uplink_v4.clone();

        let up = diff(&plain, &on_eth0, false, false).expect("the exit came up");
        assert!(up.own_capture_only && up.severity == Severity::Major);
        let down = diff(&on_eth0, &plain, false, false).expect("the exit went");
        assert!(down.own_capture_only);

        let on_eth1 = under_exit(nics, "eth1", "172.31.11.1");
        assert!(
            !diff(&on_eth0, &on_eth1, false, true)
                .unwrap()
                .own_capture_only,
            "the uplink moving beneath the exit is the network moving"
        );
        assert!(
            !diff(
                &snap(nics, Some("eth0")),
                &snap(nics, Some("eth1")),
                false,
                false
            )
            .unwrap()
            .own_capture_only,
            "a default move on a host without an exit"
        );
        let lost = under_exit(&[("eth1", &["172.31.11.2"])], "eth0", "172.31.10.1");
        assert!(
            !diff(&plain, &lost, true, false).unwrap().own_capture_only,
            "the exit coming up while an address goes"
        );
    }

    /// FR-33 — a capture appearing or clearing is a material delta on its
    /// own (nothing else moved), stays Minor (no socket keys on it), and the
    /// summary names it both ways — the one onset / one clear line.
    #[test]
    fn lan_capture_change_is_material_minor_and_named() {
        let home = snap(&[("Wi-Fi", &["192.168.68.132"])], Some("Wi-Fi"));
        let mut captured = home.clone();
        captured.lan_captures.push(LanCapture {
            prefix: "192.168.68.128/25".into(),
            owner: "Wi-Fi".into(),
            via_ifref: "27".into(),
            via_name: Some("Ethernet 3".into()),
        });
        let d = diff(&home, &captured, false, false).expect("onset is material");
        assert!(d.material);
        assert_eq!(d.severity, Severity::Minor, "a capture keys no socket");
        assert!(!d.default_route_moved);
        assert!(
            d.summary
                .contains("lan_capture=192.168.68.128/25 via Ethernet 3"),
            "summary names the capture: {}",
            d.summary
        );
        let d = diff(&captured, &home, false, false).expect("clear is material");
        assert!(d.summary.contains("lan_capture=clear"), "{}", d.summary);
        assert!(
            diff(&captured, &captured, false, false).is_none(),
            "unchanged = no delta"
        );
    }

    /// FR-33 P2 — `contains_v4` is the gate's membership test; the prefix
    /// travels as the string `status` prints, so it must parse both the /24
    /// and the split-/25 shapes the two VPN vendors produce, and fail OPEN on
    /// anything else.
    #[test]
    fn lan_capture_contains_v4_matches_prefix_membership() {
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        let cap = |prefix: &str| LanCapture {
            prefix: prefix.into(),
            owner: "WLAN".into(),
            via_ifref: "10".into(),
            via_name: Some("Ethernet 2".into()),
        };
        let c = cap("192.168.43.0/24");
        assert!(c.contains_v4(ip("192.168.43.221")));
        assert!(c.contains_v4(ip("192.168.43.1")));
        assert!(!c.contains_v4(ip("192.168.0.241")));
        let half = cap("192.168.68.128/25");
        assert!(half.contains_v4(ip("192.168.68.132")));
        assert!(
            !half.contains_v4(ip("192.168.68.126")),
            "the other half is a different capture"
        );
        assert!(
            !cap("garbage").contains_v4(ip("192.168.43.221")),
            "unparseable = fail OPEN"
        );
        assert!(!cap("192.168.43.0/33").contains_v4(ip("192.168.43.221")));
    }

    /// FR-33 P2 — a same-LAN SIBLING interface is not a capture: the selected
    /// interface holds an address in the prefix, so it reaches the LAN. A VPN
    /// adapter never does, so the capture verdict stands.
    #[test]
    fn selected_interface_holding_the_prefix_is_a_sibling_not_a_capture() {
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        let lan_v4 = vec![
            ("WLAN".to_string(), Some(6), ip("192.168.0.24"), 24),
            ("Ethernet".to_string(), Some(5), ip("192.168.0.50"), 24),
            ("Ethernet 2".to_string(), Some(10), ip("10.138.80.59"), 20),
        ];
        let eth = owner_ifref("Ethernet", Some(5));
        let vpn = owner_ifref("Ethernet 2", Some(10));
        assert!(
            selected_holds_prefix(&eth, ip("192.168.0.24"), 24, &lan_v4),
            "docked laptop: Ethernet reaches the same LAN"
        );
        assert!(
            !selected_holds_prefix(&vpn, ip("192.168.0.24"), 24, &lan_v4),
            "AnyConnect miniport: its address is in the corporate pool"
        );
        assert!(!selected_holds_prefix(
            "nope",
            ip("192.168.0.24"),
            24,
            &lan_v4
        ));
    }

    /// FR-33 — the probe target is a host inside our own prefix that is
    /// neither us, the network nor the broadcast address.
    #[test]
    fn neighbour_in_prefix_stays_inside_and_off_the_edges() {
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        assert_eq!(
            neighbour_in_prefix(ip("192.168.68.126"), 24),
            ip("192.168.68.127")
        );
        assert_eq!(
            neighbour_in_prefix(ip("192.168.68.132"), 25),
            ip("192.168.68.133")
        );
        // ^1 would land on the broadcast → the second bit is flipped instead.
        assert_eq!(neighbour_in_prefix(ip("10.0.0.254"), 24), ip("10.0.0.252"));
        // ^1 would land on the network address.
        assert_eq!(neighbour_in_prefix(ip("10.0.0.1"), 24), ip("10.0.0.3"));
        assert_eq!(network_of(ip("192.168.68.132"), 25), ip("192.168.68.128"));
        assert_eq!(network_of(ip("10.20.30.40"), 8), ip("10.0.0.0"));
    }

    /// Flap damping — one material Major per cooldown window; inside it the
    /// heavy lanes must not refire (field: the CP route-flap probe storm).
    #[test]
    fn major_cooldown_demotes_flaps() {
        assert!(!major_cooldown_active(None), "first Major always publishes");
        assert!(major_cooldown_active(Some(Duration::from_secs(30))));
        assert!(
            !major_cooldown_active(Some(MAJOR_PUBLISH_COOLDOWN)),
            "cooldown elapsed — next Major publishes"
        );
    }

    /// The severity contract: default-route movement or vanished addresses
    /// ⇒ Major (a VPN capture is BOTH); additions alone ⇒ Minor; identical
    /// snapshots (a self-inflicted route-churn burst) ⇒ no delta at all.
    #[test]
    fn diff_severity_contract() {
        let home = snap(&[("Wi-Fi", &["192.168.68.106"])], Some("12"));
        // VPN connect: default route moves to a new interface, address set intact.
        let captured = snap(
            &[
                ("Wi-Fi", &["192.168.68.106"]),
                ("Ethernet 3", &["10.138.80.110"]),
            ],
            Some("47"),
        );
        let d = diff(&home, &captured, true, true).expect("material change");
        assert_eq!(d.severity, Severity::Major);
        assert!(d.default_route_moved);
        assert!(d.saw_addr_signal && d.saw_iface_signal);

        // VPN disconnect: the vpn address vanishes ⇒ Major even if the
        // default-route sample momentarily reads the same.
        let d = diff(&captured, &home, true, false).expect("material change");
        assert_eq!(d.severity, Severity::Major);
        assert_eq!(d.addrs_removed, 1);

        // A new address with nothing else ⇒ Minor.
        let extra = snap(
            &[("Wi-Fi", &["192.168.68.106", "192.168.68.107"])],
            Some("12"),
        );
        let d = diff(&home, &extra, true, false).expect("material change");
        assert_eq!(d.severity, Severity::Minor);
        assert_eq!(d.addrs_added, 1);

        // Identical ⇒ None (the burst was our own route re-asserts).
        assert!(diff(&home, &home.clone(), false, false).is_none());
    }

    /// FR-65 P3 — condition 1 of the poke gate, on real diffs: whatever
    /// `diff` calls a change acts at once with both windows just stamped, a
    /// VPN capture and an address arriving alike, so neither can wait behind
    /// the chatter. The Wi-Fi parameter notification that caused the storm is
    /// the last case: it reaches `diff` with a signal and an identical snapshot.
    #[test]
    fn a_real_move_passes_the_poke_gate_and_chatter_does_not() {
        use crate::overlay::lifecycle::{NETCHANGE_POKE_QUIET, netchange_action};
        let now = Some(Duration::ZERO);
        let act = |material| {
            netchange_action(
                material,
                now,
                now,
                ROUTE_WAVE_MIN_INTERVAL,
                NETCHANGE_POKE_QUIET,
            )
        };
        let home = snap(&[("Wi-Fi", &["192.168.68.106"])], Some("12"));
        let captured = snap(
            &[
                ("Wi-Fi", &["192.168.68.106"]),
                ("Ethernet 3", &["10.138.80.110"]),
            ],
            Some("47"),
        );
        let extra = snap(
            &[("Wi-Fi", &["192.168.68.106", "192.168.68.107"])],
            Some("12"),
        );
        for (name, next) in [("capture", &captured), ("new address", &extra)] {
            let d = diff(&home, next, true, true).expect("a real move");
            let a = act(d.material);
            assert!(a.check && a.poke, "{name} must not wait: {a:?}");
        }
        assert!(diff(&home, &home.clone(), false, true).is_none());
        let a = act(false);
        assert!(!a.check && !a.poke, "chatter behind chatter: {a:?}");
    }

    /// #1856 — macOS `route -n monitor`, verbatim from the field MacBook (its
    /// en0 link-layer address replaced): two
    /// lookups (one of them is what `sample_snapshot` runs after every burst)
    /// and then a route guard re-assert of one peer. Only the re-assert's two
    /// headers are changes; the other ten lines must not signal at all.
    #[test]
    fn bsd_monitor_signals_only_on_change_headers() {
        let monitor = "
got message of size 164 on Thu Oct  8 13:48:53 2026
RTM_GET: Report Metrics: len 164, pid: 67311, seq 1, errno 0, flags:<UP,HOST,DONE,STATIC>
locks:  inits:
sockaddrs: <DST,GATEWAY,IFP,IFA>
 100.65.4.2 index: 24 utun0 index: 24 utun0 100.65.4.34

got message of size 164 on Thu Oct  8 13:48:53 2026
RTM_GET: Report Metrics: len 164, pid: 67312, seq 1, errno 0, flags:<UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>
locks:  inits:
sockaddrs: <DST,GATEWAY,NETMASK,IFP,IFA>
 default 192.168.8.1 default index: 15 en0:2.0.0.0.0.1 192.168.8.108

got message of size 128 on Thu Oct  8 13:56:57 2026
RTM_DELETE: Delete Route: len 128, pid: 70821, seq 1, errno 0, flags:<HOST,DONE,STATIC,CONDEMNED>
locks:  inits:
sockaddrs: <DST,GATEWAY>
 100.65.4.14 index: 24 utun0

got message of size 128 on Thu Oct  8 13:56:57 2026
RTM_ADD: Add Route: len 128, pid: 70825, seq 1, errno 0, flags:<UP,HOST,DONE,STATIC>
locks:  inits:
sockaddrs: <DST,GATEWAY>
 100.65.4.14 index: 24 utun0
";
        let signals: Vec<RawSignal> = monitor
            .lines()
            .filter_map(classify_bsd_monitor_line)
            .collect();
        assert_eq!(signals, vec![RawSignal::Route, RawSignal::Route]);

        // The address/interface classes still reach the roam lanes.
        let hdr = |kind: &str| format!("{kind}: x: len 1, pid: 1, seq 1, errno 0, flags:<UP>");
        for (kind, want) in [
            ("RTM_NEWADDR", Some(RawSignal::Addr)),
            ("RTM_DELADDR", Some(RawSignal::Addr)),
            ("RTM_IFINFO", Some(RawSignal::Iface)),
            ("RTM_CHANGE", Some(RawSignal::Route)),
            ("RTM_REDIRECT", Some(RawSignal::Route)),
            ("RTM_MISS", None),
            ("RTM_LOSING", None),
        ] {
            assert_eq!(classify_bsd_monitor_line(&hdr(kind)), want, "{kind}");
        }
    }

    /// #1867 — a monitor child that dies is respawned, and every respawn wakes
    /// the monitor. The fake prints one line and exits at once, so the
    /// supervisor has to keep bringing it back.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn a_dead_monitor_child_is_respawned_and_wakes_the_monitor() {
        fn fake_monitor() -> tokio::process::Command {
            let mut c = tokio::process::Command::new("sh");
            // `RTM_ADD:` is a Route signal for both the Linux and BSD classifiers.
            c.args(["-c", "echo 'RTM_ADD: fake route'"]);
            c
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let guard = backend::supervise(
            fake_monitor,
            tx,
            Duration::from_millis(5),
            Duration::from_millis(20),
        )
        .expect("the first spawn must succeed");
        let (mut lines, mut respawns) = (0, 0);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while (lines < 3 || respawns < 2) && tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                Ok(Some((RawSignal::Route, d))) if d.contains("fake route") => lines += 1,
                Ok(Some((RawSignal::Route, d))) if d.contains("respawned") => respawns += 1,
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(
            lines >= 3 && respawns >= 2,
            "a dead monitor must be brought back, and each return must wake the monitor: \
             lines={lines} respawns={respawns}"
        );
        // Dropping the guard stops it: the channel drains, then closes.
        drop(guard);
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(
            closed.is_ok(),
            "dropping the guard must stop the supervisor and close the feed"
        );
    }

    /// #4382 — a stand-in monitor that says its pid in its one line, then
    /// waits to be ended, as `ip monitor` and `route -n monitor` wait. `exec`
    /// keeps the pid the line says.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn waiting_monitor() -> tokio::process::Command {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", "echo \"RTM_ADD: fake route $$\"; exec sleep 30"]);
        c
    }

    /// The pid in the stand-in's next line; any other signal is skipped.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn next_monitor_pid(rx: &mut mpsc::UnboundedReceiver<(RawSignal, String)>) -> i32 {
        loop {
            let (_, line) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("a line from the stand-in within 5 s")
                .expect("the feed is open");
            if let Some(pid) = line.strip_prefix("RTM_ADD: fake route ") {
                return pid.trim().parse().expect("the stand-in's pid");
            }
        }
    }

    /// Ends the stand-in by its own pid, with the signal a service manager's
    /// stop sends.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn sigterm(pid: i32) {
        // SAFETY: kill(2) on a child this test's supervisor started and has
        // not reaped (it sleeps until it is ended).
        assert_eq!(
            unsafe { libc::kill(pid, libc::SIGTERM) },
            0,
            "kill -TERM {pid}"
        );
    }

    /// Every line at INFO and above that THIS thread logs while the guard
    /// lives. A `#[tokio::test]` runs the supervisor on the test's own thread.
    #[derive(Clone, Default)]
    struct Logs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
        type Writer = Logs;
        fn make_writer(&'a self) -> Logs {
            self.clone()
        }
    }

    impl Logs {
        /// The capture, through the one capture helper (#3403).
        fn start() -> (Self, roomler_log_capture::Scope) {
            let logs = Self::default();
            let subscriber = roomler_log_capture::fmt(logs.clone())
                .with_max_level(tracing::Level::INFO)
                .finish();
            (logs, roomler_log_capture::set_default(subscriber))
        }

        /// The lines at `level` that say `needle`.
        fn lines(&self, level: &str, needle: &str) -> Vec<String> {
            String::from_utf8_lossy(&self.0.lock().unwrap())
                .lines()
                .filter(|l| l.contains(level) && l.contains(needle))
                .map(str::to_string)
                .collect()
        }

        /// The supervisor's lines about a monitor exit, at `level`.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        fn exits(&self, level: &str) -> Vec<String> {
            self.lines(level, "the OS route monitor exited")
        }
    }

    /// #4382 — a monitor child that exits as the process stops is not a
    /// death: no WARN, nothing respawned, one line at INFO, and the
    /// supervisor ends by itself, however long the rest of the stop takes
    /// (nothing here ends the process or drops the guard first). A stop
    /// meets the exit in one of two orders:
    /// - `mark_first`: the stop marked, then the child ended (systemd signals
    ///   the daemon's own pid before the rest of the unit's cgroup);
    /// - otherwise the child ended, then the stop marked 50 ms later, inside
    ///   the grace (the field's order: the child was gone before the
    ///   daemon's arm ran).
    ///
    /// Master's lines WARN at once and respawn in both.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn a_monitor_child_exits_during_a_stop(mark_first: bool) {
        // The grace is the first backoff here (400 ms, under STOP_GRACE), so
        // a mark 50 ms after the exit lands well inside it.
        let (first, max) = (Duration::from_millis(400), Duration::from_millis(1600));
        let (logs, _logs) = Logs::start();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let guard = backend::supervise_until(waiting_monitor, tx, first, max, stop_rx)
            .expect("the first spawn must succeed");
        let pid = next_monitor_pid(&mut rx).await;
        if mark_first {
            stop_tx.send_replace(true);
            sigterm(pid);
        } else {
            sigterm(pid);
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop_tx.send_replace(true);
        }
        let mut respawned = Vec::new();
        let ended = tokio::time::timeout(4 * max, async {
            while let Some((_, line)) = rx.recv().await {
                respawned.push(line);
            }
        })
        .await
        .is_ok();
        let (warn, info) = (logs.exits("WARN"), logs.exits("INFO"));
        assert!(
            ended && respawned.is_empty() && warn.is_empty() && info.len() == 1,
            "a stop is not a death (mark_first={mark_first}): ended={ended} \
             respawned={respawned:?} warn={warn:?} info={info:?}"
        );
        drop(guard);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_monitor_child_that_exits_after_the_stop_is_marked_is_not_respawned() {
        a_monitor_child_exits_during_a_stop(true).await;
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_monitor_child_that_exits_just_before_the_stop_is_marked_is_not_respawned() {
        a_monitor_child_exits_during_a_stop(false).await;
    }

    /// #4382 — a monitor child that exits after nobody reads its feed any more
    /// says nothing at all: nothing would read a respawned one either. Master's
    /// lines WARN at once.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_monitor_child_that_exits_after_its_feed_is_gone_logs_nothing() {
        let first = Duration::from_millis(400);
        let (logs, _logs) = Logs::start();
        let (_stop_tx, stop_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let guard = backend::supervise_until(waiting_monitor, tx, first, 4 * first, stop_rx)
            .expect("the first spawn must succeed");
        let pid = next_monitor_pid(&mut rx).await;
        drop(rx);
        sigterm(pid);
        tokio::time::sleep(2 * first).await;
        let (warn, info) = (logs.exits("WARN"), logs.exits("INFO"));
        assert!(
            warn.is_empty() && info.is_empty(),
            "the feed gone: warn={warn:?} info={info:?}"
        );
        drop(guard);
    }

    /// #4382 (AC2) — a monitor child ended while the process runs is still
    /// #1867's death, even by the very SIGTERM a stop would send: one WARN,
    /// once the grace has passed without a stop, then a respawn that wakes the
    /// monitor and a new child.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_monitor_child_ended_while_the_process_runs_warns_and_is_respawned() {
        let (logs, _logs) = Logs::start();
        let (_stop_tx, stop_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let guard = backend::supervise_until(
            waiting_monitor,
            tx,
            Duration::from_millis(100),
            Duration::from_millis(400),
            stop_rx,
        )
        .expect("the first spawn must succeed");
        let pid = next_monitor_pid(&mut rx).await;
        sigterm(pid);
        // The respawn: its synthetic wake-up first, then the new child's line.
        let mut woke = false;
        let next = loop {
            let (_, line) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("a respawn within 5 s")
                .expect("the feed is open");
            if line.contains("respawned") {
                woke = true;
            } else if let Some(p) = line.strip_prefix("RTM_ADD: fake route ") {
                break p.trim().parse::<i32>().expect("the new child's pid");
            }
        };
        assert!(woke, "the respawn must wake the monitor");
        assert_ne!(next, pid, "a new child, not the old one");
        let warns = logs.exits("WARN");
        assert_eq!(warns.len(), 1, "one WARN for one death: {warns:?}");
        println!("#4382 AC2: {}", warns[0]);
        assert_eq!(
            logs.exits("INFO"),
            Vec::<String>::new(),
            "a death under a running process is not a stop"
        );
        drop(guard);
    }

    /// #4435 — the monitor with its feed already closed, under a stand-in stop
    /// mark that reads `stopping`. With `burst`, one signal is queued first, so
    /// the close is seen inside that burst's quiet window. The sampler is never
    /// reached. What the monitor logged.
    async fn a_closed_feed(stopping: bool, burst: bool) -> Logs {
        let (logs, _logs) = Logs::start();
        let (_stop_tx, stop_rx) = watch::channel(stopping);
        let (raw_tx, raw_rx) = mpsc::unbounded_channel();
        let (snap_tx, _snap_rx) = watch::channel(Arc::new(NetSnapshot::default()));
        let (delta_tx, _deltas) = broadcast::channel(16);
        if burst {
            raw_tx.send((RawSignal::Route, String::new())).unwrap();
        }
        drop(raw_tx);
        tokio::time::timeout(
            Duration::from_secs(5),
            run_monitor_until(
                raw_rx,
                snap_tx,
                delta_tx,
                Arc::new(NetSnapshot::default()),
                NetSnapshot::default,
                ServerRoutes::new,
                path_cooldown_on,
                stop_rx,
                own_stamps(),
            ),
        )
        .await
        .expect("a monitor whose feed has closed returns at once");
        logs
    }

    /// #4435 (AC1) — a feed that closes as the process stops is the stop's,
    /// not a failure: no WARN, and one line at INFO, with a burst open or not.
    /// Master's lines WARN in both.
    #[tokio::test]
    async fn a_feed_closed_as_the_process_stops_logs_info_and_no_warn() {
        let mut wrong = Vec::new();
        for burst in [false, true] {
            let logs = a_closed_feed(true, burst).await;
            let warn = logs.lines("WARN", "netstate:");
            let info = logs.lines("INFO", "the network monitor stops with the process");
            if !(warn.is_empty() && info.len() == 1) {
                wrong.push(format!("burst={burst}: warn={warn:?} info={info:?}"));
            }
        }
        assert!(wrong.is_empty(), "a stop is not a failure: {wrong:#?}");
    }

    /// #4435 (AC2) — a feed that closes while the process runs is a failure,
    /// and subscribers fall back to their timers: one WARN, in its words as
    /// before, and nothing at INFO.
    #[tokio::test]
    async fn a_feed_closed_while_the_process_runs_warns() {
        for (burst, words) in [
            (
                false,
                "netstate: OS backend channel closed — monitor stopping (subscribers degrade to timers)",
            ),
            (
                true,
                "netstate: OS backend channel closed mid-burst — monitor stopping",
            ),
        ] {
            let logs = a_closed_feed(false, burst).await;
            let warn = logs.lines("WARN", "netstate:");
            assert!(
                warn.len() == 1 && warn[0].ends_with(words),
                "a failure keeps its WARN (burst={burst}): {warn:?}"
            );
            println!("#4435 AC2: {}", warn[0]);
            assert_eq!(
                logs.lines("INFO", "netstate:"),
                Vec::<String>::new(),
                "a close under a running process is not a stop (burst={burst})"
            );
        }
    }

    /// #4435 — the field's stop, end to end: the route monitor's child ends
    /// as the process stops, in either order against the mark (#4382's
    /// cells), its supervisor ends, and with it the feed's only sender; the
    /// network monitor then stops by itself, with no WARN from netstate and
    /// one line at INFO. Master's lines WARN "OS backend channel closed" here.
    /// The two cells' names say `monitor_child`, so the macOS lane's
    /// supervisor step (`-- monitor_child`) runs them too.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn the_network_monitor_at_a_stop(mark_first: bool) {
        let (first, max) = (Duration::from_millis(400), Duration::from_millis(1600));
        let (logs, _logs) = Logs::start();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (raw_tx, mut raw_rx) = mpsc::unbounded_channel();
        let guard = backend::supervise_until(waiting_monitor, raw_tx, first, max, stop_rx.clone())
            .expect("the first spawn must succeed");
        let pid = next_monitor_pid(&mut raw_rx).await;
        let (snap_tx, _snap_rx) = watch::channel(Arc::new(NetSnapshot::default()));
        let (delta_tx, _deltas) = broadcast::channel(16);
        let monitor = tokio::spawn(run_monitor_until(
            raw_rx,
            snap_tx,
            delta_tx,
            Arc::new(NetSnapshot::default()),
            NetSnapshot::default,
            ServerRoutes::new,
            path_cooldown_on,
            stop_rx,
            own_stamps(),
        ));
        if mark_first {
            stop_tx.send_replace(true);
            sigterm(pid);
        } else {
            sigterm(pid);
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop_tx.send_replace(true);
        }
        let ended = tokio::time::timeout(4 * max, monitor).await;
        let warn = logs.lines("WARN", "netstate:");
        let info = logs.lines("INFO", "the network monitor stops with the process");
        assert!(
            matches!(ended, Ok(Ok(()))) && warn.is_empty() && info.len() == 1,
            "the network monitor at a stop (mark_first={mark_first}): ended={ended:?} \
             warn={warn:?} info={info:?}"
        );
        drop(guard);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_monitor_child_ended_after_the_mark_ends_the_network_monitor_with_no_warn() {
        the_network_monitor_at_a_stop(true).await;
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_monitor_child_ended_just_before_the_mark_ends_the_network_monitor_with_no_warn() {
        the_network_monitor_at_a_stop(false).await;
    }

    /// The sampler runs on the host without privileges and produces a
    /// consistent snapshot (smoke — content is host-specific).
    #[test]
    fn sample_snapshot_smoke() {
        let s = sample_snapshot();
        // At least a loopback-stripped view exists; both calls agree.
        assert_eq!(s.ifaces, sample_snapshot().ifaces);
    }

    /// #3018 — the sample after a burst runs off the runtime worker. On a
    /// runtime with ONE thread, a ticker keeps ticking while a slow sample
    /// runs, and the sample's thread is not the runtime's. Inline, the ticker
    /// cannot run at all until the sample returns.
    #[test]
    fn a_slow_sample_does_not_hold_the_runtime() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static TICKS: AtomicUsize = AtomicUsize::new(0);
        static TICKS_DURING: AtomicUsize = AtomicUsize::new(usize::MAX);
        static SAMPLER_THREAD: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);
        fn slow_sample() -> NetSnapshot {
            *SAMPLER_THREAD.lock().unwrap() = Some(std::thread::current().id());
            let before = TICKS.load(Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            TICKS_DURING.store(TICKS.load(Ordering::SeqCst) - before, Ordering::SeqCst);
            // One new address: a Minor delta, so the test publishes without
            // stamping the process-wide Major clock (`last_major_within`).
            let mut s = NetSnapshot::default();
            s.ifaces.insert(
                "en9".into(),
                IfaceSnap {
                    v4: vec![Ipv4Addr::new(192, 0, 2, 7)],
                    ..Default::default()
                },
            );
            s
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let runtime_thread = std::thread::current().id();
        rt.block_on(async {
            let (raw_tx, raw_rx) = mpsc::unbounded_channel();
            let (snap_tx, snap_rx) = watch::channel(Arc::new(NetSnapshot::default()));
            let (delta_tx, mut deltas) = broadcast::channel(16);
            tokio::spawn(run_monitor(
                raw_rx,
                snap_tx,
                delta_tx,
                Arc::new(NetSnapshot::default()),
                slow_sample,
            ));
            tokio::spawn(async {
                loop {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    TICKS.fetch_add(1, Ordering::SeqCst);
                }
            });
            raw_tx.send((RawSignal::Addr, String::new())).unwrap();
            let d = tokio::time::timeout(Duration::from_secs(10), deltas.recv())
                .await
                .expect("the monitor publishes within 10 s")
                .expect("a delta");
            assert!(d.material && d.severity == Severity::Minor, "{}", d.summary);
            assert_eq!(
                snap_rx.borrow().ifaces.len(),
                1,
                "the published snapshot is the sample's"
            );
        });
        assert_ne!(
            SAMPLER_THREAD.lock().unwrap().expect("the sampler ran"),
            runtime_thread,
            "the sample ran on the runtime's own thread"
        );
        let during = TICKS_DURING.load(Ordering::SeqCst);
        assert!(
            during >= 3,
            "the runtime ticked {during} times during a 300 ms sample: the sample held it"
        );
    }

    // ── FR-156 D6: the move the update gate waits out ────────────────────────

    /// Stamps of a test's own: the process's are the update gate's.
    fn own_stamps() -> &'static Stamps {
        Box::leak(Box::new(Stamps::new()))
    }

    /// FR-165 P1's switch as a test hands it to the monitor, in place of the
    /// process's environment: on, its default.
    fn path_cooldown_on() -> bool {
        true
    }

    /// FR-165 P1's switch handed to the monitor off, as
    /// `ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN=0` sets it.
    fn path_cooldown_off() -> bool {
        false
    }

    /// What a route lookup names interface `name` (index `index`) by on this
    /// OS: the index on Windows, the name elsewhere.
    fn looked_up_as(name: &str, index: u32) -> String {
        if cfg!(windows) {
            index.to_string()
        } else {
            name.to_string()
        }
    }

    /// One interface: its name, its index, its IPv4 addresses and how many
    /// IPv6 addresses it holds (a link-local one counts).
    type Nic<'a> = (&'a str, u32, &'a [&'a str], usize);

    /// A host holding `nics`, whose far lookup leaves by `lookup` (name,
    /// index), with no exit: the uplink is the lookup.
    fn host(nics: &[Nic], lookup: (&str, u32)) -> NetSnapshot {
        let mut ifaces = BTreeMap::new();
        for (name, index, v4, v6_count) in nics {
            ifaces.insert(
                name.to_string(),
                IfaceSnap {
                    v4: v4.iter().map(|a| a.parse::<Ipv4Addr>().unwrap()).collect(),
                    v6_count: *v6_count,
                    vpn_class: false,
                    index: Some(*index),
                },
            );
        }
        let route = Some(DefaultRoute {
            ifref: looked_up_as(lookup.0, lookup.1),
            gateway: None,
        });
        NetSnapshot {
            ifaces,
            default_v4: route.clone(),
            uplink_v4: route,
            default_v6: None,
            uplink_v6: None,
            server_routes: ServerRoutes::new(),
            lan_captures: vec![],
        }
    }

    /// The cases of `cases` whose delta from `from` is not what `want` says:
    /// (a Major, a move of the control path).
    fn not_as_wanted(
        from: &NetSnapshot,
        cases: Vec<(&str, NetSnapshot)>,
        want: (bool, bool),
    ) -> Vec<String> {
        cases
            .into_iter()
            .filter_map(|(case, to)| {
                let Some(d) = diff(from, &to, true, true) else {
                    return Some(format!("{case}: no delta at all"));
                };
                let got = (d.severity == Severity::Major, d.control_path_moved);
                (got != want).then(|| {
                    format!(
                        "{case}: major={} control_path={} ({})",
                        got.0, got.1, d.summary
                    )
                })
            })
            .collect()
    }

    /// FR-156 D6 — an interface the lookup does not leave by ending is still a
    /// Major, as it always was, and not a move of the control path: a
    /// container's veth, whose only address is a link-local IPv6 one, and a
    /// WSL adapter, which holds an IPv4 address too.
    #[test]
    fn an_interface_the_lookup_does_not_leave_by_ending_is_a_major_and_not_a_control_path_move() {
        let nics: &[Nic] = &[
            ("eth0", 2, &["192.0.2.10"], 1),
            ("veth1a2b", 9, &[], 1),
            ("vEthernet (WSL)", 41, &["203.0.113.1"], 1),
        ];
        let up = host(nics, ("eth0", 2));
        let gone = |name: &str| {
            let mut s = up.clone();
            s.ifaces.remove(name);
            s
        };
        let cases = vec![
            ("a container's veth ended", gone("veth1a2b")),
            ("a WSL adapter ended", gone("vEthernet (WSL)")),
        ];
        let wrong = not_as_wanted(&up, cases, (true, false));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-165 P0 — the summary ends naming the interfaces that lost an
    /// address, so a line tells a container's end from a VPN's: a veth whose
    /// only address is a link-local IPv6 one and the WSL switch, which holds an
    /// IPv4 address too, each name themselves in `lost=`, in name order when
    /// they end together, and past two the rest are counted. An interface that
    /// stays and loses an address names itself too. A move of the lookup that
    /// loses nothing names none, and its summary is what it was.
    #[test]
    fn a_change_names_the_interfaces_that_lost_an_address() {
        let nics: &[Nic] = &[
            ("eth0", 2, &["192.0.2.10"], 2),
            ("wlan0", 3, &["198.51.100.20"], 1),
            ("veth1a2b", 9, &[], 1),
            ("vEthernet (WSL)", 41, &["203.0.113.1"], 1),
            ("veth3c4d", 10, &[], 1),
            ("veth5e6f", 11, &[], 1),
        ];
        let up = host(nics, ("eth0", 2));
        let gone = |names: &[&str]| {
            let mut s = up.clone();
            for name in names {
                s.ifaces.remove(*name);
            }
            s
        };
        let mut expired = up.clone();
        expired.ifaces.get_mut("eth0").unwrap().v6_count = 1;
        let cases = [
            (
                "a container's veth ended",
                gone(&["veth1a2b"]),
                Some("lost=veth1a2b"),
            ),
            (
                "the WSL switch ended",
                gone(&["vEthernet (WSL)"]),
                Some("lost=vEthernet (WSL)"),
            ),
            (
                "both ended",
                gone(&["veth1a2b", "vEthernet (WSL)"]),
                Some("lost=vEthernet (WSL),veth1a2b"),
            ),
            (
                "four ended",
                gone(&["veth5e6f", "veth3c4d", "veth1a2b", "vEthernet (WSL)"]),
                Some("lost=vEthernet (WSL),veth1a2b,+2"),
            ),
            (
                "an IPv6 address expired on the lookup's interface",
                expired,
                Some("lost=eth0"),
            ),
            ("the lookup moved", host(nics, ("wlan0", 3)), None),
        ];
        // The move's summary, word for word as before P0.
        let moved = format!(
            "default_moved=true v4_default={} addrs +0/-0 ifaces=6 (was 6, addrs 10→10)",
            looked_up_as("wlan0", 3)
        );
        let mut wrong = Vec::new();
        for (case, to, want) in cases {
            let Some(d) = diff(&up, &to, true, true) else {
                wrong.push(format!("{case}: no delta at all"));
                continue;
            };
            let named = match want {
                Some(lost) => d.summary.ends_with(&format!(" {lost}")),
                None => d.summary == moved,
            };
            if !named {
                wrong.push(format!(
                    "{case}: wants {:?} at the end of: {}",
                    want.unwrap_or(moved.as_str()),
                    d.summary
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 D6 — the far lookup moving is a Major and a move of the control
    /// path: onto another interface (Wi-Fi to Ethernet, or a full-tunnel VPN
    /// taking it), or to another gateway on the same one.
    #[test]
    fn a_lookup_move_is_a_major_and_a_control_path_move() {
        let nics: &[Nic] = &[
            ("eth0", 2, &["192.0.2.10"], 1),
            ("wlan0", 3, &["198.51.100.20"], 1),
        ];
        let up = host(nics, ("eth0", 2));
        let mut regated = up.clone();
        for route in [&mut regated.default_v4, &mut regated.uplink_v4] {
            route.as_mut().unwrap().gateway = Some("192.0.2.1".parse().unwrap());
        }
        let cases = vec![
            (
                "the lookup moved to another interface",
                host(nics, ("wlan0", 3)),
            ),
            ("the lookup moved to another gateway", regated),
        ];
        let wrong = not_as_wanted(&up, cases, (true, true));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 D6 — an address lost on the interface the lookup leaves by is a
    /// Major and a move of the control path, the lookup unmoved: an IPv4
    /// address (a lease renumbered), an IPv6 one (a temporary address that
    /// expired), and one on an alias of it (Linux's `eth0:1`), which the lookup
    /// names by its device's name.
    #[test]
    fn an_address_lost_on_the_lookups_interface_is_a_major_and_a_control_path_move() {
        let nics: &[Nic] = &[
            ("eth0", 2, &["192.0.2.10", "192.0.2.11"], 2),
            ("eth0:1", 2, &["192.0.2.12"], 0),
            ("wlan0", 3, &["198.51.100.20"], 1),
        ];
        let up = host(nics, ("eth0", 2));
        let with = |change: fn(&mut NetSnapshot)| {
            let mut s = up.clone();
            change(&mut s);
            s
        };
        let cases = vec![
            (
                "an IPv4 address",
                with(|s| {
                    s.ifaces.get_mut("eth0").unwrap().v4.pop();
                }),
            ),
            (
                "an IPv6 address",
                with(|s| s.ifaces.get_mut("eth0").unwrap().v6_count = 1),
            ),
            (
                "an alias's address",
                with(|s| {
                    s.ifaces.remove("eth0:1");
                }),
            ),
        ];
        let wrong = not_as_wanted(&up, cases, (true, true));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 D6 — under an exit, the lookup lands on our own adapter, and the
    /// uplink beneath it moving is a Major and a move of the control path. So
    /// is an address lost on the interface the uplink leaves by.
    #[test]
    fn the_uplink_beneath_an_exit_moving_is_a_major_and_a_control_path_move() {
        let nics: &[Nic] = &[
            ("eth0", 2, &["192.0.2.10", "192.0.2.11"], 1),
            ("eth1", 4, &["198.51.100.20"], 1),
        ];
        let under_exit = |uplink: (&str, u32)| {
            let mut s = host(nics, ("roomler0", 30));
            s.uplink_v4 = Some(DefaultRoute {
                ifref: looked_up_as(uplink.0, uplink.1),
                gateway: None,
            });
            s
        };
        let up = under_exit(("eth0", 2));
        let mut lost = up.clone();
        lost.ifaces.get_mut("eth0").unwrap().v4.pop();
        let cases = vec![
            ("the uplink moved", under_exit(("eth1", 4))),
            ("an address lost on the uplink's interface", lost),
        ];
        let wrong = not_as_wanted(&up, cases, (true, true));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 D6 — a lagged read of the delta stream counts as a move of
    /// either kind, as `next_major` has always read one as a Major: a delta
    /// lost to the lag may have been one. A closed stream is neither.
    #[tokio::test]
    async fn a_lag_reads_as_a_major_and_a_control_path_move() {
        use tokio::sync::broadcast::error::RecvError;
        let mut wrong = Vec::new();
        for kind in [MoveKind::Major, MoveKind::ControlPath] {
            if !kind.seen_in(&Err(RecvError::Lagged(3))) {
                wrong.push(format!("{kind:?}: a lag is no move"));
            }
            if kind.seen_in(&Err(RecvError::Closed)) {
                wrong.push(format!("{kind:?}: a closed stream is a move"));
            }
        }
        // `next_major` over a stream that lagged behind three Minors.
        let up = host(&[("eth0", 2, &["192.0.2.10"], 1)], ("eth0", 2));
        let mut more = up.clone();
        more.ifaces
            .get_mut("eth0")
            .unwrap()
            .v4
            .push("192.0.2.11".parse().unwrap());
        let minor = diff(&up, &more, true, false).expect("an address came");
        let (tx, rx) = broadcast::channel(1);
        for _ in 0..3 {
            tx.send(minor.clone()).unwrap();
        }
        let mut rx = Some(rx);
        match tokio::time::timeout(Duration::from_secs(5), next_major(&mut rx)).await {
            Ok(said) if said == "netstate deltas lagged — assuming a Major happened" => {}
            other => wrong.push(format!("next_major after a lag: {other:?}")),
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 D6 — the flap cooldown does not hide a move of the control path
    /// behind a container's Major in the same window. A container's veth ends:
    /// a Major, published and stamped as ever, that does not stamp the control
    /// path. A second later our own exit captures the lookup, the uplink
    /// beneath it unmoved: a move of the control path that the cooldown
    /// demotes to a Minor for the heavy lanes, since our own capture is damped
    /// by any recent Major (FR-97 N14), and it stamps the control path, which
    /// no cooldown damps. Each line of the monitor's says which it was. Until
    /// FR-165 P1 the move here was the lookup's to Wi-Fi, which a container's
    /// Major no longer demotes
    /// (`a_containers_major_does_not_spend_the_cooldown_a_real_move_needs`).
    #[tokio::test]
    async fn the_flap_cooldown_does_not_hide_a_control_path_move_behind_a_containers_major() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEP: AtomicUsize = AtomicUsize::new(0);
        fn before() -> NetSnapshot {
            let nics: &[Nic] = &[("eth0", 2, &["192.0.2.10"], 1), ("veth1a2b", 9, &[], 1)];
            host(nics, ("eth0", 2))
        }
        /// The host at the test's step: from 1 the veth is gone, from 2 the
        /// lookup leaves by our own adapter, the uplink still Ethernet.
        fn sampled() -> NetSnapshot {
            let mut s = before();
            let step = STEP.load(Ordering::SeqCst);
            if step >= 1 {
                s.ifaces.remove("veth1a2b");
            }
            if step >= 2 {
                s.default_v4 = host(&[], ("roomler0", 30)).default_v4;
            }
            s
        }
        let (logs, _logs) = Logs::start();
        let stamps = own_stamps();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (raw_tx, raw_rx) = mpsc::unbounded_channel();
        let (snap_tx, _snap_rx) = watch::channel(Arc::new(before()));
        let (delta_tx, mut deltas) = broadcast::channel(16);
        let monitor = tokio::spawn(run_monitor_until(
            raw_rx,
            snap_tx,
            delta_tx,
            Arc::new(before()),
            sampled,
            ServerRoutes::new,
            path_cooldown_on,
            stop_rx,
            stamps,
        ));
        let window = Duration::from_secs(600);
        let mut wrong: Vec<String> = Vec::new();

        STEP.store(1, Ordering::SeqCst);
        raw_tx.send((RawSignal::Iface, String::new())).unwrap();
        let d = tokio::time::timeout(Duration::from_secs(10), deltas.recv())
            .await
            .expect("the veth's end is published within 10 s")
            .expect("a delta");
        if d.severity != Severity::Major {
            wrong.push(format!("the veth's end is no Major: {}", d.summary));
        }
        if !stamps.major_within(window) {
            wrong.push("the veth's Major is not stamped".into());
        }
        if stamps.control_path_within(window) {
            wrong.push("the veth's Major stamped the control path".into());
        }

        STEP.store(2, Ordering::SeqCst);
        raw_tx.send((RawSignal::Route, String::new())).unwrap();
        let d = tokio::time::timeout(Duration::from_secs(10), deltas.recv())
            .await
            .expect("the capture is published within 10 s")
            .expect("a delta");
        if !d.own_capture_only {
            wrong.push(format!(
                "the capture is not our own capture only: {}",
                d.summary
            ));
        }
        if d.severity != Severity::Minor || !d.summary.contains("[major demoted: flap cooldown]") {
            wrong.push(format!("the cooldown did not demote it: {}", d.summary));
        }
        if !d.control_path_moved {
            wrong.push(format!(
                "the capture is no control-path move: {}",
                d.summary
            ));
        }
        if !stamps.control_path_within(window) {
            wrong.push("the cooldown hid the control path's move".into());
        }

        stop_tx.send_replace(true);
        drop(raw_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), monitor).await;
        let lines = logs.lines("INFO", "netstate: network changed");
        let said: Vec<bool> = lines
            .iter()
            .map(|l| l.contains("control_path=true"))
            .collect();
        if said != [false, true] {
            wrong.push(format!("the monitor's lines: {lines:#?}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    // ── FR-165 P1: the cooldown spends the real window only on a real move ──

    /// The host of a container's end and then a real move, at `step`: Ethernet,
    /// Wi-Fi and a container's veth, the far lookup by Ethernet. From 1 the
    /// veth is gone, and from 2 the lookup leaves by Wi-Fi.
    fn a_veth_ends_then_the_lookup_takes_wifi(step: usize) -> NetSnapshot {
        let nics: &[Nic] = &[
            ("eth0", 2, &["192.0.2.10"], 1),
            ("wlan0", 3, &["198.51.100.20"], 1),
            ("veth1a2b", 9, &[], 1),
        ];
        let mut s = host(nics, ("eth0", 2));
        if step >= 1 {
            s.ifaces.remove("veth1a2b");
        }
        if step >= 2 {
            let wifi = host(&[], ("wlan0", 3)).default_v4;
            s.default_v4 = wifi.clone();
            s.uplink_v4 = wifi;
        }
        s
    }

    /// FR-165 P1 — a container's Major does not spend the cooldown a real move
    /// needs. A container's veth ends: a Major, published and stamped as ever,
    /// that does not stamp the control path. A second later the lookup moves to
    /// Wi-Fi: a real move, which the veth's Major does not damp, so it is
    /// published as a Major for the heavy lanes, and it stamps the control
    /// path. Each line of the monitor's says which it was. Before P1 the
    /// cooldown demoted the move to a Minor (`[major demoted: flap cooldown]`).
    #[tokio::test]
    async fn a_containers_major_does_not_spend_the_cooldown_a_real_move_needs() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEP: AtomicUsize = AtomicUsize::new(0);
        fn before() -> NetSnapshot {
            a_veth_ends_then_the_lookup_takes_wifi(0)
        }
        fn sampled() -> NetSnapshot {
            a_veth_ends_then_the_lookup_takes_wifi(STEP.load(Ordering::SeqCst))
        }
        let (logs, _logs) = Logs::start();
        let stamps = own_stamps();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (raw_tx, raw_rx) = mpsc::unbounded_channel();
        let (snap_tx, _snap_rx) = watch::channel(Arc::new(before()));
        let (delta_tx, mut deltas) = broadcast::channel(16);
        let monitor = tokio::spawn(run_monitor_until(
            raw_rx,
            snap_tx,
            delta_tx,
            Arc::new(before()),
            sampled,
            ServerRoutes::new,
            path_cooldown_on,
            stop_rx,
            stamps,
        ));
        let window = Duration::from_secs(600);
        let mut wrong: Vec<String> = Vec::new();

        STEP.store(1, Ordering::SeqCst);
        raw_tx.send((RawSignal::Iface, String::new())).unwrap();
        let d = tokio::time::timeout(Duration::from_secs(10), deltas.recv())
            .await
            .expect("the veth's end is published within 10 s")
            .expect("a delta");
        if d.severity != Severity::Major || d.control_path_moved {
            wrong.push(format!(
                "the veth's end: {:?} control_path={} ({})",
                d.severity, d.control_path_moved, d.summary
            ));
        }
        if !stamps.major_within(window) {
            wrong.push("the veth's Major is not stamped".into());
        }
        if stamps.control_path_within(window) {
            wrong.push("the veth's Major stamped the control path".into());
        }

        STEP.store(2, Ordering::SeqCst);
        raw_tx.send((RawSignal::Route, String::new())).unwrap();
        let d = tokio::time::timeout(Duration::from_secs(10), deltas.recv())
            .await
            .expect("the lookup's move is published within 10 s")
            .expect("a delta");
        if d.severity != Severity::Major || d.summary.contains("[major demoted") {
            wrong.push(format!("the cooldown demoted the real move: {}", d.summary));
        }
        if !d.control_path_moved {
            wrong.push(format!(
                "the lookup's move is no control-path move: {}",
                d.summary
            ));
        }
        if !stamps.control_path_within(window) {
            wrong.push("the lookup's move did not stamp the control path".into());
        }

        stop_tx.send_replace(true);
        drop(raw_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), monitor).await;
        let lines = logs.lines("INFO", "netstate: network changed");
        let want = [
            "severity=Major control_path=false real_move=false",
            "severity=Major control_path=true real_move=true",
        ];
        if lines.len() != want.len() || !lines.iter().zip(want).all(|(l, w)| l.contains(w)) {
            wrong.push(format!("the monitor's lines, wanted {want:?}: {lines:#?}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-165 P1's switch, end to end: the cell above, with the monitor handed
    /// the switch off (`ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN=0`). The veth's
    /// end then spends the real window, as every Major but our own exit's
    /// capture did before P1, so the lookup's move a second later is demoted
    /// to a Minor, and both lines say `real_move=true`.
    #[tokio::test]
    async fn with_the_path_cooldown_switch_off_a_containers_major_demotes_a_real_move_as_before() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEP: AtomicUsize = AtomicUsize::new(0);
        fn before() -> NetSnapshot {
            a_veth_ends_then_the_lookup_takes_wifi(0)
        }
        fn sampled() -> NetSnapshot {
            a_veth_ends_then_the_lookup_takes_wifi(STEP.load(Ordering::SeqCst))
        }
        use RawSignal::{Iface, Route};
        let (got, lines) =
            verdicts_of_steps(before, sampled, &STEP, &[Iface, Route], path_cooldown_off).await;
        let wrong = steps_not_as_wanted(
            &got,
            &lines,
            &[
                "Major control_path=false real_move=true",
                "Minor demoted control_path=true real_move=true",
            ],
        );
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// What a test reads off one published delta: its severity, whether the
    /// cooldown demoted it, and whether it moved the control path.
    fn verdict(d: &NetDelta) -> String {
        format!(
            "{:?}{} control_path={}",
            d.severity,
            if d.summary.contains("[major demoted: flap cooldown]") {
                " demoted"
            } else {
                ""
            },
            d.control_path_moved
        )
    }

    /// FR-165 P1 — the monitor, handed `path_cooldown` as its switch, fed one
    /// burst per entry of `signals`. Before each, the test's `step` moves on by
    /// one, so `sampled` gives the host as it is at that step, and each burst's
    /// delta is read before the next is sent. Each delta's [`verdict`] with its
    /// summary, and the monitor's "network changed" lines.
    async fn verdicts_of_steps(
        before: fn() -> NetSnapshot,
        sampled: fn() -> NetSnapshot,
        step: &'static std::sync::atomic::AtomicUsize,
        signals: &[RawSignal],
        path_cooldown: fn() -> bool,
    ) -> (Vec<(String, String)>, Vec<String>) {
        let (logs, _logs) = Logs::start();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (raw_tx, raw_rx) = mpsc::unbounded_channel();
        let (snap_tx, _snap_rx) = watch::channel(Arc::new(before()));
        let (delta_tx, mut deltas) = broadcast::channel(16);
        let monitor = tokio::spawn(run_monitor_until(
            raw_rx,
            snap_tx,
            delta_tx,
            Arc::new(before()),
            sampled,
            ServerRoutes::new,
            path_cooldown,
            stop_rx,
            own_stamps(),
        ));
        let mut out = Vec::new();
        for (n, signal) in signals.iter().enumerate() {
            step.store(n + 1, std::sync::atomic::Ordering::SeqCst);
            raw_tx.send((*signal, String::new())).unwrap();
            let d = tokio::time::timeout(Duration::from_secs(10), deltas.recv())
                .await
                .unwrap_or_else(|_| panic!("step {} is published within 10 s", n + 1))
                .expect("a delta");
            out.push((verdict(&d), d.summary));
        }
        stop_tx.send_replace(true);
        drop(raw_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), monitor).await;
        (out, logs.lines("INFO", "netstate: network changed"))
    }

    /// The steps whose [`verdict`] is not `want`'s, and the monitor's lines
    /// that do not say what their step's verdict says. A `want` may end with
    /// ` real_move=<bool>`, which only the line says.
    fn steps_not_as_wanted(
        got: &[(String, String)],
        lines: &[String],
        want: &[&str],
    ) -> Vec<String> {
        let mut wrong: Vec<String> = Vec::new();
        if got.len() != want.len() || lines.len() != want.len() {
            wrong.push(format!(
                "{} steps and {} lines, wanted {}: {lines:#?}",
                got.len(),
                lines.len(),
                want.len()
            ));
        }
        for (n, ((verdict, summary), want)) in got.iter().zip(want).enumerate() {
            // The delta carries no `real_move`: it is its line's alone.
            let of_delta = want.split_once(" real_move=").map_or(*want, |(d, _)| d);
            if verdict != of_delta {
                wrong.push(format!(
                    "step {}: {verdict}, wanted {want} ({summary})",
                    n + 1
                ));
            }
        }
        for (n, (line, &want)) in lines.iter().zip(want).enumerate() {
            // `Minor demoted control_path=true` reads `severity=Minor
            // control_path=true` on its line, and the summary's suffix.
            let (severity, rest) = want.split_once(' ').unwrap_or((want, ""));
            let demoted = rest.starts_with("demoted ");
            let path = rest.trim_start_matches("demoted ");
            if !(line.contains(&format!("severity={severity} {path}"))
                && line.contains("[major demoted: flap cooldown]") == demoted)
            {
                wrong.push(format!("line {}, wanted {want}: {line}", n + 1));
            }
        }
        wrong
    }

    /// FR-165 P1 — a storm of container ends publishes one Major a window, and
    /// a real move inside it still publishes. Three veths end one after
    /// another, and the lookup moves after the second: the first end is a
    /// Major; the second is damped by it; the move is a real move, which no
    /// container's Major damps; the third end is damped by the move. Before P1
    /// every Major after the first was demoted, the move's included.
    #[tokio::test]
    async fn a_storm_of_container_ends_publishes_one_major_a_window_and_a_real_move_still_publishes()
     {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEP: AtomicUsize = AtomicUsize::new(0);
        fn before() -> NetSnapshot {
            let nics: &[Nic] = &[
                ("eth0", 2, &["192.0.2.10"], 1),
                ("wlan0", 3, &["198.51.100.20"], 1),
                ("veth0a", 9, &[], 1),
                ("veth0b", 10, &[], 1),
                ("veth0c", 11, &[], 1),
            ];
            host(nics, ("eth0", 2))
        }
        /// The host at the test's step: veth A ends at 1, veth B at 2, the
        /// lookup leaves by Wi-Fi from 3, and veth C ends at 4.
        fn sampled() -> NetSnapshot {
            let mut s = before();
            let step = STEP.load(Ordering::SeqCst);
            for (at, veth) in [(1, "veth0a"), (2, "veth0b"), (4, "veth0c")] {
                if step >= at {
                    s.ifaces.remove(veth);
                }
            }
            if step >= 3 {
                let wifi = host(&[], ("wlan0", 3)).default_v4;
                s.default_v4 = wifi.clone();
                s.uplink_v4 = wifi;
            }
            s
        }
        use RawSignal::{Iface, Route};
        let (got, lines) = verdicts_of_steps(
            before,
            sampled,
            &STEP,
            &[Iface, Iface, Route, Iface],
            path_cooldown_on,
        )
        .await;
        let wrong = steps_not_as_wanted(
            &got,
            &lines,
            &[
                "Major control_path=false",
                "Minor demoted control_path=false",
                "Major control_path=true",
                "Minor demoted control_path=false",
            ],
        );
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-165 P1 keeps N14's storm guard: a default route that flaps still
    /// publishes one Major a window. The far lookup flips from Ethernet to
    /// Wi-Fi, back, and to Wi-Fi again. Each flip is a real move: the first is
    /// a Major, and it damps the other two. It held before P1 too: a guard.
    #[tokio::test]
    async fn a_flapping_default_route_still_publishes_one_major_a_window() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEP: AtomicUsize = AtomicUsize::new(0);
        fn before() -> NetSnapshot {
            let nics: &[Nic] = &[
                ("eth0", 2, &["192.0.2.10"], 1),
                ("wlan0", 3, &["198.51.100.20"], 1),
            ];
            host(nics, ("eth0", 2))
        }
        /// The host at the test's step: the lookup leaves by Wi-Fi at an odd
        /// step and by Ethernet at an even one.
        fn sampled() -> NetSnapshot {
            let mut s = before();
            if STEP.load(Ordering::SeqCst) % 2 == 1 {
                let wifi = host(&[], ("wlan0", 3)).default_v4;
                s.default_v4 = wifi.clone();
                s.uplink_v4 = wifi;
            }
            s
        }
        use RawSignal::Route;
        let (got, lines) = verdicts_of_steps(
            before,
            sampled,
            &STEP,
            &[Route, Route, Route],
            path_cooldown_on,
        )
        .await;
        let wrong = steps_not_as_wanted(
            &got,
            &lines,
            &[
                "Major control_path=true",
                "Minor demoted control_path=true",
                "Minor demoted control_path=true",
            ],
        );
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-165 AC2's read on the fleet, over a monitor's "network changed"
    /// lines: the demoted lines that say `real_move=true` with no published
    /// `real_move=true` Major before them, and the lines that do not say
    /// `real_move` at all. A test's steps are seconds apart, so every line is
    /// inside one 120 s window.
    fn demoted_real_moves_with_none_published_before(lines: &[String]) -> Vec<String> {
        let mut wrong = Vec::new();
        let mut published = false;
        for (n, line) in lines.iter().enumerate() {
            let real = match (
                line.contains("real_move=true"),
                line.contains("real_move=false"),
            ) {
                (true, false) => true,
                (false, true) => false,
                _ => {
                    wrong.push(format!("line {} says no real_move: {line}", n + 1));
                    continue;
                }
            };
            let demoted = line.contains("[major demoted: flap cooldown]");
            if real && demoted && !published {
                wrong.push(format!(
                    "line {}: a real move demoted with none published before it: {line}",
                    n + 1
                ));
            }
            published |= real && !demoted && line.contains("severity=Major");
        }
        wrong
    }

    /// FR-165 P1 — each line says whether its change is a real move
    /// (`real_move=`), so AC2's read on the fleet tells the cooldown's
    /// demotions apart: every demoted line that says `real_move=true` has a
    /// published `real_move=true` Major in the 120 s before it. A container's
    /// veth ends, a Major off the control path. Our own exit then captures the
    /// lookup, the uplink beneath it unmoved: a move of the control path that
    /// any recent Major damps, so its line says `severity=Minor
    /// control_path=true` after a published `control_path=false` Major, a pair
    /// no line could explain before it said `real_move=false`. The uplink
    /// beneath the exit then moves to Wi-Fi, a real move that no Major before
    /// it damps, and back to Ethernet, a real move that the one before damps.
    #[tokio::test]
    async fn each_line_says_whether_its_change_is_a_real_move() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEP: AtomicUsize = AtomicUsize::new(0);
        fn before() -> NetSnapshot {
            let nics: &[Nic] = &[
                ("eth0", 2, &["192.0.2.10"], 1),
                ("wlan0", 3, &["198.51.100.20"], 1),
                ("veth1a2b", 9, &[], 1),
            ];
            host(nics, ("eth0", 2))
        }
        /// The host at the test's step: from 1 the veth is gone, from 2 the
        /// lookup leaves by our own adapter, and the uplink beneath it is
        /// Wi-Fi at 3 and Ethernet before and after.
        fn sampled() -> NetSnapshot {
            let mut s = before();
            let step = STEP.load(Ordering::SeqCst);
            if step >= 1 {
                s.ifaces.remove("veth1a2b");
            }
            if step >= 2 {
                s.default_v4 = host(&[], ("roomler0", 30)).default_v4;
            }
            if step == 3 {
                s.uplink_v4 = host(&[], ("wlan0", 3)).default_v4;
            }
            s
        }
        use RawSignal::{Iface, Route};
        let (got, lines) = verdicts_of_steps(
            before,
            sampled,
            &STEP,
            &[Iface, Route, Route, Route],
            path_cooldown_on,
        )
        .await;
        let mut wrong = steps_not_as_wanted(
            &got,
            &lines,
            &[
                "Major control_path=false real_move=false",
                "Minor demoted control_path=true real_move=false",
                "Major control_path=true real_move=true",
                "Minor demoted control_path=true real_move=true",
            ],
        );
        wrong.extend(demoted_real_moves_with_none_published_before(&lines));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    // ── FR-156 P2b1b: the route to the server ────────────────────────────────

    /// The server's address in these cells.
    fn server() -> IpAddr {
        "203.0.113.80".parse().unwrap()
    }

    /// A route lookup's answer: interface `name` (index `index`), through
    /// `gateway` if one.
    fn via(name: &str, index: u32, gateway: Option<&str>) -> Option<DefaultRoute> {
        Some(DefaultRoute {
            ifref: looked_up_as(name, index),
            gateway: gateway.map(|g| g.parse().unwrap()),
        })
    }

    /// The interfaces of a host on Ethernet with a split tunnel's adapter up.
    const SPLIT_NICS: &[Nic<'static>] = &[
        ("eth0", 2, &["192.0.2.10"], 1),
        ("tun0", 7, &["10.8.0.2", "10.8.0.3"], 0),
    ];

    /// That host, whose far lookup leaves by Ethernet, with no server address.
    fn split_host_alone() -> NetSnapshot {
        host(SPLIT_NICS, ("eth0", 2))
    }

    /// That host, with the route toward the server's address `route`.
    fn split_host(route: Option<DefaultRoute>) -> NetSnapshot {
        let mut s = split_host_alone();
        s.server_routes.insert(server(), route);
        s
    }

    /// FR-156 P2b1b — the route toward the server's address moving, while the
    /// far lookup and every address stay put, is a move of the control path:
    /// a split tunnel that takes the server's address and nothing else,
    /// another gateway, a lookup that newly fails, one that newly answers. It
    /// is no Major and immaterial, as the same burst was before, so every
    /// subscriber reads it as it read that one.
    #[test]
    fn a_move_of_the_route_to_the_server_is_a_control_path_move_and_no_major() {
        let direct = split_host(via("eth0", 2, Some("192.0.2.1")));
        let cases = vec![
            (
                "a split tunnel took the server's address",
                direct.clone(),
                split_host(via("tun0", 7, None)),
            ),
            (
                "another gateway on the same interface",
                direct.clone(),
                split_host(via("eth0", 2, Some("192.0.2.254"))),
            ),
            ("the lookup newly fails", direct.clone(), split_host(None)),
            ("the lookup newly answers", split_host(None), direct),
        ];
        let mut wrong = Vec::new();
        for (case, from, to) in cases {
            let Some(d) = diff(&from, &to, false, false) else {
                wrong.push(format!("{case}: no delta at all"));
                continue;
            };
            let read = Ok(d.clone());
            let got = [
                d.severity == Severity::Major,
                d.material,
                d.control_path_moved,
                d.server_route_moved,
                MoveKind::ControlPath.seen_in(&read),
                MoveKind::Major.seen_in(&read),
            ];
            if got != [false, false, true, true, true, false] {
                wrong.push(format!(
                    "{case}: [major, material, control_path, server_route, read as a \
                     control-path move, read as a Major] = {got:?} ({})",
                    d.summary
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 P2b1b — an address in one snapshot only moved nothing: one new
    /// to netstate is a baseline, and one no longer kept was replaced by its
    /// server's next connect or pushed out by the cap.
    #[test]
    fn a_server_address_in_one_snapshot_only_is_a_baseline_and_no_move() {
        let routed = split_host(via("tun0", 7, None));
        let cases = [
            (
                "an address new to netstate",
                split_host_alone(),
                routed.clone(),
            ),
            ("an address no longer kept", routed, split_host_alone()),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter_map(|(case, from, to)| {
                diff(from, to, false, false).map(|d| format!("{case}: {}", d.summary))
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 P2b1b — an address lost on the interface the route to the server
    /// leaves by is a Major, as any lost address always was, and now a move of
    /// the control path too, as one lost on the far lookup's interface is.
    #[test]
    fn an_address_lost_on_the_server_routes_interface_is_a_control_path_move() {
        let up = split_host(via("tun0", 7, None));
        let mut lost = up.clone();
        lost.ifaces.get_mut("tun0").unwrap().v4.pop();
        let cases = vec![(
            "an address lost on the interface the route to the server leaves by",
            lost,
        )];
        let wrong = not_as_wanted(&up, cases, (true, true));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 P2b1b — the route to the server changes no other verdict: the
    /// severity, `material`, the far lookup's move, the address counts and the
    /// exit's own capture are what the same two snapshots without any server
    /// address give, for a container's end, a far lookup's move, a new address
    /// and a LAN capture's onset, each with the route to the server moving and
    /// not.
    #[test]
    fn the_route_to_the_server_changes_no_other_verdict() {
        fn verdict(d: Option<NetDelta>) -> Option<(bool, bool, bool, usize, usize, bool)> {
            d.map(|d| {
                (
                    d.severity == Severity::Major,
                    d.material,
                    d.default_route_moved,
                    d.addrs_added,
                    d.addrs_removed,
                    d.own_capture_only,
                )
            })
        }
        let nics: &[Nic] = &[
            ("eth0", 2, &["192.0.2.10"], 1),
            ("wlan0", 3, &["198.51.100.20"], 1),
            ("veth1a2b", 9, &[], 1),
        ];
        let up = host(nics, ("eth0", 2));
        let mut veth_gone = up.clone();
        veth_gone.ifaces.remove("veth1a2b");
        let mut new_address = up.clone();
        new_address
            .ifaces
            .get_mut("wlan0")
            .unwrap()
            .v4
            .push("198.51.100.21".parse().unwrap());
        let mut captured = up.clone();
        captured.lan_captures.push(LanCapture {
            prefix: "198.51.100.0/24".into(),
            owner: "wlan0".into(),
            via_ifref: looked_up_as("eth0", 2),
            via_name: Some("eth0".into()),
        });
        let changes = [
            ("a container's veth ended", veth_gone),
            ("the far lookup moved", host(nics, ("wlan0", 3))),
            ("an address came", new_address),
            ("a LAN capture began", captured),
        ];
        let with_route = |s: &NetSnapshot, route: Option<DefaultRoute>| {
            let mut s = s.clone();
            s.server_routes.insert(server(), route);
            s
        };
        let mut wrong = Vec::new();
        for (case, to) in &changes {
            for (moved, route) in [(false, via("eth0", 2, None)), (true, via("wlan0", 3, None))] {
                let alone = verdict(diff(&up, to, true, true));
                let from = with_route(&up, via("eth0", 2, None));
                let got = verdict(diff(&from, &with_route(to, route), true, true));
                if got != alone {
                    wrong.push(format!(
                        "{case} (the route to the server moved: {moved}): {got:?}, without \
                         a server address {alone:?}"
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 P2b1b — with the switch off no route toward a server is looked
    /// up at all, so the snapshot holds none and a split tunnel that takes the
    /// server's address moves nothing; with it on, one lookup per address.
    #[test]
    fn the_server_route_switch_off_looks_up_no_route() {
        let calls = std::cell::Cell::new(0usize);
        let lookup = |_: IpAddr| {
            calls.set(calls.get() + 1);
            via("eth0", 2, None)
        };
        let addrs = [server(), "198.51.100.81".parse().unwrap()];
        let off = server_lookups(false, &addrs, lookup);
        assert!(
            off.is_empty() && calls.get() == 0,
            "the switch off: {off:?} after {} lookups",
            calls.get()
        );
        let sampled_off = |route: Option<DefaultRoute>| {
            let mut s = split_host_alone();
            s.server_routes = server_lookups(false, &addrs, |_| route.clone());
            s
        };
        let moved = diff(
            &sampled_off(via("eth0", 2, Some("192.0.2.1"))),
            &sampled_off(via("tun0", 7, None)),
            false,
            false,
        );
        assert!(
            moved.is_none(),
            "the switch off, a split tunnel moved: {:?}",
            moved.map(|d| d.summary)
        );
        let on = server_lookups(true, &addrs, lookup);
        assert_eq!((on.len(), calls.get()), (2, 2), "one lookup per address");
    }

    /// FR-156 P2b1b — each server's last address is kept, each address once,
    /// up to the cap, and none that is no route off the host.
    #[test]
    fn the_control_peers_keep_each_servers_last_address_once_up_to_the_cap() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let mut wrong: Vec<String> = Vec::new();
        let mut peers = ControlPeers::default();
        if !peers.note("roomler.example:443", ip("203.0.113.80")) {
            wrong.push("a first address is not new".into());
        }
        if peers.note("other.example:443", ip("203.0.113.80")) {
            wrong.push("an address kept already, by another server, is new".into());
        }
        if !peers.note("roomler.example:443", ip("203.0.113.81")) {
            wrong.push("a server's next address is not new".into());
        }
        if peers.addrs() != [ip("203.0.113.80"), ip("203.0.113.81")] {
            wrong.push(format!(
                "a server's next address replaces its own and no other: {:?}",
                peers.addrs()
            ));
        }
        for (front, loopback) in [("127.0.0.1:5001", "127.0.0.1"), ("[::1]:5001", "::1")] {
            if peers.note(front, ip(loopback)) || peers.addrs().contains(&ip(loopback)) {
                wrong.push(format!("{loopback} is kept"));
            }
        }
        peers.note("dual.example:443", ip("::ffff:203.0.113.82"));
        if !peers.addrs().contains(&ip("203.0.113.82")) {
            wrong.push(format!(
                "an IPv4-mapped address is not kept as IPv4: {:?}",
                peers.addrs()
            ));
        }
        let mut capped = ControlPeers::default();
        for n in 0..=CONTROL_PEERS_CAP {
            capped.note(
                &format!("s{n}.example:443"),
                ip(&format!("198.51.100.{}", 100 + n)),
            );
        }
        let kept = capped.addrs();
        if kept.len() != CONTROL_PEERS_CAP || kept.contains(&ip("198.51.100.100")) {
            wrong.push(format!("past the cap, the oldest goes: {kept:?}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 P2b1b — a baseline is taken for a new address only: a route the
    /// snapshot holds stays as it was sampled, so a move since then is still
    /// the next sample's to see.
    #[test]
    fn a_baseline_never_replaces_a_route_already_held() {
        let held = split_host(via("eth0", 2, Some("192.0.2.1")));
        let other: IpAddr = "198.51.100.81".parse().unwrap();
        let looked_up = ServerRoutes::from([
            (server(), via("tun0", 7, None)),
            (other, via("eth0", 2, None)),
        ]);
        let base = with_baselines(&held, looked_up);
        assert_eq!(
            base.server_routes.get(&server()),
            Some(&via("eth0", 2, Some("192.0.2.1"))),
            "a route held stays as it was"
        );
        assert_eq!(
            base.server_routes.get(&other),
            Some(&via("eth0", 2, None)),
            "a new address takes its baseline"
        );
    }

    /// FR-156 P2b1b — the field's case through the monitor. A control
    /// connection reaches the server: its route is looked up as a baseline,
    /// and nothing is published. A split tunnel then takes the server's
    /// address and nothing else: the next burst is a move of the control
    /// path, stamped, and no Major; the snapshot published holds the route's
    /// new lookup; one line at INFO says so, and it is not a "network
    /// changed" line, every one of which a material change still writes.
    #[tokio::test]
    async fn a_new_control_address_takes_a_baseline_and_its_routes_move_is_stamped() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEP: AtomicUsize = AtomicUsize::new(0);
        static BASELINES: AtomicUsize = AtomicUsize::new(0);
        /// The route toward the server at the test's step: direct, and from
        /// step 1 through the split tunnel.
        fn routes_now() -> ServerRoutes {
            let route = if STEP.load(Ordering::SeqCst) >= 1 {
                via("tun0", 7, None)
            } else {
                via("eth0", 2, Some("192.0.2.1"))
            };
            ServerRoutes::from([(server(), route)])
        }
        /// The baseline lookup: read before it is counted, so the test cannot
        /// move the step between the two.
        fn baseline() -> ServerRoutes {
            let routes = routes_now();
            BASELINES.fetch_add(1, Ordering::SeqCst);
            routes
        }
        fn sampled() -> NetSnapshot {
            let mut s = split_host_alone();
            s.server_routes = routes_now();
            s
        }
        let (logs, _logs) = Logs::start();
        let stamps = own_stamps();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (raw_tx, raw_rx) = mpsc::unbounded_channel();
        let (snap_tx, snap_rx) = watch::channel(Arc::new(split_host_alone()));
        let (delta_tx, mut deltas) = broadcast::channel(16);
        let monitor = tokio::spawn(run_monitor_until(
            raw_rx,
            snap_tx,
            delta_tx,
            Arc::new(split_host_alone()),
            sampled,
            baseline,
            path_cooldown_on,
            stop_rx,
            stamps,
        ));
        let window = Duration::from_secs(600);
        let mut wrong: Vec<String> = Vec::new();

        raw_tx
            .send((RawSignal::ControlPeer, String::new()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while BASELINES.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the baseline is looked up within 10 s");

        STEP.store(1, Ordering::SeqCst);
        raw_tx.send((RawSignal::Route, String::new())).unwrap();
        // The first delta published: the baseline's burst published none.
        let d = tokio::time::timeout(Duration::from_secs(10), deltas.recv())
            .await
            .expect("a delta within 10 s")
            .expect("a delta");
        if !(d.control_path_moved && d.server_route_moved) {
            wrong.push(format!(
                "the route's move is no control-path move: {}",
                d.summary
            ));
        }
        if d.material || d.severity == Severity::Major {
            wrong.push(format!(
                "the route's move is material or a Major: {}",
                d.summary
            ));
        }
        if !stamps.control_path_within(window) {
            wrong.push("the route's move is not stamped".into());
        }
        if stamps.major_within(window) {
            wrong.push("the route's move stamped a Major".into());
        }
        let published = snap_rx.borrow().server_routes.get(&server()).cloned();
        if published != Some(via("tun0", 7, None)) {
            wrong.push(format!(
                "the snapshot published holds {published:?} for the server"
            ));
        }

        stop_tx.send_replace(true);
        drop(raw_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), monitor).await;
        let moved = logs.lines("INFO", "netstate: the route to the server moved");
        // FR-165 P1: a Minor spends no window, and its line names its class.
        if !(moved.len() == 1
            && moved[0].contains("control_path=true real_move=true")
            && moved[0].contains("server_route=true"))
        {
            wrong.push(format!("the monitor's line: {moved:#?}"));
        }
        let changed = logs.lines("INFO", "netstate: network changed");
        if !changed.is_empty() {
            wrong.push(format!("an immaterial move wrote {changed:#?}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 P2b1b — P2b1's cooldown cell, with the route to the server. A
    /// container's veth ends: a Major, published and stamped as ever, that
    /// does not stamp the control path. A second later a split tunnel takes
    /// the server's address: no Major, so the cooldown has nothing to demote,
    /// and a move of the control path, which it stamps undamped.
    #[tokio::test]
    async fn the_flap_cooldown_does_not_hide_a_server_route_move_behind_a_containers_major() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEP: AtomicUsize = AtomicUsize::new(0);
        fn before() -> NetSnapshot {
            let nics: &[Nic] = &[
                ("eth0", 2, &["192.0.2.10"], 1),
                ("tun0", 7, &["10.8.0.2"], 0),
                ("veth1a2b", 9, &[], 1),
            ];
            let mut s = host(nics, ("eth0", 2));
            s.server_routes
                .insert(server(), via("eth0", 2, Some("192.0.2.1")));
            s
        }
        /// The host at the test's step: from 1 the veth is gone, from 2 the
        /// route to the server leaves by the split tunnel.
        fn sampled() -> NetSnapshot {
            let mut s = before();
            let step = STEP.load(Ordering::SeqCst);
            if step >= 1 {
                s.ifaces.remove("veth1a2b");
            }
            if step >= 2 {
                s.server_routes.insert(server(), via("tun0", 7, None));
            }
            s
        }
        let (logs, _logs) = Logs::start();
        let stamps = own_stamps();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (raw_tx, raw_rx) = mpsc::unbounded_channel();
        let (snap_tx, _snap_rx) = watch::channel(Arc::new(before()));
        let (delta_tx, mut deltas) = broadcast::channel(16);
        let monitor = tokio::spawn(run_monitor_until(
            raw_rx,
            snap_tx,
            delta_tx,
            Arc::new(before()),
            sampled,
            ServerRoutes::new,
            path_cooldown_on,
            stop_rx,
            stamps,
        ));
        let window = Duration::from_secs(600);
        let mut wrong: Vec<String> = Vec::new();

        STEP.store(1, Ordering::SeqCst);
        raw_tx.send((RawSignal::Iface, String::new())).unwrap();
        let d = tokio::time::timeout(Duration::from_secs(10), deltas.recv())
            .await
            .expect("the veth's end is published within 10 s")
            .expect("a delta");
        if d.severity != Severity::Major || d.control_path_moved {
            wrong.push(format!(
                "the veth's end: {:?} control_path={} ({})",
                d.severity, d.control_path_moved, d.summary
            ));
        }
        if !stamps.major_within(window) || stamps.control_path_within(window) {
            wrong.push("the veth's end: a Major stamped, and the control path not".into());
        }

        STEP.store(2, Ordering::SeqCst);
        raw_tx.send((RawSignal::Route, String::new())).unwrap();
        let d = tokio::time::timeout(Duration::from_secs(10), deltas.recv())
            .await
            .expect("the route's move is published within 10 s")
            .expect("a delta");
        if !d.control_path_moved || d.severity != Severity::Minor {
            wrong.push(format!(
                "the route's move: {:?} control_path={} ({})",
                d.severity, d.control_path_moved, d.summary
            ));
        }
        if !stamps.control_path_within(window) {
            wrong.push("the cooldown hid the route's move".into());
        }

        stop_tx.send_replace(true);
        drop(raw_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), monitor).await;
        let changed = logs.lines("INFO", "netstate: network changed");
        let moved = logs.lines("INFO", "netstate: the route to the server moved");
        if !(changed.len() == 1
            && changed[0].contains("control_path=false")
            && moved.len() == 1
            && moved[0].contains("control_path=true"))
        {
            wrong.push(format!("the monitor's lines: {changed:#?} {moved:#?}"));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    // ── FR-165 P0: the read that sets each race against its netstate line ────

    /// What FR-165 P0's read (`scripts/netchange-read.cjs`) names `name`: the
    /// rest of the one line its `const` is written on, without the `;`.
    fn netchange_named(name: &str) -> &'static str {
        let start = format!("const {name} = ");
        include_str!("../../../../scripts/netchange-read.cjs")
            .lines()
            .find_map(|line| line.strip_prefix(start.as_str()))
            .and_then(|rest| rest.strip_suffix(';'))
            .unwrap_or_else(|| panic!("the reader names {name}"))
    }

    /// A string the reader names, as it writes it: in single quotes, with no
    /// escape.
    fn netchange_text(name: &str) -> &'static str {
        let quoted = netchange_named(name);
        let text = quoted
            .strip_prefix('\'')
            .and_then(|rest| rest.strip_suffix('\''))
            .unwrap_or_else(|| panic!("{name} is a string in single quotes: {quoted}"));
        assert!(
            !text.contains(['\\', '\'']),
            "{name} holds no escape: {text}"
        );
        text
    }

    /// The pattern the reader's filter finds a kind of line by (`KINDS`).
    fn netchange_kind(kind: &str) -> &'static str {
        let start = format!("['{kind}', '^");
        include_str!("../../../../scripts/netchange-read.cjs")
            .lines()
            .find_map(|line| line.trim().strip_prefix(start.as_str()))
            .and_then(|rest| rest.strip_suffix("'],"))
            .unwrap_or_else(|| panic!("the reader has the kind {kind}"))
    }

    /// A field's value as the log uploader stores it (`FieldVisitor`,
    /// `crates/agent-core/src/logs_upload.rs`): a bool as a bool, a number as
    /// a number, and a `?` or `%` field as its text.
    #[derive(Debug)]
    enum Stored {
        Bool(bool),
        Number,
        Text(String),
    }

    /// One line as the uploader stores it: its message and its other fields.
    #[derive(Debug, Default)]
    struct StoredLine {
        msg: String,
        fields: Vec<(&'static str, Stored)>,
    }

    impl StoredLine {
        fn get(&self, name: &str) -> Option<&Stored> {
            self.fields.iter().find(|(n, _)| *n == name).map(|(_, v)| v)
        }

        fn text(&self, name: &str) -> &str {
            match self.get(name) {
                Some(Stored::Text(text)) => text,
                _ => "",
            }
        }

        fn flag(&self, name: &str) -> Option<bool> {
            match self.get(name) {
                Some(Stored::Bool(flag)) => Some(*flag),
                _ => None,
            }
        }

        /// The first `message` is the line's text, as the uploader keeps it.
        fn put(&mut self, field: &tracing::field::Field, value: Stored) {
            match value {
                Stored::Text(text) if field.name() == "message" && self.msg.is_empty() => {
                    self.msg = text;
                }
                value => self.fields.push((field.name(), value)),
            }
        }
    }

    impl tracing::field::Visit for StoredLine {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.put(field, Stored::Text(format!("{value:?}")));
        }
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.put(field, Stored::Text(value.to_string()));
        }
        fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
            self.put(field, Stored::Bool(value));
        }
        fn record_u64(&mut self, field: &tracing::field::Field, _: u64) {
            self.put(field, Stored::Number);
        }
        fn record_i64(&mut self, field: &tracing::field::Field, _: i64) {
            self.put(field, Stored::Number);
        }
    }

    /// The lines `netstate` writes at INFO while the scope [`Self::start`]
    /// returns lives, each as the uploader stores it. A `#[tokio::test]` runs
    /// the monitor on the test's own thread.
    #[derive(Clone, Default)]
    struct StoredLines(Arc<std::sync::Mutex<Vec<StoredLine>>>);

    impl StoredLines {
        /// The capture, through the one capture helper (#3403).
        fn start() -> (Self, roomler_log_capture::Scope) {
            use tracing_subscriber::layer::SubscriberExt;
            let lines = Self::default();
            let subscriber = tracing_subscriber::registry().with(lines.clone());
            (lines, roomler_log_capture::set_default(subscriber))
        }

        /// The lines written since the last take.
        fn take(&self) -> Vec<StoredLine> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for StoredLines {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let meta = event.metadata();
            if *meta.level() != tracing::Level::INFO
                || Some(meta.target()) != module_path!().strip_suffix("::tests")
            {
                return;
            }
            let mut line = StoredLine::default();
            event.record(&mut line);
            self.0.lock().unwrap().push(line);
        }
    }

    /// The host of FR-165 P0's pin at `step`: Ethernet, a split tunnel, the
    /// WSL switch and three containers' veths, with the far lookup and the
    /// route to the server by Ethernet, named alike on every OS. From 1 the
    /// switch and two veths are gone; from 2 the third veth too, and a LAN
    /// capture through the tunnel is up; from 3 the route to the server leaves
    /// by the tunnel.
    fn netchange_host(step: usize) -> NetSnapshot {
        let nics: &[Nic] = &[
            ("eth0", 2, &["192.0.2.10"], 1),
            ("tun0", 7, &["10.8.0.2"], 0),
            ("vEthernet (WSL)", 41, &["172.20.0.1"], 1),
            ("veth1a2b", 9, &[], 1),
            ("veth3c4d", 10, &[], 1),
            ("veth5e6f", 11, &[], 1),
        ];
        let by = |name: &str| {
            Some(DefaultRoute {
                ifref: name.to_string(),
                gateway: None,
            })
        };
        let mut s = host(nics, ("eth0", 2));
        s.default_v4 = by("eth0");
        s.uplink_v4 = by("eth0");
        s.server_routes
            .insert(server(), by(if step >= 3 { "tun0" } else { "eth0" }));
        if step >= 1 {
            for name in ["vEthernet (WSL)", "veth1a2b", "veth3c4d"] {
                s.ifaces.remove(name);
            }
        }
        if step >= 2 {
            s.ifaces.remove("veth5e6f");
            s.lan_captures.push(LanCapture {
                prefix: "192.0.2.0/24".into(),
                owner: "eth0".into(),
                via_ifref: "tun0".into(),
                via_name: Some("tun0".into()),
            });
        }
        s
    }

    /// FR-165 P0's read (`scripts/netchange-read.cjs`) finds netstate's two
    /// lines by the start of their messages and reads each by its fields'
    /// names, as the uploader stores them: a published Major by its
    /// severity's word, the flags as bools, and the summary under the one name
    /// `delta.summary`. It parses the summary's words: the counts, the
    /// capture's and the server's notes, the interfaces that lost an address
    /// (`lost=`, two by name and then how many more) and, after them, a
    /// demotion's suffix. It joins a probe to the line whose summary is the
    /// probe's `change`, the summary of the delta published after that line.
    /// Here three interfaces off the control path end, then one more with a
    /// LAN capture, damped by the first, then the route to the server alone
    /// moves. A word changed here alone would leave that read setting races
    /// against no Major, or naming the wrong kinds of interface.
    #[tokio::test]
    async fn the_netchange_reader_reads_the_netstate_lines() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static STEP: AtomicUsize = AtomicUsize::new(0);
        fn before() -> NetSnapshot {
            netchange_host(0)
        }
        fn sampled() -> NetSnapshot {
            netchange_host(STEP.load(Ordering::SeqCst))
        }
        let (stored, _lines) = StoredLines::start();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (raw_tx, raw_rx) = mpsc::unbounded_channel();
        let (snap_tx, _snap_rx) = watch::channel(Arc::new(before()));
        let (delta_tx, mut deltas) = broadcast::channel(16);
        let monitor = tokio::spawn(run_monitor_until(
            raw_rx,
            snap_tx,
            delta_tx,
            Arc::new(before()),
            sampled,
            ServerRoutes::new,
            path_cooldown_on,
            stop_rx,
            own_stamps(),
        ));
        let (nc, route) = (netchange_text("NC_MSG"), netchange_text("ROUTE_MSG"));
        let summary_field = netchange_text("SUMMARY_FIELD");
        let major = netchange_text("MAJOR");
        let read: Vec<&str> = netchange_named("NC_FIELDS")
            .trim_matches(['[', ']'])
            .split(", ")
            .map(|field| field.trim_matches('\''))
            .collect();
        // Each step's burst, the line the reader finds it by, the summary the
        // reader holds for it, and whether it is a published Major.
        let steps = [
            (RawSignal::Iface, nc, "SUMMARY_LOST", true),
            (RawSignal::Iface, nc, "SUMMARY_DEMOTED", false),
            (RawSignal::Route, route, "SUMMARY_ROUTE", false),
        ];
        let mut wrong: Vec<String> = Vec::new();
        for (n, (signal, msg, held, published)) in steps.into_iter().enumerate() {
            let step = n + 1;
            STEP.store(step, Ordering::SeqCst);
            raw_tx.send((signal, String::new())).unwrap();
            let d = tokio::time::timeout(Duration::from_secs(10), deltas.recv())
                .await
                .unwrap_or_else(|_| panic!("step {step} is published within 10 s"))
                .expect("a delta");
            let lines = stored.take();
            let [line] = lines.as_slice() else {
                wrong.push(format!(
                    "step {step}: {} lines, wanted one: {lines:#?}",
                    lines.len()
                ));
                continue;
            };
            if line.msg != msg {
                wrong.push(format!(
                    "step {step}: the line says {:?}, the reader finds {msg:?}",
                    line.msg
                ));
            }
            // Every field the reader reads, as it reads it.
            for name in read.iter().copied().chain([summary_field]) {
                let as_read = match (name, line.get(name)) {
                    (_, None) => false,
                    ("severity", Some(Stored::Text(severity))) => (severity == major) == published,
                    ("control_path" | "real_move" | "server_route", Some(Stored::Bool(_))) => true,
                    ("absorbed", Some(Stored::Number)) => true,
                    (field, Some(Stored::Text(_))) => field == summary_field,
                    _ => false,
                };
                if !as_read {
                    wrong.push(format!(
                        "step {step}: {name} is not on the line as the reader reads it: {line:?}"
                    ));
                }
            }
            // The summary, word for word as the reader holds it.
            let summary = line.text(summary_field);
            let holds = netchange_text(held);
            if summary != holds {
                wrong.push(format!(
                    "step {step}: the line's summary is {summary:?}; {held} is {holds:?}"
                ));
            }
            // The delta published is the one the line names.
            if d.summary != summary
                || format!("{:?}", d.severity) != line.text("severity")
                || line.flag("control_path") != Some(d.control_path_moved)
                || line.flag("server_route") != Some(d.server_route_moved)
            {
                wrong.push(format!(
                    "step {step}: the line is not the published delta's: {line:?} {d:?}"
                ));
            }
        }
        stop_tx.send_replace(true);
        drop(raw_tx);
        let _ = tokio::time::timeout(Duration::from_secs(5), monitor).await;
        // The server's filter finds each line by its own start, and not the other.
        let (by_nc, by_route) = (netchange_kind("nc"), netchange_kind("route"));
        if !(nc.starts_with(by_nc) && route.starts_with(by_route))
            || nc.starts_with(by_route)
            || route.starts_with(by_nc)
        {
            wrong.push(format!(
                "the kinds {by_nc:?} and {by_route:?} do not find {nc:?} and {route:?} apart"
            ));
        }
        // A demotion's suffix, as the reader's `DEMOTED` says it, ends the
        // summary, after `lost=`.
        let damped = netchange_text("SUMMARY_DEMOTED");
        let suffix = format!(" {}", netchange_text("DEMOTED"));
        if !damped
            .strip_suffix(suffix.as_str())
            .is_some_and(|rest| rest.contains(" lost="))
        {
            wrong.push(format!(
                "{damped:?} does not end with lost= and then {suffix:?}"
            ));
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
