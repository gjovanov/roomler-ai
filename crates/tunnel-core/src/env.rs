// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
// RETIRED-NAME-ANCHOR-BEGIN
// This whole module IS the env-prefix fallback chain. Every occurrence of a
// retired name in it is a prefix the chain reads or still looks for
// (`ROOMLER_NODE_` read, `ROOMLER_AGENT_` looked for since FR-46 P2b), its docs,
// or a test that sets one to prove the field keeps working.
// INVARIANT: if you add a retired name here that is NOT part of that chain, that
// is a bug, not a new exemption. docs/fr/FR-21
//! Roomler node env-var reads with legacy-prefix fallback.
//!
//! The daemon was renamed `roomler-agent` → `roomlerd`, and operators set its
//! tuning vars by name: in a Windows service's Environment block, or in a
//! systemd drop-in that no package upgrade rewrites. Silently dropping a
//! spelling they use is the MajorUpgrade-drops-env-vars class of bug that
//! already bit the fleet: the daemon starts fine and ignores what it was told.
//! So every node env read goes through [`node_env`] with a bare SUFFIX, and a
//! prefix changes here, never at a call site. It reads [`PREFIXES`] in order,
//! `ROOMLERD_<SUFFIX>` (FR-21 P3, decision D1) and then the interim
//! `ROOMLER_NODE_<SUFFIX>`. The order is the contract: the current spelling
//! wins where both are set, a read through a later one is recorded and warned
//! about ([`legacy_env_uses`]), and [`node_env_os`] keeps the same order.
//!
//! FR-46 P2b (#1109) retired the original `ROOMLER_AGENT_`: ignored, but never
//! silently. It is in [`RETIRED_PREFIXES`], SEARCHED and never read, and a host
//! setting `ROOMLER_AGENT_*` is told at startup and on `roomler status`.
//!
//! S2 adds a THIRD source: config-backed fallbacks. The daemon registers the
//! operator-grade knobs from its `config.toml` once at startup
//! ([`register_config_fallbacks`]); precedence is env (either prefix) >
//! config > built-in default. Debug/media dials stay env-only.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::OnceLock;

/// S2 — config-backed fallback values (suffix → env-equivalent string),
/// registered once by the daemon right after its config loads and BEFORE any
/// runtime that reads these knobs spawns. Consulted by [`node_env`] AFTER
/// both env prefixes, so an operator env var always overrides config, and
/// config overrides the built-in default. One daemon per process makes the
/// process-global honest; re-registration is a no-op (`OnceLock`). Values use
/// the same strings the env parsers accept (`"1"`/`"0"` for the bool knobs).
static CONFIG_FALLBACKS: OnceLock<HashMap<String, String>> = OnceLock::new();

/// Register the config-backed fallback map. Call once, before spawning the
/// overlay/tunnel runtimes; later calls are ignored.
pub fn register_config_fallbacks(map: HashMap<String, String>) {
    let _ = CONFIG_FALLBACKS.set(map);
}

fn config_fallback(suffix: &str) -> Option<String> {
    CONFIG_FALLBACKS.get().and_then(|m| m.get(suffix).cloned())
}

/// The registered config fallbacks as REAL env-var pairs for a child process.
///
/// The registry is process-local, so a child this daemon spawns — the caps
/// probe (`roomlerd caps-probe`, rc.433) — inherits the environment but NOT
/// the registry, and every `node_env` read inside it falls straight to the
/// built-in default. Field 2026-08-29 (FR-19 P4c): `relay_server_enabled =
/// true` in `config.toml` started the relay server in-process, while the
/// hello's capability list — computed in the probe child — never carried
/// `relay-server`, so the server could only ever answer `no_relay`.
///
/// Each pair is resolved through [`node_env`], i.e. with the full precedence
/// (an operator env var still wins over config), and spelled with the
/// current prefix so the child reads it on the first arm of the chain.
pub fn config_fallbacks_for_child() -> Vec<(String, String)> {
    let Some(map) = CONFIG_FALLBACKS.get() else {
        return Vec::new();
    };
    map.keys()
        .filter_map(|suffix| node_env(suffix).map(|v| (format!("ROOMLERD_{suffix}"), v)))
        .collect()
}

/// Test-only helpers for the env chain. Compiled unconditionally because the
/// tests that need them live in OTHER crates — `roomlerd`'s lib AND its bin —
/// and `#[cfg(test)]` does not cross a crate boundary.
///
/// Why this exists rather than each test hand-rolling `remove_var`: [`node_env`]
/// reads two spellings and [`retired_env_present`] a third, so clearing one and
/// asserting a default is not hermetic. That was not hypothetical — it was true
/// of every env test in the agent (14 suffixes across 8 files), both ways: some
/// cleared only the retired name and so proved nothing about the current one,
/// others cleared only the current name and would have read a stale alias.
#[doc(hidden)]
pub mod test_env {
    use super::{PREFIXES, RETIRED_PREFIXES};

    /// Remove EVERY spelling of `suffix` from the environment.
    ///
    /// # Safety
    /// `remove_var` is unsafe in Rust 2024: a concurrent read in another thread
    /// races it. Callers must serialise tests touching the same suffix.
    pub unsafe fn clear(suffix: &str) {
        for p in PREFIXES.iter().chain(RETIRED_PREFIXES.iter()) {
            unsafe { std::env::remove_var(format!("{p}{suffix}")) };
        }
    }

    /// Set `suffix` under `prefix` ONLY, clearing the other spellings first, so
    /// the value under test is the only one the chain can see.
    ///
    /// # Safety
    /// See [`clear`].
    pub unsafe fn set_as(prefix: &str, suffix: &str, value: impl AsRef<str>) {
        assert!(
            PREFIXES.contains(&prefix),
            "{prefix} is not one of the node_env prefixes"
        );
        unsafe { clear(suffix) };
        unsafe { std::env::set_var(format!("{prefix}{suffix}"), value.as_ref()) };
    }

    /// Set `suffix` under the CURRENT prefix, clearing the others.
    ///
    /// # Safety
    /// See [`clear`].
    pub unsafe fn set(suffix: &str, value: impl AsRef<str>) {
        unsafe { set_as(PREFIXES[0], suffix, value) };
    }

    /// Snapshots every spelling of `suffix` and restores them on drop, so a
    /// test cannot leak env state into whatever runs next — including when it
    /// fails, which a hand-written restore at the end of the body never covers.
    pub struct Saved {
        suffix: String,
        prior: Vec<(String, Option<String>)>,
    }

    impl Saved {
        /// Snapshot, then clear — the hermetic starting point.
        pub fn cleared(suffix: &str) -> Self {
            let prior = PREFIXES
                .iter()
                .map(|p| {
                    let name = format!("{p}{suffix}");
                    let v = std::env::var(&name).ok();
                    (name, v)
                })
                .collect();
            unsafe { clear(suffix) };
            Self {
                suffix: suffix.to_string(),
                prior,
            }
        }

        /// The suffix this guard restores.
        pub fn suffix(&self) -> &str {
            &self.suffix
        }
    }

    impl Drop for Saved {
        fn drop(&mut self) {
            for (name, v) in &self.prior {
                match v {
                    Some(v) => unsafe { std::env::set_var(name, v) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
        }
    }
}

/// The env-var prefixes [`node_env`] READS, most current first.
///
/// One list, because three things must agree about it: both readers below and
/// every test that clears a variable. A test that clears one spelling and
/// asserts a default is not hermetic — an inherited value under another
/// spelling silently decides the assertion — so `test_env` clears from this
/// list AND from [`RETIRED_PREFIXES`].
pub const PREFIXES: [&str; 2] = ["ROOMLERD_", "ROOMLER_NODE_"];

/// Prefixes that are no longer READ, but are still LOOKED FOR.
///
/// FR-46 P2b removed `ROOMLER_AGENT_` from the read chain. Dropping it outright
/// would have made a host that still sets one start fine and silently ignore
/// what it was told — the exact failure this program spent two sweeps proving
/// is real (three cluster nodes in operator-authored systemd drop-ins, and a
/// Windows host with two values machine-wide in the registry, none of it in any
/// runbook).
///
/// So the prefix is retired from the chain and kept in the SEARCH: every host
/// that sets one is told, loudly, at startup and on `roomler status`, naming
/// the current spelling to use. A dormant device that wakes up months from now
/// announces itself instead of quietly losing a setting.
///
/// ⚠️ This is not a compatibility arm and must never grow into one. Nothing
/// here is ever returned to a caller.
pub const RETIRED_PREFIXES: [&str; 1] = ["ROOMLER_AGENT_"];

/// Full names of retired-prefix variables PRESENT in this process's
/// environment, sorted. Ignored by every reader — reported so that being
/// ignored is visible rather than silent.
///
/// ⚠️ Distinct from [`legacy_env_uses`], and the two must not be folded
/// together: that one is "a non-current prefix was READ", this one is "a
/// retired prefix EXISTS and was not". They lead to different actions —
/// rename the variable, versus nothing at all.
pub fn retired_env_present() -> Vec<String> {
    let mut out: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| RETIRED_PREFIXES.iter().any(|p| k.starts_with(p)))
        .collect();
    out.sort();
    out
}

/// Warn once per retired variable found in the environment.
///
/// Called at daemon startup. The message names the CURRENT spelling, because
/// "this is ignored" without "set that instead" leaves the operator to work out
/// the mapping from a prefix they cannot see.
pub fn warn_on_retired_env() {
    for name in retired_env_present() {
        let current = RETIRED_PREFIXES
            .iter()
            .find(|p| name.starts_with(*p))
            .map(|p| format!("{}{}", PREFIXES[0], &name[p.len()..]))
            .unwrap_or_else(|| name.clone());
        tracing::warn!(
            var = %name,
            current = %current,
            "env: a RETIRED variable name is set and is NOT read — rename it to the current one"
        );
    }
}

// RETIRED-NAME-ANCHOR(4): arm 2 is the reason a rename here costs nothing in
// the field. Arm 3, the original `ROOMLER_AGENT_*`, went in FR-46 P2b, loudly:
// mars, jupiter and zeus each carried four such entries in an
// operator-authored `/etc/systemd/system/roomlerd.service.d/` drop-in, which a
// package upgrade never rewrites. A host that still sets one is told, because
// a dropped arm otherwise un-configures it with no sign: the daemon starts fine.
/// Read a Roomler node env var by suffix. Precedence, highest first:
///
///   1. `ROOMLERD_<suffix>`      — the current spelling (FR-21 P3, decision D1)
///   2. `ROOMLER_NODE_<suffix>`  — the previous "new" spelling, still honoured
///   3. a registered config-backed fallback (S2)
///
/// Arms 1 and 2 are [`PREFIXES`], in its order. The original
/// `ROOMLER_AGENT_<suffix>` is never read (FR-46 P2b): the chain ends above
/// it, and [`retired_env_present`] only reports it. Returns `None` if none is
/// set (or the env value isn't valid Unicode).
///
/// Every knob in the daemon reads through here and passes a SUFFIX, never a
/// full name, so adding a preferred prefix is one arm in this chain rather than
/// an edit at every call site. See docs/fr/FR-21 and docs/fr/FR-46.
pub fn node_env(suffix: &str) -> Option<String> {
    PREFIXES
        .iter()
        .find_map(|p| {
            let v = std::env::var(format!("{p}{suffix}")).ok()?;
            note_legacy_use(p, suffix);
            Some(v)
        })
        .or_else(|| config_fallback(suffix))
}

/// Parse a boolean gate the way every overlay kill-switch does. With
/// `default = true` (default-ON keys) anything except `0`/`false`/`no`/`off`
/// keeps the gate on; with `default = false` (opt-in keys) only
/// `1`/`true`/`yes`/`on` turns it on. Reads via [`node_env`] (both prefixes +
/// config fallback). Extracted in rc.279 — the fourth hand-rolled copy of
/// this parser was about to land; new gates use this, existing gates keep
/// their in-place parsers until touched.
pub fn flag(suffix: &str, default: bool) -> bool {
    flag_value(node_env(suffix).as_deref(), default)
}

/// [`flag`]'s test of a value already read, for a knob read from somewhere
/// other than this process's environment (#3814: a Windows service's
/// `Environment` value, which a worker the service starts as the person does
/// not inherit). `None` is `default`.
pub fn flag_value(value: Option<&str>, default: bool) -> bool {
    match value {
        Some(v) => {
            let t = v.trim();
            if default {
                !(t.eq_ignore_ascii_case("0")
                    || t.eq_ignore_ascii_case("false")
                    || t.eq_ignore_ascii_case("no")
                    || t.eq_ignore_ascii_case("off"))
            } else {
                t.eq_ignore_ascii_case("1")
                    || t.eq_ignore_ascii_case("true")
                    || t.eq_ignore_ascii_case("yes")
                    || t.eq_ignore_ascii_case("on")
            }
        }
        None => default,
    }
}

/// FR-156 P2b's switch, by suffix: on (the default), an operator's push waits
/// for live work until its deadline and waits out a wedge, the periodic cap
/// never forces over a wedge, and the daemon advertises `update-wait`.
/// `ROOMLERD_UPDATE_DEADLINE=0` installs a push at once and lets the cap force
/// over a move, as before. roomlerd's `updater::push_waits` reads it.
pub const UPDATE_DEADLINE: &str = "UPDATE_DEADLINE";

/// FR-156 D6's switch, by suffix: on (the default), the update gate waits out a
/// move of the control path only (`netstate::last_control_path_move_within`);
/// `ROOMLERD_UPDATE_CONTROL_PATH_MOVE=0` waits out any material Major, as
/// before. roomlerd's `updater::net_transition_recent` reads it.
pub const UPDATE_CONTROL_PATH_MOVE: &str = "UPDATE_CONTROL_PATH_MOVE";

/// FR-156 P2b1b's switch, by suffix: on (the default), netstate keeps the
/// address each control socket reached and looks up the route toward it at
/// each sample, and a move of that route is a move of the control path
/// (`netstate::note_control_peer`). `ROOMLERD_UPDATE_SERVER_ROUTE=0` keeps no
/// address and looks up no such route: the control path is then D6's, the far
/// lookup and the uplink beneath an exit.
pub const UPDATE_SERVER_ROUTE: &str = "UPDATE_SERVER_ROUTE";

/// FR-165 P1's switch, by suffix: on (the default), netstate's flap cooldown
/// spends the window a real move needs only on a Major that moved the control
/// path and is not only our own exit's capture, so a container's, a pod's or
/// a WSL adapter's end no longer demotes a full-tunnel VPN's connect after it
/// (`netstate::spends_real_window`). `ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN=0`
/// spends it on every Major but our own exit's capture, as before.
pub const OVERLAY_NETMON_PATH_COOLDOWN: &str = "OVERLAY_NETMON_PATH_COOLDOWN";

/// The device switches, by suffix: FR-156 P1's [`crate::liveness::SWITCH`]
/// (`LIVE_WORK_PROOF`), D6's [`UPDATE_CONTROL_PATH_MOVE`], P2b1b's
/// [`UPDATE_SERVER_ROUTE`], P2b's [`UPDATE_DEADLINE`] and FR-165 P1's (D5)
/// [`OVERLAY_NETMON_PATH_COOLDOWN`]. Each is a default-ON kill switch, read with
/// [`flag`]`(suffix, true)` and turned off by `ROOMLERD_<suffix>=0`.
///
/// Each process reads them from its own environment, and on Windows the worker
/// a service starts as the person runs in the person's environment, which holds
/// none of the service's. So the service hands each one it reads on to that
/// worker ([`worker_switches`]), and the two read the same. A Mac's root daemon
/// does the same for the worker it supervises, which `sudo`'s `env_reset`
/// leaves with none of the root's (FR-156 P1d, roomlerd's `worker_env_args`).
pub const LIVE_WORK_SWITCHES: &[&str] = &[
    crate::liveness::SWITCH,
    UPDATE_CONTROL_PATH_MOVE,
    UPDATE_SERVER_ROUTE,
    UPDATE_DEADLINE,
    OVERLAY_NETMON_PATH_COOLDOWN,
];

/// FR-156 P1c — the [`LIVE_WORK_SWITCHES`] this process reads a value for, as
/// the variables a child it starts needs to read them the same way: each under
/// the current spelling, `ROOMLERD_<suffix>`, with `1` or `0` for what [`flag`]
/// makes of the value. `read` answers for a suffix as [`node_env`] does, and the
/// Windows service passes `node_env` itself, the read [`flag`] makes: what is
/// handed on is what the service acts on, from whichever spelling it was set
/// under, or from a config fallback should the service ever register one.
///
/// A switch read nowhere is left out, so a host that sets none hands on nothing
/// and starts its child as before. The current spelling is the first arm of the
/// child's own chain, so a value the child already has under an older spelling
/// cannot outrank it.
pub fn worker_switches(read: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    LIVE_WORK_SWITCHES
        .iter()
        .filter_map(|suffix| {
            let on = flag_value(Some(&read(suffix)?), true);
            let handed = if on { "1" } else { "0" };
            Some((format!("{}{suffix}", PREFIXES[0]), handed.to_string()))
        })
        .collect()
}

/// FR-156 P1c — start the worker this process hands its [`worker_switches`]
/// to: `handing_on` starts it with `handed` laid over its own environment, and
/// `as_before` starts it the way it was always started. With nothing handed,
/// every host that sets none of the switches, it is `as_before` and nothing
/// else is tried.
///
/// A start that hands the switches on and fails does not end the attempt. The
/// worker is started `as_before` at once, after one WARN, because it must
/// start: a Windows service's worker is the host's remote desktop, overlay and
/// SSH, and a supervisor that backed off and tried the failing start again
/// would keep the operator off the box for as long as it failed, which is far
/// worse than the case the hand-on closes. The WARN names the error, what the
/// worker then reads, and the way out. When both starts fail, the error is
/// `as_before`'s, the one the supervisor backed off on before P1c.
pub fn start_handing_on<P>(
    handed: &[(std::ffi::OsString, std::ffi::OsString)],
    handing_on: impl FnOnce() -> anyhow::Result<P>,
    as_before: impl FnOnce() -> anyhow::Result<P>,
) -> anyhow::Result<P> {
    if handed.is_empty() {
        return as_before();
    }
    let e = match handing_on() {
        Ok(started) => return Ok(started),
        Err(e) => e,
    };
    let switches: Vec<String> = handed
        .iter()
        .map(|(name, value)| format!("{}={}", name.to_string_lossy(), value.to_string_lossy()))
        .collect();
    tracing::warn!(
        error = %format!("{e:#}"),
        switches = %switches.join(" "),
        "FR-156 P1c: the worker could not be started with these switches handed on, so it is \
         started as before, without them, and reads its own environment's instead. Where this \
         service reads UPDATE_DEADLINE off and the worker reads it on, a pushed update still \
         waits for live work, and at the cap the worker's update gate still waits out a network \
         move. Where this \
         service reads LIVE_WORK_PROOF off and the worker reads it on, this service's SSH server \
         on port 2223 sends no keepalives while the worker counts a connection only while its \
         client is heard, so an update can cut a quiet SYSTEM session. Where it reads \
         UPDATE_CONTROL_PATH_MOVE off and the worker reads it on, the worker's update gate waits \
         out a move of the control path only, not every network move. Where it reads \
         UPDATE_SERVER_ROUTE off and the worker reads it on, the worker's update gate also waits \
         out a move of the route to the server. To make the two agree, set the switch in the \
         machine environment too, or unset it in the service."
    );
    as_before()
}

/// OsString twin of [`node_env`] for reads that must tolerate non-Unicode
/// values (`std::env::var_os` semantics). Same precedence, and it MUST stay the
/// same: two readers of one knob that disagree about which prefix wins is a
/// bug nobody would think to look for.
///
// RETIRED-NAME-ANCHOR(5): the legacy arm, as in [`node_env`]. See docs/fr/FR-21.
pub fn node_env_os(suffix: &str) -> Option<std::ffi::OsString> {
    PREFIXES
        .iter()
        .find_map(|p| {
            let v = std::env::var_os(format!("{p}{suffix}"))?;
            note_legacy_use(p, suffix);
            Some(v)
        })
        .or_else(|| config_fallback(suffix).map(std::ffi::OsString::from))
}

/// Warn ONCE per (prefix, suffix) per process when a value was resolved through
/// a retired spelling.
///
/// Why it is worth the code: the aliases are a compatibility promise, and
/// nothing currently says which hosts still rely on them. Without this, the
/// only way to know whether a spelling is safe to drop is to grep the fleet's
/// unit files by hand — so the aliases would be kept forever out of caution.
/// A host that logs nothing here is a host the alias could be removed from.
///
/// The hot path is unaffected: `relay_max_bps` and friends re-read per frame,
/// and a hit on the CURRENT prefix returns before any lock is taken. Only a
/// legacy hit — rare, and only on hosts that still set one — reaches the set.
fn note_legacy_use(prefix: &str, suffix: &str) {
    if legacy_use_is_new(prefix, suffix) {
        tracing::warn!(
            var = %format!("{prefix}{suffix}"),
            current = %format!("{}{}", PREFIXES[0], suffix),
            "env: value read through a RETIRED variable name; set the current one instead"
        );
    }
}

/// Every retired-prefix variable this process has actually READ, deduped.
///
/// Hoisted out of [`legacy_use_is_new`] by FR-46 (#1051) so the set can be
/// READ, not only warned about. The warning alone was write-only: it fires once
/// near startup, so a `roomler logs` tail on a long-running daemon cannot find
/// it, and answering "does any host still depend on a retired name?" meant
/// sweeping env vars and registries by hand — which under-reported twice.
static LEGACY_SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn legacy_seen() -> &'static Mutex<HashSet<String>> {
    LEGACY_SEEN.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Full names (`PREFIX` + `SUFFIX`) this process has read through a RETIRED
/// prefix, sorted. Surfaced on `NodeStatus` so the question can be asked of a
/// running daemon instead of guessed at from the outside.
///
/// ⚠️ **Empty means "nothing retired has been read YET", not "this host sets
/// none."** Knobs are read lazily — some only on a code path that has not run —
/// so an empty list is weak evidence of absence and strong evidence of
/// presence. It is the same asymmetry as `ssh_activity`: the positive is
/// authoritative, the negative is not.
pub fn legacy_env_uses() -> Vec<String> {
    let Ok(set) = legacy_seen().lock() else {
        return Vec::new();
    };
    let mut out: Vec<String> = set.iter().cloned().collect();
    out.sort();
    out
}

/// Record `(prefix, suffix)` and report whether it had NOT been seen before.
///
/// Split out so the once-per-variable rule is testable without capturing
/// tracing output — that would test the subscriber, not this decision.
fn legacy_use_is_new(prefix: &str, suffix: &str) -> bool {
    if prefix == PREFIXES[0] {
        // The current spelling is not a legacy use, and returning here keeps
        // the hot path lock-free: `relay_max_bps` and friends re-read per frame.
        return false;
    }
    let Ok(mut set) = legacy_seen().lock() else {
        // A poisoned set must never take the daemon down over a warning, and
        // must not spam either: treat it as already-seen.
        return false;
    };
    set.insert(format!("{prefix}{suffix}"))
}

#[cfg(test)]
mod tests {
    /// The one registration this test binary makes. The registry is a
    /// process-wide `OnceLock`, so two tests that each register their own map
    /// are mutually exclusive by construction — whichever runs first wins and
    /// the other's expectation is dead. Every test that needs the registry
    /// calls THIS, so the winner is irrelevant: the map is the same superset
    /// whoever installs it.
    fn register_test_registry() {
        let mut m = HashMap::new();
        m.insert(S_CFG.to_string(), "from-config".to_string());
        m.insert("CAPSFIX_TEST_ONLY".to_string(), "1".to_string());
        register_config_fallbacks(m);
    }

    /// The registry never reaches a child process by itself; the export must
    /// carry every registered suffix that resolves, spelled with the current
    /// prefix so the child reads it on the first arm of the precedence chain,
    /// and nothing that is not registered. Values are asserted only for the
    /// suffix no other test touches — `S_CFG` is toggled through env by a
    /// concurrently running test, so its value is deliberately not compared.
    #[test]
    fn config_fallbacks_are_exported_to_children_as_prefixed_env_pairs() {
        register_test_registry();
        let registry = CONFIG_FALLBACKS.get().expect("registered above");
        let pairs = config_fallbacks_for_child();
        assert!(
            pairs.contains(&("ROOMLERD_CAPSFIX_TEST_ONLY".to_string(), "1".to_string())),
            "{pairs:?}"
        );
        for (k, _) in &pairs {
            let suffix = k
                .strip_prefix("ROOMLERD_")
                .unwrap_or_else(|| panic!("exported name lacks the current prefix: {k}"));
            assert!(registry.contains_key(suffix), "unregistered export: {k}");
        }
    }

    // ── FR-21 P3 (D1): ROOMLERD_* wins, and NOTHING in the field stops working ──

    const S3: &str = "UNIFY_TEST_P3_PRECEDENCE";

    fn dk() -> String {
        format!("ROOMLERD_{S3}")
    }
    fn nk3() -> String {
        format!("ROOMLER_NODE_{S3}")
    }
    fn ak3() -> String {
        format!("ROOMLER_AGENT_{S3}")
    }

    #[test]
    fn roomlerd_prefix_wins_and_the_retired_spelling_is_ignored_but_reported() {
        // SAFETY (edition 2024): suffix is unique to this test, no concurrency.
        unsafe {
            std::env::remove_var(dk());
            std::env::remove_var(nk3());
            std::env::remove_var(ak3());
        }
        assert_eq!(node_env(S3), None, "none set -> None");

        // FR-46 P2b: the ORIGINAL spelling is no longer read. It used to be —
        // this test asserted the opposite until every host that set one had
        // been migrated, which took two sweeps to establish (systemd drop-ins
        // on three cluster nodes, and two values machine-wide in a Windows
        // registry that no unit-file search would ever have found).
        unsafe { std::env::set_var(ak3(), "from-agent") };
        assert_eq!(
            node_env(S3),
            None,
            "the retired prefix must NOT be read any more"
        );

        // ...but it must not vanish silently either. Being ignored is only safe
        // because it is REPORTED: a host that still sets one says so instead of
        // quietly losing the setting.
        assert!(
            super::retired_env_present().contains(&ak3()),
            "a retired variable that is set must be reported as present"
        );

        // The interim spelling is still read.
        unsafe { std::env::set_var(nk3(), "from-node") };
        assert_eq!(node_env(S3).as_deref(), Some("from-node"));

        // And the current spelling outranks it.
        unsafe { std::env::set_var(dk(), "from-roomlerd") };
        assert_eq!(node_env(S3).as_deref(), Some("from-roomlerd"));

        // Removing the winner falls back one step — and then to None, NOT to
        // the retired spelling, which is still set at this point.
        unsafe { std::env::remove_var(dk()) };
        assert_eq!(node_env(S3).as_deref(), Some("from-node"));
        unsafe { std::env::remove_var(nk3()) };
        assert_eq!(
            node_env(S3),
            None,
            "the chain must end above the retired prefix, not fall into it"
        );

        unsafe { std::env::remove_var(ak3()) };
        assert_eq!(node_env(S3), None);
        assert!(
            !super::retired_env_present().contains(&ak3()),
            "an unset retired variable must not be reported"
        );
    }

    #[test]
    fn the_os_twin_agrees_with_node_env_on_precedence() {
        // Two readers of one knob that disagree about which prefix wins is a
        // bug nobody would think to look for, so it is asserted rather than
        // assumed.
        const S4: &str = "UNIFY_TEST_P3_OS_TWIN";
        unsafe {
            std::env::set_var(format!("ROOMLER_AGENT_{S4}"), "agent");
            std::env::set_var(format!("ROOMLER_NODE_{S4}"), "node");
            std::env::set_var(format!("ROOMLERD_{S4}"), "roomlerd");
        }
        assert_eq!(node_env(S4).as_deref(), Some("roomlerd"));
        assert_eq!(
            node_env_os(S4).as_deref(),
            Some(std::ffi::OsStr::new("roomlerd"))
        );
        unsafe {
            std::env::remove_var(format!("ROOMLERD_{S4}"));
        }
        assert_eq!(node_env(S4).as_deref(), Some("node"));
        assert_eq!(
            node_env_os(S4).as_deref(),
            Some(std::ffi::OsStr::new("node"))
        );
        unsafe {
            std::env::remove_var(format!("ROOMLER_NODE_{S4}"));
            std::env::remove_var(format!("ROOMLER_AGENT_{S4}"));
        }
    }

    use super::*;

    // A unique suffix no other code/test touches, so setting these process-wide
    // env vars can't race a parallel test. All mutations happen inside the one
    // test with no `.await` between them.
    const S: &str = "UNIFY_TEST_DUALREAD";

    fn nk() -> String {
        format!("ROOMLER_NODE_{S}")
    }
    fn dks() -> String {
        format!("ROOMLERD_{S}")
    }

    // Unique suffix for the S2 config-fallback test (no other code touches it).
    const S_CFG: &str = "UNIFY_TEST_CFGFALLBACK";

    #[test]
    fn config_fallback_loses_to_env_and_beats_unset() {
        // Register once for the whole process — includes a suffix no env var
        // will ever set, plus the one this test also sets via env.
        register_test_registry();

        // No env set → the registered fallback answers.
        assert_eq!(node_env(S_CFG).as_deref(), Some("from-config"));
        assert_eq!(
            node_env_os(S_CFG).as_deref(),
            Some(std::ffi::OsStr::new("from-config"))
        );

        // Env (the older prefix) beats the registered fallback.
        // SAFETY (edition 2024): unique suffix, no concurrent access.
        unsafe { std::env::set_var(format!("ROOMLER_NODE_{S_CFG}"), "from-env") };
        assert_eq!(node_env(S_CFG).as_deref(), Some("from-env"));
        unsafe { std::env::remove_var(format!("ROOMLER_NODE_{S_CFG}")) };
        assert_eq!(node_env(S_CFG).as_deref(), Some("from-config"));

        // A suffix in neither env nor the map stays None.
        assert_eq!(node_env("UNIFY_TEST_CFGFALLBACK_UNSET"), None);
    }

    #[test]
    fn prefers_roomlerd_then_falls_back_to_node_then_none() {
        // FR-46 P2b: the chain is two prefixes now, so the dual-read this
        // asserts is ROOMLERD_ over ROOMLER_NODE_. The retired third arm has
        // its own test, which checks it is IGNORED and REPORTED.
        //
        // SAFETY (edition 2024): set/remove_var are `unsafe`; safe here because
        // the suffix is unique to this test and there is no concurrent access.
        unsafe {
            std::env::remove_var(nk());
            std::env::remove_var(dks());
        }
        assert_eq!(node_env(S), None, "unset → None");

        unsafe { std::env::set_var(nk(), "legacy") };
        assert_eq!(
            node_env(S).as_deref(),
            Some("legacy"),
            "ROOMLER_NODE_* is still honoured"
        );

        unsafe { std::env::set_var(dks(), "new") };
        assert_eq!(
            node_env(S).as_deref(),
            Some("new"),
            "ROOMLERD_* wins when both are set"
        );

        unsafe { std::env::remove_var(dks()) };
        assert_eq!(
            node_env(S).as_deref(),
            Some("legacy"),
            "falls back to the older spelling after the new var is removed"
        );

        unsafe {
            std::env::remove_var(nk());
            std::env::remove_var(dks());
        }
    }

    #[test]
    fn flag_parses_default_on_and_opt_in() {
        // Unique suffixes; all mutations inside this one test (no races).
        const ON: &str = "UNIFY_TEST_FLAG_DEFAULT_ON";
        const OPT: &str = "UNIFY_TEST_FLAG_OPT_IN";

        // default-ON: unset → true; only an explicit falsy turns it off.
        assert!(flag(ON, true));
        // SAFETY (edition 2024): unique suffix, no concurrent access.
        unsafe { std::env::set_var(format!("ROOMLER_NODE_{ON}"), "off") };
        assert!(!flag(ON, true));
        unsafe { std::env::set_var(format!("ROOMLER_NODE_{ON}"), "weird") };
        assert!(
            flag(ON, true),
            "unrecognised value keeps a default-ON gate on"
        );
        unsafe { std::env::remove_var(format!("ROOMLER_NODE_{ON}")) };

        // opt-in: unset → false; only an explicit truthy turns it on (the
        // the older ROOMLER_NODE_ prefix must work too).
        assert!(!flag(OPT, false));
        unsafe { std::env::set_var(format!("ROOMLER_NODE_{OPT}"), "YES") };
        assert!(flag(OPT, false));
        unsafe { std::env::set_var(format!("ROOMLER_NODE_{OPT}"), "weird") };
        assert!(
            !flag(OPT, false),
            "unrecognised value keeps an opt-in gate off"
        );
        unsafe { std::env::remove_var(format!("ROOMLER_NODE_{OPT}")) };
    }

    // A distinct unique suffix so this test can't race the String-variant one.
    const S_OS: &str = "UNIFY_TEST_DUALREAD_OS";

    fn nk_os() -> String {
        format!("ROOMLER_NODE_{S_OS}")
    }
    fn dks_os() -> String {
        format!("ROOMLERD_{S_OS}")
    }

    #[test]
    fn os_prefers_roomlerd_then_falls_back_to_node_then_none() {
        // The OsString twin of the string reader, on the two prefixes the chain
        // still has after FR-46 P2b. Kept in lockstep deliberately: two readers
        // of one knob that disagree about precedence is a bug nobody would
        // think to look for.
        //
        // SAFETY (edition 2024): set/remove_var are `unsafe`; safe here because
        // the suffix is unique to this test and there is no concurrent access.
        unsafe {
            std::env::remove_var(nk_os());
            std::env::remove_var(dks_os());
        }
        assert_eq!(node_env_os(S_OS), None, "unset → None");

        unsafe { std::env::set_var(nk_os(), "legacy") };
        assert_eq!(
            node_env_os(S_OS).as_deref(),
            Some(std::ffi::OsStr::new("legacy")),
            "ROOMLER_NODE_* is still honoured"
        );

        unsafe { std::env::set_var(dks_os(), "new") };
        assert_eq!(
            node_env_os(S_OS).as_deref(),
            Some(std::ffi::OsStr::new("new")),
            "ROOMLERD_* wins when both are set"
        );

        unsafe { std::env::remove_var(dks_os()) };
        assert_eq!(
            node_env_os(S_OS).as_deref(),
            Some(std::ffi::OsStr::new("legacy")),
            "falls back to the older spelling after the new var is removed"
        );

        unsafe {
            std::env::remove_var(nk_os());
            std::env::remove_var(dks_os());
        }
    }

    // ── FR-21: the retired-spelling deprecation warning ─────────────────────

    #[test]
    fn legacy_reads_warn_once_per_variable_and_current_reads_never_do() {
        const S: &str = "FR21_DEPRECATION_PROBE";
        // `note_legacy_use` dedupes on the FULL variable name, so each retired
        // spelling gets its own single warning while the current one gets none.
        assert!(!warned(PREFIXES[0], S), "current spelling must never warn");
        assert!(
            !warned(PREFIXES[0], S),
            "...and must stay silent when re-read"
        );

        for legacy in &PREFIXES[1..] {
            assert!(warned(legacy, S), "{legacy}: first read must warn");
            assert!(
                !warned(legacy, S),
                "{legacy}: second read must NOT warn again"
            );
        }

        // A DIFFERENT suffix under the same retired prefix is a different
        // variable, so it warns on its own — otherwise one noisy host would
        // mask every other legacy setting it has.
        assert!(warned(PREFIXES[1], "FR21_DEPRECATION_PROBE_TWO"));
    }

    /// FR-46 (#1051): the dedupe set is also the ANSWER to "does this host
    /// still depend on a retired name?", so it must be readable, not only
    /// warnable. Before this the set was a local static inside
    /// `legacy_use_is_new` and the only trace of a legacy read was one WARN
    /// line near startup — unreachable from a `roomler logs` tail on a
    /// long-running daemon, which is exactly when the question gets asked.
    #[test]
    fn legacy_uses_are_readable_and_exclude_the_current_spelling() {
        const S: &str = "FR46_READBACK_PROBE";
        let before = super::legacy_env_uses();

        // The current spelling must never enter the set: it is not a legacy
        // use, and counting it would make every host look dirty forever.
        super::legacy_use_is_new(PREFIXES[0], S);
        assert!(
            !super::legacy_env_uses()
                .iter()
                .any(|v| v == &format!("{}{S}", PREFIXES[0])),
            "the current prefix must never be recorded as a legacy use"
        );

        super::legacy_use_is_new(PREFIXES[1], S);
        let after = super::legacy_env_uses();
        let want = format!("{}{S}", PREFIXES[1]);
        assert!(
            after.contains(&want),
            "{want} must be readable after a read"
        );

        // Sorted, so two hosts' reports diff cleanly rather than by insertion
        // order — the whole point is comparing them across a fleet.
        let mut sorted = after.clone();
        sorted.sort();
        assert_eq!(after, sorted, "the report must be sorted");

        assert!(
            after.len() > before.len(),
            "a new legacy read must grow the set"
        );
    }

    /// Did `note_legacy_use` emit for this (prefix, suffix)? Reads the dedupe
    /// set's decision directly: capturing tracing output would test the
    /// subscriber, not the once-per-variable rule this asserts.
    fn warned(prefix: &str, suffix: &str) -> bool {
        super::legacy_use_is_new(prefix, suffix)
    }

    // ── FR-156 P1c: the switches a Windows service hands to its worker ───────

    /// A process whose reads give `vars`, by suffix, and nothing else: the
    /// reader [`worker_switches`] takes, which the service gives it as
    /// [`node_env`]. Which spelling a value is read under, or a config
    /// fallback, is `node_env`'s own, with its own cells:
    /// `prefers_roomlerd_then_falls_back_to_node_then_none` (an older spelling
    /// read, the current one winning where both are set; P1c-3 and P1c-3b in
    /// phase A), `roomlerd_prefix_wins_and_the_retired_spelling_is_ignored_but_reported`
    /// (a retired spelling not read; P1c-2b) and
    /// `config_fallback_loses_to_env_and_beats_unset`. These cells never
    /// `set_var`: they run in parallel, and edition 2024 makes it unsafe.
    fn reads(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(suffix, value)| (suffix.to_string(), value.to_string()))
            .collect();
        move |suffix: &str| vars.get(suffix).cloned()
    }

    /// The variable the live-work switch is handed on as.
    fn handed(value: &str) -> (String, String) {
        ("ROOMLERD_LIVE_WORK_PROOF".to_string(), value.to_string())
    }

    /// FR-156 P1c-1 — a service that reads the switch off hands it on off,
    /// under the current spelling, whichever off word it was set with.
    #[test]
    fn a_switch_the_service_reads_off_is_handed_on_off() {
        for off in ["0", "false", "Off", " no "] {
            let got = worker_switches(reads(&[("LIVE_WORK_PROOF", off)]));
            assert_eq!(got, [handed("0")], "{off:?}");
        }
    }

    /// FR-156 P1c-2 — a service that reads no switch hands on nothing, and so
    /// starts its worker as before: every host today. Its other knobs are not
    /// handed on either.
    #[test]
    fn a_service_that_sets_no_switch_hands_on_nothing() {
        let got = worker_switches(reads(&[]));
        assert!(got.is_empty(), "{got:?}");
        let others = reads(&[("ELEVATE_WORKER", "0"), ("VP9_FPS", "60")]);
        let got = worker_switches(others);
        assert!(got.is_empty(), "{got:?}");
    }

    /// FR-156 P1c-4 — any value but an off word keeps a default-ON switch on, in
    /// the service as in [`flag`], so it is handed on as `1`, an empty value too.
    #[test]
    fn any_value_but_an_off_word_is_handed_on_as_on() {
        for on in ["yes", "1", "TRUE", "on", "", "weird"] {
            let got = worker_switches(reads(&[("LIVE_WORK_PROOF", on)]));
            assert_eq!(got, [handed("1")], "{on:?}");
        }
    }

    /// FR-156 P1c-10 — the switches handed on include P1's, by its own constant,
    /// so the switch the 2223 server and the update gate read is the one the
    /// worker is handed.
    #[test]
    fn the_switches_handed_on_include_p1s() {
        assert!(LIVE_WORK_SWITCHES.contains(&crate::liveness::SWITCH));
        assert_eq!(crate::liveness::SWITCH, "LIVE_WORK_PROOF");
    }

    /// FR-156 D6 — the switches handed on include the control-path move's, by
    /// its own constant: on Windows the worker the service starts as the person
    /// runs the update gate, so it has to read the service's value.
    #[test]
    fn the_switches_handed_on_include_the_control_path_moves() {
        assert!(LIVE_WORK_SWITCHES.contains(&UPDATE_CONTROL_PATH_MOVE));
        assert_eq!(UPDATE_CONTROL_PATH_MOVE, "UPDATE_CONTROL_PATH_MOVE");
    }

    /// FR-156 P2b — the switches handed on include the push deadline's, by its
    /// own constant: on Windows the worker the service starts as the person
    /// runs the updater's loop and says the verb, so it has to read the
    /// service's value.
    #[test]
    fn the_switches_handed_on_include_the_push_deadlines() {
        assert!(
            LIVE_WORK_SWITCHES.contains(&UPDATE_DEADLINE),
            "UPDATE_DEADLINE is not handed on: {LIVE_WORK_SWITCHES:?}"
        );
        assert_eq!(UPDATE_DEADLINE, "UPDATE_DEADLINE");
    }

    /// FR-156 P2b — the push deadline's switch is handed on as the service
    /// reads it, as D6's is: off under any off word, on under any other value.
    #[test]
    fn the_push_deadline_switch_is_handed_on_as_the_service_reads_it() {
        let named = |value: &str| ("ROOMLERD_UPDATE_DEADLINE".to_string(), value.to_string());
        let cases = [
            ("0", "0"),
            ("false", "0"),
            ("Off", "0"),
            (" no ", "0"),
            ("1", "1"),
            ("", "1"),
        ];
        let mut wrong = Vec::new();
        for (set, want) in cases {
            let got = worker_switches(reads(&[(UPDATE_DEADLINE, set)]));
            if got != [named(want)] {
                wrong.push(format!("{set:?}: {got:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// FR-156 D6 — the control-path switch is handed on as the service reads
    /// it, as P1c-1 and P1c-4 hand P1's on: off under any off word, on under
    /// any other value.
    #[test]
    fn the_control_path_switch_is_handed_on_as_the_service_reads_it() {
        let named = |value: &str| {
            (
                "ROOMLERD_UPDATE_CONTROL_PATH_MOVE".to_string(),
                value.to_string(),
            )
        };
        let cases = [
            ("0", "0"),
            ("false", "0"),
            ("Off", "0"),
            (" no ", "0"),
            ("1", "1"),
            ("", "1"),
        ];
        for (set, want) in cases {
            let got = worker_switches(reads(&[(UPDATE_CONTROL_PATH_MOVE, set)]));
            assert_eq!(got, [named(want)], "{set:?}");
        }
    }

    /// FR-156 P2b1b — the switches handed on include the server route's, by
    /// its own constant: on Windows the worker the service starts as the
    /// person dials the control socket and runs netstate, so it has to read
    /// the service's value.
    #[test]
    fn the_switches_handed_on_include_the_server_routes() {
        assert!(LIVE_WORK_SWITCHES.contains(&UPDATE_SERVER_ROUTE));
        assert_eq!(UPDATE_SERVER_ROUTE, "UPDATE_SERVER_ROUTE");
    }

    /// FR-156 P2b1b — the server-route switch is handed on as the service
    /// reads it, as D6's is: off under any off word, on under any other value.
    #[test]
    fn the_server_route_switch_is_handed_on_as_the_service_reads_it() {
        let named = |value: &str| {
            (
                "ROOMLERD_UPDATE_SERVER_ROUTE".to_string(),
                value.to_string(),
            )
        };
        let cases = [
            ("0", "0"),
            ("false", "0"),
            ("Off", "0"),
            (" no ", "0"),
            ("1", "1"),
            ("", "1"),
        ];
        let mut wrong = Vec::new();
        for (set, want) in cases {
            let got = worker_switches(reads(&[(UPDATE_SERVER_ROUTE, set)]));
            if got != [named(want)] {
                wrong.push(format!("{set:?}: {got:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    // ── FR-156 P1c: the worker starts, even when the hand-on fails ───────────

    /// Every line at INFO and above that THIS thread logs while the guard
    /// lives: the WARN is what an operator reads, so the cells assert the line.
    #[derive(Clone, Default)]
    struct Logs(std::sync::Arc<Mutex<Vec<u8>>>);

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

        /// The WARN lines.
        fn warns(&self) -> Vec<String> {
            String::from_utf8_lossy(&self.0.lock().unwrap())
                .lines()
                .filter(|l| l.contains("WARN"))
                .map(str::to_string)
                .collect()
        }
    }

    /// The live-work switch, handed on off, as the supervisor holds it.
    fn handing_off() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        vec![("ROOMLERD_LIVE_WORK_PROOF".into(), "0".into())]
    }

    /// FR-156 P1c-6 — a start that hands the switches on gives its worker, and
    /// the plain start is never tried.
    #[test]
    fn a_worker_handed_the_switches_is_started_once_with_them() {
        let (logs, _guard) = Logs::start();
        let tried_as_before = std::cell::Cell::new(false);
        let got = start_handing_on(
            &handing_off(),
            || Ok("handed"),
            || {
                tried_as_before.set(true);
                Ok("as before")
            },
        );
        assert_eq!(got.unwrap(), "handed");
        assert!(!tried_as_before.get(), "the plain start was tried too");
        assert_eq!(logs.warns(), Vec::<String>::new());
    }

    /// FR-156 P1c-7 — a start that hands the switches on and fails does not
    /// keep the worker down: it is started as before in the same attempt, after
    /// one WARN that names the error, what was not handed on, what that costs
    /// and the way out.
    #[test]
    fn a_worker_the_switches_cannot_be_handed_to_is_started_as_before() {
        let (logs, _guard) = Logs::start();
        let got = start_handing_on(
            &handing_off(),
            || Err(anyhow::anyhow!("CreateEnvironmentBlock failed (err 8)")),
            || Ok("as before"),
        );
        assert_eq!(got.unwrap(), "as before");
        let warns = logs.warns();
        assert_eq!(warns.len(), 1, "{warns:?}");
        for said in [
            "CreateEnvironmentBlock failed (err 8)",
            "ROOMLERD_LIVE_WORK_PROOF=0",
            "port 2223",
            "machine environment too, or unset it in the service",
        ] {
            assert!(warns[0].contains(said), "{said:?} in {:?}", warns[0]);
        }
    }

    /// FR-156 P2b — a start that cannot hand the push deadline's switch on
    /// says what the worker then does with a push, in the same one WARN.
    #[test]
    fn a_worker_the_push_deadline_switch_cannot_be_handed_to_is_warned_about() {
        let (logs, _guard) = Logs::start();
        let handed = vec![("ROOMLERD_UPDATE_DEADLINE".into(), "0".into())];
        let got = start_handing_on(
            &handed,
            || Err(anyhow::anyhow!("CreateEnvironmentBlock failed (err 8)")),
            || Ok("as before"),
        );
        assert_eq!(got.unwrap(), "as before");
        let warns = logs.warns();
        assert_eq!(warns.len(), 1, "{warns:?}");
        let missing: Vec<&str> = [
            "ROOMLERD_UPDATE_DEADLINE=0",
            "reads UPDATE_DEADLINE off and the worker reads it on",
            "a pushed update still waits for live work",
        ]
        .into_iter()
        .filter(|said| !warns[0].contains(said))
        .collect();
        assert!(missing.is_empty(), "{missing:?} not in {:?}", warns[0]);
    }

    /// FR-156 D6 — a start that cannot hand the control-path switch on says
    /// what the worker then waits out, in the same one WARN.
    #[test]
    fn a_worker_the_control_path_switch_cannot_be_handed_to_is_warned_about() {
        let (logs, _guard) = Logs::start();
        let handed = vec![("ROOMLERD_UPDATE_CONTROL_PATH_MOVE".into(), "0".into())];
        let got = start_handing_on(
            &handed,
            || Err(anyhow::anyhow!("CreateEnvironmentBlock failed (err 8)")),
            || Ok("as before"),
        );
        assert_eq!(got.unwrap(), "as before");
        let warns = logs.warns();
        assert_eq!(warns.len(), 1, "{warns:?}");
        for said in [
            "ROOMLERD_UPDATE_CONTROL_PATH_MOVE=0",
            "reads UPDATE_CONTROL_PATH_MOVE off and the worker reads it on",
            "a move of the control path only",
        ] {
            assert!(warns[0].contains(said), "{said:?} in {:?}", warns[0]);
        }
    }

    /// FR-156 P2b1b — a start that cannot hand the server-route switch on says
    /// what the worker then counts, in the same one WARN.
    #[test]
    fn a_worker_the_server_route_switch_cannot_be_handed_to_is_warned_about() {
        let (logs, _guard) = Logs::start();
        let handed = vec![("ROOMLERD_UPDATE_SERVER_ROUTE".into(), "0".into())];
        let got = start_handing_on(
            &handed,
            || Err(anyhow::anyhow!("CreateEnvironmentBlock failed (err 8)")),
            || Ok("as before"),
        );
        assert_eq!(got.unwrap(), "as before");
        let warns = logs.warns();
        assert_eq!(warns.len(), 1, "{warns:?}");
        let missing: Vec<&str> = [
            "ROOMLERD_UPDATE_SERVER_ROUTE=0",
            "reads UPDATE_SERVER_ROUTE off and the worker reads it on",
            "a move of the route to the server",
        ]
        .into_iter()
        .filter(|said| !warns[0].contains(said))
        .collect();
        assert!(missing.is_empty(), "{missing:?} not in {:?}", warns[0]);
    }

    /// FR-156 P1c-8 — when both starts fail, the attempt fails with the plain
    /// start's error, the one the supervisor backed off on before P1c.
    #[test]
    fn when_both_starts_fail_the_error_is_the_plain_starts() {
        let (logs, _guard) = Logs::start();
        let got: anyhow::Result<&str> = start_handing_on(
            &handing_off(),
            || Err(anyhow::anyhow!("handing on")),
            || Err(anyhow::anyhow!("as before")),
        );
        assert_eq!(got.unwrap_err().to_string(), "as before");
        assert_eq!(logs.warns().len(), 1);
    }

    /// FR-156 P1c-9 — with nothing to hand on, every host that sets none of the
    /// switches, the worker is started as before and nothing else is tried.
    #[test]
    fn with_nothing_to_hand_on_the_worker_is_started_as_before() {
        let (logs, _guard) = Logs::start();
        let tried_handing_on = std::cell::Cell::new(false);
        let got = start_handing_on(
            &[],
            || {
                tried_handing_on.set(true);
                Ok("handed")
            },
            || Ok("as before"),
        );
        assert_eq!(got.unwrap(), "as before");
        assert!(!tried_handing_on.get(), "a start with nothing to hand on");
        assert_eq!(logs.warns(), Vec::<String>::new());
    }

    /// FR-165 D5 — the path cooldown's switch is handed on with FR-156's, by its
    /// own constant and as the service reads it: on Windows the worker the
    /// service starts as the person runs netstate, so a service's
    /// `ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN=0` has to reach it there.
    #[test]
    fn the_switches_handed_on_include_the_path_cooldown() {
        assert!(LIVE_WORK_SWITCHES.contains(&OVERLAY_NETMON_PATH_COOLDOWN));
        assert_eq!(OVERLAY_NETMON_PATH_COOLDOWN, "OVERLAY_NETMON_PATH_COOLDOWN");
        let handed = |value: &str| {
            worker_switches(|suffix| {
                (suffix == OVERLAY_NETMON_PATH_COOLDOWN).then(|| value.to_string())
            })
        };
        let named = |value: &str| {
            vec![(
                "ROOMLERD_OVERLAY_NETMON_PATH_COOLDOWN".to_string(),
                value.to_string(),
            )]
        };
        assert_eq!(handed("0"), named("0"));
        assert_eq!(handed("1"), named("1"));
    }
}

// RETIRED-NAME-ANCHOR-END
