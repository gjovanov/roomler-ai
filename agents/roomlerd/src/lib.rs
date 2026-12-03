// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Library crate for `roomlerd`. The binary at `src/bin/roomlerd.rs` is one
//! call into [`app::main`]; exposing the modules here lets integration
//! tests drive the agent in-process against a `TestApp` server.

// FR-123 P2 — the daemon's CLI and every subcommand, the former `src/main.rs`
// (now `src/app.rs`, a pure rename). It lives in the lib so the daemon
// compiles as ONE unit: an `async fn`'s body is emitted in the crate that
// polls it, so a bin that polled `daemon_main` itself instantiated the
// daemon's whole async tree a second time, after the lib and on one core
// (measured: lib + bin 610 → 516 s on Windows, 702 → 548 s on macOS, and the
// binary 5.5 % / 11.5 % smaller, FR-123 §2.4). The self alias keeps that
// file's `roomlerd::` spelling valid inside the lib, so an edit in flight on
// the old file still applies and compiles once its branch rebases.
extern crate self as roomlerd;
pub mod app;

// P3e lever E: the daemon-free building blocks (appdirs, machine, config,
// config_surface, enrollment, logging, logs_upload, crash_recorder, the
// notify primitives, the forward ACL, the apps config shapes) moved to the
// `roomler-node-core` crate so the desktop companion can link them without
// this crate's data plane. Re-exported here under their old `crate::` paths —
// every internal call site is unchanged. `notify` stays a real module (it
// layers the daemon-only worker-aware wrappers over the core primitives);
// `apps` re-exports the moved config shapes; the ACL is re-exported inside
// `tunnel/mod.rs` so `crate::tunnel::acl::…` still resolves.
pub use roomler_node_core::{
    appdirs, boot_id, config, config_surface, crash_recorder, enrollment, files_dir, logging,
    logs_upload, machine, pairing, pairing_terminal, token_slot,
};

pub mod apps;
/// FR-97 P0d — the machine's native CPU architecture, for the hello.
pub(crate) mod arch;
pub mod artifact_version;
#[cfg(feature = "audio")]
pub mod audio;
/// FR-97 P3c — what "computer audio" may open, and why it opened nothing.
pub mod audio_source;
pub mod capture;
/// FR-148 P4 — the carrier rank inside a session: the candidate lines and
/// the opening's wait for the move off a ranked-last pair.
pub mod carrier_rank;
#[cfg(feature = "clipboard")]
pub mod clipboard;
pub mod clock;
pub mod code_signature;
pub mod companion;
pub mod consent;
/// #3864 — a one-row Mac's consent questions reach the menu-bar app: the
/// worker lists and decides the root half's, and the root counts the app only
/// while that road is open.
pub mod consent_relay;
pub mod crash_uploader;
/// FR-155 P3-2 — root's daemon carries the re-key of each enrollment a
/// one-row conversion moved.
pub mod credential_rotation;
pub mod delegate;
#[cfg(unix)]
pub mod delegate_worker;
#[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
pub mod derp;
pub mod desktop_brief;
pub mod display_match;
pub mod displays;
#[cfg(target_os = "windows")]
pub mod dpi;
pub mod encode;
/// #3553 — the one line for an error and its `source()` chain, each cause
/// once: the signalling loop, the preflight and the self-view share it.
pub(crate) mod error_chain;
pub mod exec;
/// FR-94 — Fleet RPC as SYSTEM on Windows: the anchor, the doorbell between
/// the worker and the SYSTEM service, and the service's runner. Compiled
/// everywhere; off Windows it advertises nothing and refuses every ring.
pub mod exec_service;
/// FR-52 P3c — the device's answer to `rc:extauth.*`. Ungated: every build
/// advertises `external-access`, so every build must answer, if only with
/// `unavailable`.
pub mod extauth;
/// FR-52 gate 4 — the device-held external-access password. Feature-gated
/// (`external-access`): the OPAQUE stack is +7 crates, and only a build that
/// serves cross-org access needs it.
#[cfg(feature = "external-access")]
pub mod external_access;
/// FR-52 P3b — gate 4's policy: the guess budget, in-flight logins, and the
/// single-use key a verified login leaves for the session offer.
#[cfg(feature = "external-access")]
pub mod external_logins;
pub mod files;
pub mod fp16;
/// #3355 — the bytes free in a folder, from the operating system's own answer
/// for that folder: the recorder's free-space probe. Compiled on every OS, so
/// every OS's unit-test lane runs its tests.
pub mod free_space;
/// A thread's filesystem identity: a root daemon's work in a person's folder,
/// done as the person (FR-85's, shared with received files by FR-97 P3d).
#[cfg(any(target_os = "linux", all(unix, feature = "recording")))]
pub(crate) mod fs_identity;
pub mod gpu_clock;
/// FR-22 Part 5 — the control socket's hand-over: at a MAJOR network change a
/// replacement is dialled beside the old socket and the two race. In shadow
/// (P5a) the replacement is closed unused and the race is one log line.
pub(crate) mod handover;
/// FR-67 P5 / #3332 — the last install's verdict and the crash ladder's state,
/// read off the signalling loop for every caps announcement.
pub mod health_words;
/// #3439 — a session asked for before the capability probe's first answer waits
/// for it, in its connection.
pub mod held_requests;
/// FR-99 P4 — the host's speakers are muted while a privacy curtain is up, and
/// restored after it, after a crash too; the controller keeps the audio.
pub mod host_mute;
/// #1740 — a closed ICE agent (the vendored `webrtc-ice`) leaves nothing
/// running behind it; black-box over the agent this daemon's sessions use.
#[cfg(test)]
mod ice_lifetime_tests;
/// FR-134 — an ICMP echo with no `ping.exe` (the module gates itself to Windows).
pub mod icmp_win;
pub mod indicator;
pub mod input;
pub mod install_cleanup;
pub mod install_detect;
pub mod instance_lock;
pub mod jwt_introspect;
pub mod keep_busy;
/// FR-155 P3-3 — a key order on an `[[orgs]]` entry of root's daemon on a Mac
/// waits while the entry's overlay is off and the host holds live work.
pub mod key_order;
/// FR-40 — the overlay-key mint behind `rc:agent.key_rotate`. Ungated: it
/// carries the overlay feature split inside so the handler compiles the same
/// in every build (see the module doc for the rustc ICE that forced this).
pub mod key_rotation;
/// #3695 — the line reader with a limit, for the channels to the helpers the
/// daemon starts in a person's session. Ungated, as the delegation channel
/// that reads with it is.
pub mod line_limit;
pub mod localapi_state;
pub mod lock_on_end;
pub mod lock_overlay;
pub mod lock_state;
pub mod logs_fetch;
/// #4280 — one daemon per machine: the guard `run` takes before anything
/// host-global, which only a privileged daemon can hold.
pub mod machine_guard;
/// #3164 — a Quit AppleEvent restarts the agent; LaunchServices' own launch of
/// the bundle never becomes a second daemon. Pure halves on every platform.
pub mod macos_quit;
/// FR-97 P2f-2 — start a child that is its own responsible process, so macOS
/// asks the person about the microphone a supervised Mac's recorder opens.
#[cfg(target_os = "macos")]
pub mod macos_spawn;
pub mod macos_supervisor;
pub mod mdns_resolve;
/// FR-148 P0 — delivery samples from SCTP's acknowledgement clock, each
/// backlogged, application-limited or stalled, and their line. In shadow.
pub mod media_delivery;
/// FR-148 D46 B1 — the in-flight budget in time: its core, and the data-channel
/// pumps' shadow of it, which acts on nothing. Off unless switched on.
pub mod media_inflight;
/// FR-148 P1 — the FFmpeg data-channel pump's pair memories: today's rate
/// memory as before, and the path model's own file, its key and its two lines.
pub mod media_pair_memory;
/// FR-135 §7.1 — which media path a session runs, old or new, from
/// `rc_media_legacy` and `rc_media_canary`, decided once at its open.
pub mod media_paths;
/// FR-135 R2 — `rc:media-plan`: what a session promised its viewer, and every
/// step it took down from there.
pub mod media_plan;
/// FR-148 P0 step 4b — the open-time train's task beside a session, every way
/// it ends, and its switch, read at each entry point. No session runs it yet.
pub mod media_probe;
/// FR-148 P0 step 4a — the open-time train's reading, as a pure state
/// machine over SCTP's acknowledgement clock and gauges. No session runs it.
pub mod media_train;
/// FR-135 R0 — one data-channel pump's window of media numbers: the
/// heartbeat's new fields and the session's summary.
pub mod media_window;
pub mod mem_trim;
/// #3716 — a session's peer close runs to its end, whoever stops waiting.
pub(crate) mod peer_close;
/// #3716 — a peer whose media path is dead when it closes still frees
/// everything it holds.
#[cfg(test)]
mod peer_close_tests;
pub mod power;
pub mod remote_config;
pub mod unenrolled;
// P5 — crate-private: its surface leans on `peer::TargetResolution`
// (pub(crate)) and nothing outside the agent consumes it. Compiled on
// every build so its pure logic unit-tests on the default feature set
// (mirrors `encode::viewer_rate`); the dead_code allow covers builds
// without the DC video pumps, which are its only production callers.
#[cfg_attr(
    not(any(feature = "vp9-444", feature = "ffmpeg-encoder")),
    allow(dead_code)
)]
pub(crate) mod media_share;
pub mod notify;
/// #3796 — one blocking lookup of a kind in flight at a time, its answer shared
/// by whoever asks while it runs: seat0's, accounts', the tray's start (#3858).
#[cfg(any(unix, target_os = "windows", test))]
pub(crate) mod one_in_flight;
/// FR-43 P3c — `sudo roomlerd one-row`: a two-row Mac becomes one row.
pub mod one_row;
/// FR-147 P1 — `roomlerd one-row-home <verb>`: the person's own process that
/// `one-row` starts for what has to change inside that person's home.
pub mod one_row_home;
pub mod org_join;
#[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
pub mod overlay;
pub mod peer;
/// FR-100 P1a — this enrollment's device key: made here, kept in its own file
/// beside the config, only its public half on the hello.
pub mod peer_auth;
/// FR-27 P11 — the person-at-the-device socket of a Linux system install; FR-97
/// P2g — and of a Mac's root half, which its per-user half asks for the
/// machine's Devices and Mesh. The pure decisions build everywhere, for tests.
pub mod person_socket;
/// The pinned-key `.asc` check, which lives in `tunnel-core` since FR-97 P6b
/// so the CLI's `self-update` shares it. Re-exported, so `crate::pgp_verify`
/// still names it.
pub use tunnel_core::pgp_verify;
pub mod post_install;
pub mod preflight;
/// FR-108 — is someone using this screen? The idle clock, less the machine's
/// own input, for display match.
pub mod presence;
/// FR-99 P1b — privacy mode: the owner's gate, the `privacy-*` words, and the
/// session's `privacy` channel that puts the overlay's curtain up.
pub mod privacy;
/// FR-16 L4 — `roomlerd probe-target`: a corner window whose marker changes
/// on real pointer moves, so a bench viewer times input to photon on a
/// release build. The layout is pure and tested everywhere; the window is
/// Windows-only.
pub mod probe_target;
/// Pseudo-terminals for Roomler SSH interactive sessions (P4a, Unix only —
/// the module gates itself, so the `cfg` here would be redundant).
pub mod pty;
pub mod rc_local_turn;
/// #1882 — may a remote-desktop session use the overlay (the device's policy,
/// default off), and the ICE filters that keep it off.
pub mod rc_overlay;
pub mod rc_sessions;
/// FR-101 P1 — a remote-desktop session's transport hardening: GCM-only
/// DTLS, with its switch back, and the SRTP/SRTCP replay windows pinned.
pub mod rc_transport;
#[cfg(feature = "recording")]
pub mod recording;
pub mod relay_probe;
/// FR-19 P1d — the org-relay reachability responder (process-wide, opt-in).
#[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
pub mod relay_server;
/// FR-96 P2b — a per-user Linux daemon restarts onto its replaced binary once
/// nothing it serves would be cut.
pub mod replaced_binary;
/// FR-134 — the daemon samples its own handle count and says when it climbs.
pub mod resource_watch;
/// FR-98 C6 — `playout-delay` 0/0 on the RTP fallback track, so the
/// browser's jitter buffer renders as soon as it decodes (default off).
pub mod rtp_playout;
/// #4292 — an end of the daemon's own choosing (its removal, a lost duel, a
/// log-out's quit on macOS) marks its run clean, so it never counts as a crash.
pub mod run_end;
/// FR-65 P2 / FR-70 AC1 — a 10 ms timer that records how late it woke, so a
/// starved runtime shows up in the logs.
pub mod runtime_canary;
/// #2718 — the daemon's runtime is shut down with a budget, so a blocking
/// read an exec left behind cannot hold the process past a stop.
pub mod runtime_exit;
/// FR-84 D5b — the companion's Devices page: the org's device list and mesh,
/// asked of the server with the org's agent token.
pub mod self_view;
pub mod service;
/// FR-102 P9c — the carrier a remote-control session rides (direct, TURN,
/// the overlay's own carrier under an overlay pair: DERP, an org relay),
/// recorded once the session reaches Active. Record, never decide.
pub mod session_carrier;
/// FR-101 P4b-2 — the idle limit, kept by the device: no input from the
/// controller and no significant change on the screen for `idle_secs` ends
/// the session.
pub mod session_idle;
/// FR-101 P2b — the session policy for clipboard, files and audio, the
/// device's half: the owner's floor, and the masking every grant goes through.
pub mod session_policy;
/// #4690 — a remote-control session's setup, kept for the session's life,
/// whichever control connection carries its offer.
pub(crate) mod session_setup;
/// FR-138 P2a — the org loop's remote-control sessions, kept through the loss
/// of the control socket until the server answers their claim.
pub(crate) mod session_table;
pub mod session_telemetry;
pub mod signaling;
/// FR-93 P5h — a computer going to sleep tells every viewer first.
pub mod sleep_notice;
/// Roomler SSH — the in-daemon SSH surface served on this node's overlay
/// address, intercepted before the OS (`ssh_enabled`, default off). Gated with
/// [`overlay`]: without an overlay there is no address to serve on.
#[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
pub mod ssh;
/// #3353 — the SSH host key a start mints, and what a start that cannot make
/// or keep one does. Only a build with the SSH server mints.
#[cfg(feature = "ssh-server")]
pub mod ssh_mint;
/// The ORIGINATING side of Roomler SSH. Ungated on purpose — [`ssh`] needs an
/// overlay to serve on, but an answer to a request WE sent arrives on the
/// plain control WS and must be deliverable in every build.
pub mod ssh_origin;
/// FR-105 — roomler SSH through a Windows device's SYSTEM service: the framed
/// SSH pipe between the worker and the service, the service's grant claim and
/// endpoint publisher, and the worker's word. Compiled everywhere; off
/// Windows it advertises nothing.
pub mod ssh_service;
pub mod subnet_detect;
/// FR-84 D3 — which supervisor will relaunch this process, decided from
/// evidence the supervisor left; the only gate on `RestartDaemon`. Pure and
/// ungated so its table is a unit test on every platform.
pub mod supervision;
#[cfg(feature = "system-context")]
pub mod system_context;
/// Re-export, not a module: the TCC probes live in `agent-core` so the desktop
/// companion can use them without depending on the agent (P3e lever E). Every
/// `crate::tcc::…` call site here is unchanged.
#[cfg(target_os = "macos")]
pub use roomler_node_core::tcc;
/// A tarball install's directories given back to root at every start: up to
/// 0.4.126 a tarball install left `/usr` another account's.
#[cfg(target_os = "linux")]
pub mod tarball_owner;
pub mod telemetry;
/// #3018 — every thread's stack, read from outside the stuck code, for the
/// record a stall leaves.
pub mod thread_dump;
/// FR-103 — renewing each enrollment's agent token before it expires.
pub mod token_renewal;
pub mod tunnel;
pub mod updater;
pub mod version_sweep;
pub mod virtual_desktop;
pub mod watchdog;
#[cfg(target_os = "windows")]
pub mod win32_monitors;
/// FR-84 D4 — "is this process LocalSystem, and whose profile is its
/// session's?", on every Windows build: the `files_dir` placement rule must
/// not depend on the `system-context` feature.
#[cfg(target_os = "windows")]
pub mod win_identity;
#[cfg(target_os = "windows")]
pub mod win_service;
#[cfg(target_os = "windows")]
pub mod win_timer;
/// FR-85 / FR-90 P1i-2 — a token's identity on every Windows build: the
/// restricted, medium copy a daemon that is not SYSTEM starts a person's
/// processes with (a recording, an agent session).
#[cfg(target_os = "windows")]
pub mod win_token;
/// #2187 — the control WS and DERP dial the server's remembered address
/// (`tunnel_core::ctl_dns`), so a dead exit DNS can never keep them offline.
pub mod ws_connect;

/// P5 exit-node crash-safety (A2) — synchronously purge what the overlay leaves
/// in the host as a process ends: the split-default routes, the peer/subnet
/// routes on a persisted TUN, the exit-DNS steer and the host ledger. A start
/// runs the same purges through [`purge_exit_routes_at_start`], and the two
/// watchdog exits through [`purge_exit_routes_before_restart`]. This one runs:
///
/// - in `app::purge_after_daemon`, once a process that ran the daemon has
///   dropped its runtime: every end of the daemon, a plain stop and an
///   update's exit included (FR-97 P0e);
/// - immediately before each `std::process::exit` that skips the runtime's RAII
///   teardown with nothing to replace it: a fatal goodbye and a
///   duplicate-instance loser (`signaling`), and `roomlerd self-update` with no
///   daemon running ([`purge_exit_routes_unless_owned`]). Those paths run NO
///   destructors, so without this a Windows host keeps a stale `0.0.0.0/1`
///   pointed at a dead Wintun adapter and blackholes all egress until reboot;
/// - once more as a requested restart leaves, a belt after
///   `app::purge_after_daemon`.
///
/// Lives at the crate root (always compiled), like its siblings, so the exit
/// paths in `app`, `signaling` and `watchdog` can call them WITHOUT an
/// overlay-feature gate — the `overlay` module itself is `cfg`-gated. No-op
/// unless this is an `overlay-l3` build (only the OS-TUN surface installs OS
/// routes; the userspace netstack has none). Best-effort + scoped to the
/// roomler NIC.
pub fn purge_exit_routes() {
    #[cfg(feature = "overlay-l3")]
    {
        // Multi-org v2 — the purges are per-adapter now; this exit path
        // heals the LEGACY/PRIMARY adapter (per-org adapters are Phase
        // 2c, whose reconciler will walk the configured set).
        tunnel_core::overlay::tun::purge_split_default(tunnel_core::overlay::tun::IF_NAME);
        purge_peer_routes_at_exit();
        // S4b — also drop any leftover exit-node DNS steer. On Windows the `.`-root
        // NRPT rule is machine-global and PERSISTS across a crash/reboot, so a stale
        // rule pointing at a dead resolver would blackhole ALL DNS until removed —
        // this purge (and a start's) is the load-bearing cleanup for it.
        tunnel_core::overlay::dns::purge_exit_dns();
        // FR-97 P0b-2b / P0e — and what the host ledger records: the IPv4
        // forwarding a Windows router turned on (its revert runs in `Drop`,
        // which these exits skip, #2077 defect 2), and every exit-client pin
        // (host routes through the PHYSICAL uplink, which outlive the TUN; a
        // leftover pin on the server's address blocks the next start's
        // control WS after a network change). A no-op when it is empty.
        tunnel_core::overlay::host_ledger::purge();
    }
}

/// An exit's purge of the peer/subnet routes on the overlay's TUN
/// (`tunnel_core::overlay::tun::purge_stale_peer_routes`). Their crypto-router
/// entries die with the runtime, so left behind on a persisted TUN they
/// black-hole silently: the OS route looks right, the peer is online, and only
/// the traffic vanishes (field case 2026-08-03).
///
/// Its line is not the start's `boot reconcile` one: every exit drops the
/// routes it leaves, so this line is routine, while routes a start finds mean
/// the process before it never purged them.
#[cfg(feature = "overlay-l3")]
fn purge_peer_routes_at_exit() {
    let dropped =
        tunnel_core::overlay::tun::purge_stale_peer_routes(tunnel_core::overlay::tun::IF_NAME);
    if !dropped.is_empty() {
        tracing::info!(
            count = dropped.len(), routes = ?dropped,
            "overlay: exit purge — dropped the overlay's routes from its TUN, so none outlives \
             this process to black-hole"
        );
    }
}

/// #3291 — how long a start waits for the exit-DNS purge before it goes on
/// without it. Unloaded, the purge's `powershell` ended in 1.7–1.8 s on a
/// 4-vCPU Windows 11 guest; a host kept busy by higher-priority work holds it
/// for as long as the load lasts.
pub const START_DNS_PURGE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// #3291 — [`purge_exit_routes`] for a start: the same purges in the same order,
/// but the start waits for the exit-DNS purge for at most
/// [`START_DNS_PURGE_WAIT`]. Before the bound, a starved Windows host stayed
/// offline for as long as the purge's `powershell` waited, and nothing came
/// before the purge that could bring the device online.
///
/// Past the bound the purge keeps running on its own thread until it ends, and
/// every DNS change the overlay makes waits for it
/// (`tunnel_core::overlay::dns::purge_exit_dns_within`), so it can never delete
/// a steer made after it began. The route purges stay synchronous: they are
/// typed calls into the IP helper, with no child process to wait on.
///
/// #3440 — a purge an earlier exit handed over is counted first, so the start's
/// DNS changes wait for it as they wait for the start's own.
pub fn purge_exit_routes_at_start() {
    #[cfg(feature = "overlay-l3")]
    {
        let adopted = tunnel_core::overlay::dns::adopt_handed_over_purges();
        if !adopted.is_empty() {
            tracing::info!(
                ?adopted,
                "boot reconcile: an exit-DNS purge an earlier exit handed over is still running; \
                 DNS changes wait for it too (#3440)"
            );
        }
        tunnel_core::overlay::tun::purge_split_default(tunnel_core::overlay::tun::IF_NAME);
        let stale =
            tunnel_core::overlay::tun::purge_stale_peer_routes(tunnel_core::overlay::tun::IF_NAME);
        if !stale.is_empty() {
            tracing::info!(
                count = stale.len(), routes = ?stale,
                "overlay: boot reconcile — dropped stale routes left by a previous generation \
                 on a persisted TUN (their crypto-router entries are gone, so they black-hole)"
            );
        }
        if !tunnel_core::overlay::dns::purge_exit_dns_within(START_DNS_PURGE_WAIT) {
            tracing::warn!(
                wait_s = START_DNS_PURGE_WAIT.as_secs(),
                "boot reconcile: the exit-DNS purge has not ended within its bound, so the start \
                 goes on; the purge runs to its end on its own, and DNS changes wait for it (#3291)"
            );
        }
        tunnel_core::overlay::host_ledger::purge();
    }
}

/// #3440 — how long an exit a replacement follows waits for the exit-DNS purge
/// before it hands the purge to that replacement. Unloaded, the purge's
/// `powershell` ended in 1.7–1.8 s on the #3291 guest, so an unloaded exit
/// still finishes it.
pub const EXIT_DNS_PURGE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// [`EXIT_DNS_PURGE_WAIT`], or `ROOMLERD_EXIT_PURGE_WAIT_S` seconds. `0` is
/// the kill switch: no bound, as before #3440.
#[cfg(feature = "overlay-l3")]
fn exit_dns_purge_wait() -> Option<std::time::Duration> {
    exit_dns_purge_wait_from(tunnel_core::env::node_env("EXIT_PURGE_WAIT_S").as_deref())
}

/// [`exit_dns_purge_wait`] for a given setting. One that does not parse is
/// ignored, as an absent one is.
#[cfg(any(feature = "overlay-l3", test))]
fn exit_dns_purge_wait_from(setting: Option<&str>) -> Option<std::time::Duration> {
    match setting.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => None,
        Some(s) => Some(std::time::Duration::from_secs(s)),
        None => Some(EXIT_DNS_PURGE_WAIT),
    }
}

/// #3440 — [`purge_exit_routes`] for an exit a replacement follows: the two
/// watchdog exits, whose code the supervisor restarts. The same purges in the same order,
/// but the exit waits for the exit-DNS purge for at most
/// [`EXIT_DNS_PURGE_WAIT`] and hands one still running to the replacement
/// (`tunnel_core::overlay::dns::purge_exit_dns_before_exit`). Before the bound
/// a stalled worker on a starved host waited for that purge as long as the
/// load lasted, and the supervisor could not start the worker that replaces it.
///
/// The exits nothing replaces keep [`purge_exit_routes`]: a plain stop, a fatal
/// goodbye and a duplicate-instance loser. Nothing waits on them, and a purge
/// they cut short would have no next start behind it. A requested restart
/// keeps it too: `purge_after_daemon` has run the whole purge before it.
///
/// Returns `false` when it handed the DNS purge over.
pub fn purge_exit_routes_before_restart() -> bool {
    #[cfg(feature = "overlay-l3")]
    {
        tunnel_core::overlay::tun::purge_split_default(tunnel_core::overlay::tun::IF_NAME);
        purge_peer_routes_at_exit();
        let ended = match exit_dns_purge_wait() {
            Some(wait) => tunnel_core::overlay::dns::purge_exit_dns_before_exit(wait),
            None => {
                tunnel_core::overlay::dns::purge_exit_dns();
                true
            }
        };
        tunnel_core::overlay::host_ledger::purge();
        ended
    }
    #[cfg(not(feature = "overlay-l3"))]
    {
        true
    }
}

/// #1690 — [`purge_exit_routes`] for a process that may NOT own the overlay
/// adapter: `roomlerd self-update` run by hand or through `roomler exec`.
/// While a daemon is running (it answers the LocalAPI), the routes, the
/// exit split-default and the DNS steer are that daemon's: its route guard
/// would re-add the routes within seconds, but nothing re-asserts the DNS
/// steer before its next start, and the installer is about to stop it — its
/// own teardown and the new binary's boot reconciler handle what is left.
/// With no daemon running, the leftovers have no owner and are purged as
/// before. Returns whether it purged.
pub fn purge_exit_routes_unless_owned(daemon_running: bool) -> bool {
    if daemon_running {
        return false;
    }
    purge_exit_routes();
    true
}

/// #4382 — the daemon is stopping. The first thing each arm of the run loop's
/// `select!` does (`app.rs`), before `shutdown_tx`, the 200 ms flush and any
/// teardown, and every one of those arms ends the process. The route monitor's
/// child takes the stop's own signal (systemd's stop reaches the unit's whole
/// cgroup, a terminal's Ctrl-C the whole process group), and netstate's
/// supervisor reads that exit as the stop's instead of a death to WARN about
/// and respawn (`tunnel_core::overlay::netstate::note_stopping`). At the crate
/// root, like its siblings, so the run loop calls it with no feature gate.
pub fn note_stopping() {
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    tunnel_core::overlay::netstate::note_stopping();
}

// Here, not in the list above, so that no line the docs anchor in this file moves.
/// #3429 — what a restart would cut or wedge, now: the one model the periodic
/// update check and the replaced-binary restart both read.
pub mod busy;
/// FR-148 — each `enum:` config key read by a parser in this crate,
/// pinned both ways against the values its registry entry declares.
#[cfg(test)]
mod config_enum_pins;
pub mod daemon_error;
/// FR-133 P2c — the viewer's sentences, the CLI and LocalAPI output, `--help`.
#[cfg(test)]
mod daemon_text_tests;
/// FR-151 — the Mac's root update helper waits for live work: the pure
/// decision its macOS arm (`updater::run_update_helper`) runs.
pub mod helper_gate;
/// FR-148 P4b-3 — the agent's half of the deadline-limited video channel:
/// the pick per carrier class, the switch at a key frame, the drain rule, D.
pub mod media_deadline;
/// FR-133 — every needs-attention notice, rendered and read back whole.
#[cfg(test)]
mod notice_text_tests;
/// #4690 — a session's setup in the real signalling loop, across its control
/// connections.
#[cfg(test)]
mod session_setup_cells;
/// #4500 — how this crate's tests bind: on loopback (docs/testing.md, "How
/// tests bind"). Its switches into production code are the identity outside
/// the lib's own tests.
pub(crate) mod test_net;

#[cfg(test)]
mod tests {
    /// #1690 — a running daemon keeps its routes: `roomlerd self-update`, a
    /// second process, must not purge them. Only this branch is exercised —
    /// the other deletes real routes on an `overlay-l3` build.
    #[test]
    fn a_running_daemon_keeps_its_routes() {
        assert!(!super::purge_exit_routes_unless_owned(true));
    }

    /// #3440 — an exit's wait for the DNS purge: 5 s, a number of seconds, or
    /// `0`, which is no bound at all, as before.
    #[test]
    fn an_exit_waits_for_the_dns_purge_five_seconds_unless_told() {
        use std::time::Duration;
        let wait = super::exit_dns_purge_wait_from;
        assert_eq!(wait(None), Some(Duration::from_secs(5)));
        assert_eq!(wait(Some("12")), Some(Duration::from_secs(12)));
        assert_eq!(wait(Some(" 3 ")), Some(Duration::from_secs(3)));
        assert_eq!(wait(Some("0")), None, "the kill switch: no bound");
        assert_eq!(wait(Some("soon")), Some(Duration::from_secs(5)), "ignored");
    }
}
