// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `roomler` — TeamViewer-style native tunnel client.
//!
//! Forwards a local TCP port over a WebRTC P2P data channel to an
//! enrolled `roomlerd`, which dials the corresponding intranet
//! destination. The Roomler API is signalling-only — payload never
//! touches the server.
//!
//! CLI surface:
//!
//!   roomler enroll --server <url> --token <enrollment-jwt> --name <label>
//!   roomler forward --agent <agent_id> --local <port> --remote <host:port>
//!   roomler run [--config <path>]
//!   roomler diagnose [--agent <agent_id>]
//!   roomler status [--json]     # local daemon's node state (LocalAPI)
//!   roomler peers  [--json] [--display-name] [NAME…]   # peers + connection types (LocalAPI)
//!   roomler devices [--json]    # the devices this one may see, server-listed (LocalAPI)
//!   roomler flows  [--json]     # active forwards / SOCKS5 (LocalAPI)

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

use crate::{config, forward, localclient, mesh, update};

/// CLI transport shim — the parsed `--transport` value. The real preference
/// enum (`tunnel_core::driver::TransportPref`) is clap-free (so the driver
/// crate needn't depend on clap); this mirrors its variants for the CLI and
/// converts into it at dispatch. Wire values are lowercase (`auto`/`quic`/
/// `webrtc`), matching the pre-refactor `#[value(rename_all = "lowercase")]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
#[value(rename_all = "lowercase")]
enum CliTransport {
    #[default]
    Auto,
    Quic,
    Webrtc,
}

impl From<CliTransport> for forward::TransportPref {
    fn from(t: CliTransport) -> Self {
        match t {
            CliTransport::Auto => forward::TransportPref::Auto,
            CliTransport::Quic => forward::TransportPref::Quic,
            CliTransport::Webrtc => forward::TransportPref::Webrtc,
        }
    }
}

impl CliTransport {
    /// The lowercase wire word the daemon's LocalAPI `create_*` verbs expect.
    fn as_word(self) -> &'static str {
        match self {
            CliTransport::Auto => "auto",
            CliTransport::Quic => "quic",
            CliTransport::Webrtc => "webrtc",
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "roomler", version, about, long_about = None)]
pub struct Cli {
    // RETIRED-NAME-ANCHOR(4): the config segment is frozen — it holds the
    // ENROLLED credential on tunnel-only hosts, and renaming it strands
    // every one of them. agents/roomler-cli/src/config.rs
    /// Override config file location. Defaults to the platform config dir
    /// (`%LOCALAPPDATA%\roomler\roomler-tunnel\config\config.toml` on Windows,
    /// `~/.config/roomler-tunnel/config.toml` on Linux, the equivalent on
    /// macOS via the `directories` crate); the client's own id is kept beside it.
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Enroll this laptop against a Roomler server using an admin-issued
    /// tunnel-enrollment token. Writes the long-lived `TunnelClient` JWT
    /// to the config file. Mirrors `roomlerd enroll`.
    Enroll {
        /// Base URL of the Roomler API (e.g. https://roomler.ai).
        #[arg(long)]
        server: String,
        /// Tunnel-enrollment token, as printed by the admin UI.
        #[arg(long)]
        token: String,
        /// Friendly name shown in the admin tunnel-clients list.
        #[arg(long)]
        name: String,
    },
    /// Open one TCP forward: listen on `--local`, accept TCP connections,
    /// dial `--remote` from the named device. Stays in the
    /// foreground; Ctrl-C tears down.
    Forward {
        /// Hex `agent_id` of the target device (visible in the admin UI).
        #[arg(long)]
        agent: String,
        /// Local TCP port to listen on (bound to 127.0.0.1).
        #[arg(long)]
        local: u16,
        /// Remote destination `host:port` that the device dials. Subject
        /// to the device's allowlist + the tenant's tunnel_policies.
        #[arg(long)]
        remote: String,
        /// Data-plane transport. `auto` (default) prefers QUIC and
        /// transparently falls back to WebRTC if QUIC setup fails;
        /// `quic` forces QUIC (no fallback); `webrtc` forces the proven
        /// WebRTC DataChannel path. Server-side QUIC negotiation is
        /// deployed and gates on the daemon's reported version, so `auto`
        /// only attempts QUIC against daemons that actually support it.
        #[arg(long, value_enum, default_value = "auto")]
        transport: CliTransport,
        /// Hand the forward to the LOCAL daemon over the LocalAPI instead of
        /// running it in this process: the daemon opens it over its own control
        /// WS (no tunnel-client token needed) + supervises it, and this command
        /// returns immediately. The flow survives this CLI's exit — manage it
        /// with `flows` / `kill`. (Becomes the default at the P3d rename.)
        #[arg(long)]
        daemon: bool,
        /// FR-86 P2 TEST LEVER (`--daemon` only) — force the daemon's FIRST
        /// session onto this transport (e.g. `webrtc`) so an `auto` flow starts
        /// on a below-best carrier the make-before-break re-upgrade probe then
        /// upgrades, without restarting any daemon. Later sessions and the probe
        /// behave as `auto`. Omit for normal operation.
        #[arg(long, value_enum)]
        start_transport: Option<CliTransport>,
    },
    /// Run a local SOCKS5 proxy ("userspace mode"): apps point at
    /// `127.0.0.1:<local>` and each connection's SOCKS5 CONNECT target is dialed
    /// by the named device over the tunnel. Needs NO OS routing, so it works on
    /// strict full-tunnel corporate VPNs (Check Point, etc.) where the L3 overlay
    /// can't win the routing table. Same server policy + device allowlist as
    /// `forward`. Stays in the foreground; Ctrl-C tears down. TCP CONNECT only.
    Socks5 {
        /// Hex `agent_id` of the target device. OMIT for **mesh mode**: one proxy
        /// reaches the whole tenant, addressing a device by its 24-hex id as the
        /// SOCKS hostname (`--socks5-hostname <device-id>:<port>`).
        #[arg(long)]
        agent: Option<String>,
        /// Local TCP port for the SOCKS5 listener (bound to 127.0.0.1).
        #[arg(long)]
        local: u16,
        /// Data-plane transport — same semantics as `forward` (`auto` prefers
        /// QUIC with WebRTC-DC fallback).
        #[arg(long, value_enum, default_value = "auto")]
        transport: CliTransport,
        /// Hand the listener to the LOCAL daemon over the LocalAPI (see
        /// `forward --daemon`). Requires `--agent` (daemon mesh mode is a later
        /// slice); returns immediately, manage with `flows` / `kill`.
        #[arg(long)]
        daemon: bool,
    },
    /// Stop a daemon-run forward / SOCKS5 listener by its flow id (from
    /// `flows`). Talks to the LOCAL daemon over the LocalAPI — no config/token.
    Kill {
        /// Flow id to stop (as shown in the `flows` `ID` column).
        id: String,
    },
    /// Manage DECLARED routes — daemon-supervised forwards / SOCKS5
    /// listeners persisted in the daemon's config: they come back on
    /// every daemon start (and reboot) until removed. The persistent
    /// counterpart of the ephemeral `forward --daemon` flow (P6).
    Route {
        #[command(subcommand)]
        action: RouteAction,
    },
    /// Read a multi-forward config from disk and run all forwards as
    /// persistent listeners. Superseded by daemon-supervised declared
    /// routes — use `route add` instead; never wired.
    Run {},
    /// Probe path-MTU, ICE candidate reachability, and TURN-relay status
    /// against the named device. Prints a structured diagnostic dump.
    /// T3 implementation.
    Diagnose {
        #[arg(long)]
        agent: Option<String>,
    },
    /// Check for a newer roomler CLI release and self-replace the running
    /// binary (Windows). Mirrors `roomlerd self-update`.
    SelfUpdate {
        /// Only check + report whether an update is available; don't install.
        #[arg(long)]
        check: bool,
    },
    /// Show the local daemon's node state (id, version, mode, overlay IP,
    /// server connection) over the LocalAPI. Read-only; needs no config/token —
    /// the OS pipe/socket ACL is the trust boundary.
    Status {
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Tail a daemon log, resolved BY the daemon — the path differs per process
    /// and per platform, and two of the candidates on a Windows host are decoys.
    /// Pairs with Fleet RPC: `roomler exec <host> -- roomler logs --grep ICE`.
    Logs {
        /// Which log: `daemon` (this process's rolling log — the one with the
        /// overlay/media events), `service` (the SCM host log), `installer`
        /// (Windows: the per-Machine MSI's own steps, #3230), or `panic` (the
        /// newest panic dump).
        #[arg(long, default_value = "daemon")]
        source: String,
        /// Tail size in bytes; the daemon clamps it (≤64 KiB).
        #[arg(long)]
        max_bytes: Option<u64>,
        /// Case-insensitive substring filter applied to the returned tail.
        #[arg(long)]
        grep: Option<String>,
        /// Keep only the last N lines (applied after `--grep`; the transport
        /// stays byte-bounded, so N is capped by `--max-bytes` worth of log).
        #[arg(short = 'n', long)]
        lines: Option<usize>,
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// List the peers the local daemon currently sees, with each peer's live
    /// connection type (direct / relay / tunnel / blocked / offline).
    ///
    /// `roomler peers --display-name` puts the dashboard display names in
    /// NAME; `roomler peers laptop "Office PC"` shows only those two, in
    /// that order — each a mesh name or a display name.
    Peers {
        /// FR-49 - show only this enrollment (`roomlerd org ls`; `primary` for
        /// the scalar identity). Without it every org's peers are printed
        /// together, which on a device enrolled in a customer org and a
        /// personal one is unusable on a shared screen or in a bug report.
        #[arg(long)]
        org: Option<String>,
        /// Show each peer's dashboard display name in NAME (the mesh name
        /// where a device has none), joined from the org's device list. When
        /// that list is unavailable the mesh names are shown and one warning
        /// says so. With `--json`, adds a `display_name` field to every peer
        /// (null when unknown); without this flag the JSON is unchanged.
        #[arg(long)]
        display_name: bool,
        /// Only these peers — each a mesh name or a dashboard display name,
        /// case-insensitive — in the order given. A name that matches nothing
        /// is warned about; the command fails only when none matched.
        #[arg(value_name = "NAME")]
        names: Vec<String>,
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// List the devices this device's private network lets it see — itself
    /// included — as the SERVER records them: display names, OS, version,
    /// presence, overlay IP and MagicDNS, with this node's live carrier in
    /// CONN. Search, sort and paging run on the server; the local daemon asks
    /// it with this device's own credentials (FR-84).
    ///
    ///   roomler devices
    ///   roomler devices -q build --sort last_seen_at --desc
    Devices {
        /// Enrollment to list (`roomlerd org ls`; `primary` for the scalar
        /// identity). Default: the primary.
        #[arg(long)]
        org: Option<String>,
        /// Search text (name, display name, tags, OS, version, overlay IP,
        /// MagicDNS), matched by the server.
        #[arg(short = 'q', long = "query")]
        q: Option<String>,
        /// Sort key: name | kind | os | status | version | overlay_ip |
        /// magic_dns | last_seen_at. Default: online first, then name.
        #[arg(long)]
        sort: Option<String>,
        /// Sort descending.
        #[arg(long)]
        desc: bool,
        /// Page number (1-based).
        #[arg(long, default_value_t = 1)]
        page: u64,
        /// Rows per page (the server caps it at 100).
        #[arg(long, default_value_t = 50)]
        per_page: u64,
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Explain why ONE peer rides the carrier it rides: the tier ladder with
    /// each tier's eligibility and score, and any hold-down that is
    /// overriding the raw ranking (a demote-follow window, a server DERP pin,
    /// a probe in flight).
    ///
    /// Accepts a device name (or a unique part of one), an overlay IP, or a
    /// node id — whatever you can read out of `roomler peers`.
    Why {
        /// Peer to explain: name / name fragment / overlay IP / node id.
        peer: String,
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Show this node's measured network capability vector (overlay v3
    /// netcheck): STUN reachability, the raw relay-band verdict the dialer
    /// role keys on, `/derp` floor health, NAT class, and the measurement's
    /// age. `None`/absent until the first probe completes (~45 s after the
    /// daemon starts).
    Netcheck {
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// List the local daemon's active forwards / SOCKS5 listeners + throughput.
    /// (Empty until the tunnel data plane folds into the daemon — P3b.)
    Flows {
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Rename this device via the running daemon: the daemon persists the new
    /// name to its OWN config (profile-correct even under a SYSTEM service —
    /// no elevation needed) and announces it on the next server reconnect.
    Rename {
        /// The new device name (trimmed; max 64 characters).
        name: String,
    },
    /// Read / edit this device's advanced configuration via the running
    /// daemon (S2 config surface): overlay knobs, subnet routes, update
    /// policy, encoder preference. The daemon validates per key and
    /// persists to its OWN config (profile-correct even under a SYSTEM
    /// service). Most changes take effect on the next daemon restart; `ls`
    /// shows which apply at once.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Record this device's screen to an HQ MP4 in the recordings folder
    /// (FR-85). Change the folder with `roomler config set record_dir <path>`.
    /// The daemon runs the recorder; only the person at this device's screen
    /// may start, stop or delete a recording.
    Record {
        #[command(subcommand)]
        action: RecordAction,
    },
    /// Keep busy (FR-92): moves this computer's pointer in a pattern to keep
    /// it active (no screensaver, idle lock or "Away"), and pauses by itself
    /// whenever someone uses the computer. Turn it on from a remote-desktop
    /// session, or here as the person at this computer; anyone may stop it.
    #[command(name = "keep-busy")]
    KeepBusy {
        #[command(subcommand)]
        action: KeepBusyAction,
    },
    /// FR-137 S-B2 — `roomler hive hook`, which Claude Code still runs at the
    /// three hooks `roomler hive adopt` once wrote into a person's own
    /// settings (FR-90, parked). Hidden; nothing else of `hive` is left.
    #[command(hide = true)]
    Hive {
        #[command(subcommand)]
        action: HiveAction,
    },
    /// Restart the local daemon through the service manager that runs it —
    /// the companion's "Apply now" (FR-84), for changes `config ls` marks as
    /// needing a restart.
    ///
    /// The daemon decides, and this exits non-zero when it refuses: it
    /// restarts only under a supervisor it can prove (a Windows service or
    /// scheduled task, systemd, launchd) — a hand-started `roomlerd run` is
    /// never taken offline — at most once every 30 s, and never while
    /// `local_restart_enabled` is off or a recording is running. Then waits
    /// (up to 60 s) until the NEW daemon answers, starting the scheduled task
    /// itself where that is how the daemon comes back.
    ///
    ///   roomler restart --reason "applied overlay settings"
    Restart {
        /// Why — written to the daemon's log and its restart record.
        #[arg(long, default_value = "")]
        reason: String,
        /// Return as soon as the daemon has accepted, without waiting for the
        /// new one (the relaunch is then the supervisor's alone).
        #[arg(long)]
        no_wait: bool,
    },
    /// Remote-control settings for THIS device — the gates whose last word
    /// belongs to whoever is at the machine, not to the organization.
    Rc {
        #[command(subcommand)]
        action: RcAction,
    },
    /// ICMP-ping an overlay peer (by name or IP) over the userspace netstack —
    /// the OS-free reachability probe. Only meaningful when the local daemon runs
    /// in netstack mode (a locked-down host with no OS route to the mesh).
    ///
    /// `roomler ping build-box` — or, by dashboard display name,
    /// `roomler ping "Office PC"`.
    Ping {
        /// Overlay peer to ping — a mesh name (e.g. `build-box`), a dashboard
        /// display name, or an overlay IP (either family;
        /// `fd72:6f6f:6d6c::<v4>` is the derived overlay IPv6). A display name
        /// is looked up in the org's device list only when no mesh name
        /// matches it, and refused when two devices share it; the typed name
        /// is what the output line shows.
        target: String,
        /// Round-trip timeout in milliseconds.
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u64,
        /// Ping the peer's derived overlay IPv6 instead of its IPv4 (name
        /// targets only; a literal IP already picks its own family).
        #[arg(short = '6', long = "ipv6")]
        prefer_v6: bool,
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Run a command on another device in this organization (Fleet RPC).
    ///
    /// The local daemon relays it over its own server connection, so no
    /// separate login is needed — but the SERVER decides, not this CLI:
    /// the org kill-switch, your EXEC_DEVICE permission, the target's
    /// policy, and the target's own `exec_enabled` key must all allow it,
    /// and this device must be marked as permitted to originate.
    ///
    /// Commands run privileged — root under systemd; on Windows SYSTEM, through
    /// the device's service, once an administrator anchored it
    /// (`roomlerd anchor create`), and otherwise the console-session worker
    /// (the signed-in user on an attended install, SYSTEM in SystemContext
    /// mode). Every attempt is audited, with the identity that ran it.
    ///
    /// `roomler exec build-box -- uptime` — or, by dashboard display name,
    /// `roomler exec "Office PC" -- hostname`.
    Exec {
        /// Target device — a device name (e.g. `build-box`), a dashboard
        /// display name, or a hex device id. A display name is resolved from
        /// the org's device list only when no device NAME matches it, and
        /// refused when two devices share it — the server then resolves and
        /// gates whatever is sent, exactly as before.
        device: String,
        /// `pwsh` | `powershell` | `cmd` | `bash` | `sh`. Default: the
        /// target host's own default shell.
        #[arg(long, default_value = "")]
        shell: String,
        /// Command timeout in seconds on the target (max 300).
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        #[command(flatten)]
        fmt: OutputFmt,
        /// The command. Put it after `--` so its own flags aren't parsed
        /// by roomler: `roomler exec winhost-a -- Get-NetRoute -AddressFamily IPv4`
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,
    },
    /// Open an SSH session to another device in this org, over the overlay.
    ///
    /// No `sshd` and no open port on the target: the roomler daemon there
    /// intercepts the connection below the OS. The session itself runs through
    /// your system `ssh` — roomler supplies a single-use identity, the address,
    /// and the target's host key, then gets out of the way.
    ///
    /// The host key is VERIFIED, never trusted on first use. If the server has
    /// no key for the device, this refuses to connect.
    ///
    ///   roomler ssh winhost-a
    ///   roomler ssh winhost-a -- uptime
    ///
    /// A dashboard display name works too: `roomler ssh "Office PC"`.
    Ssh {
        /// Target device — a device name (e.g. `build-box`), a dashboard
        /// display name, or a hex device id. Resolved like `exec`'s: a display
        /// name counts only when no device NAME matches it, and one that two
        /// devices share is refused rather than guessed.
        device: String,
        /// Session lifetime in seconds. 0 = the server's ceiling.
        #[arg(long, default_value_t = 0)]
        session_secs: u64,
        /// Anything after `--` is passed to `ssh` verbatim — a remote command,
        /// or extra client options: `roomler ssh box -- -v uptime`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// stdio↔TCP pipe for OpenSSH's `ProxyCommand`, so stock `ssh`, `scp`,
    /// `rsync` and `git` can reach mesh devices BY NAME.
    ///
    ///   # ~/.ssh/config
    ///   Host *.roomler
    ///     ProxyCommand roomler proxy %h %p
    ///     Port 2222
    ///
    ///   scp report.pdf corplap-3.roomler:/tmp/
    ///
    /// A device is matched by its bare name, as <name>.roomler, or by its
    /// MagicDNS name. 2222 is roomler SSH's default port; drop the `Port`
    /// line to reach a device's own sshd on 22 instead.
    ///
    /// ⚠️ OpenSSH applies a `HostName` line BEFORE substituting %h, so a host
    /// that also has a `HostName` entry hands this its public address, not
    /// its name — a connect error naming no device (`scp -v` shows it).
    ///
    /// Transport and name resolution only: `ProxyCommand` cannot supply an
    /// identity or a host key, so this uses keys YOU manage. For a
    /// grant-issued session with the account resolved by policy and the host
    /// key verified for you, use `roomler ssh` instead.
    Proxy {
        /// Device name (bare, <name>.roomler, or MagicDNS) or overlay address
        /// (OpenSSH passes `%h`).
        host: String,
        /// Port (OpenSSH passes `%p`).
        port: u16,
    },
    /// Collect a standard diagnostic bundle from one or two devices and
    /// print it side by side.
    ///
    /// Distinct from `diagnose`, which probes MTU/ICE from THIS host. This
    /// one runs a canned, OS-appropriate evidence set ON the target devices
    /// via Fleet RPC — adapters, routes, firewall posture, overlay carrier
    /// state, recent overlay warnings — which is the evidence set a
    /// "why is this pair on relay?" question actually needs.
    Diag {
        #[command(subcommand)]
        action: DiagAction,
    },
}

/// `roomler diag …` — remote evidence bundles over Fleet RPC.
#[derive(Debug, Subcommand)]
enum DiagAction {
    /// Bundle from one device.
    Host {
        device: String,
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Bundle from BOTH ends of a pair — the shape of the question
    /// "why can't these two reach each other directly?".
    Pair {
        a: String,
        b: String,
        #[command(flatten)]
        fmt: OutputFmt,
    },
}

/// Shared output flag for the read-only LocalAPI verbs (`status`/`peers`/
/// `flows`). `--json` emits the raw wire structs for scripting; omitted, a
/// human table is printed. Meaningless on `enroll`/`forward`, so it's flattened
/// only onto the three read verbs rather than made global.
#[derive(Debug, Args)]
struct OutputFmt {
    /// Emit raw JSON instead of a human-readable table.
    #[arg(long)]
    json: bool,
}

/// `roomler config …` — the S2 editable config surface. All verbs talk
/// to the LOCAL daemon over the LocalAPI; secrets are excluded by
/// construction, and the daemon says per key whether a change applies at
/// once or on the next restart.
#[derive(Debug, Subcommand)]
enum ConfigAction {
    /// List every editable key with its current value, type and whether a
    /// change applies live or on restart, grouped the way Settings shows them.
    Ls {
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Set one key. Value formats: `true`/`false` for switches,
    /// comma-separated CIDRs for route lists, a JSON document for the
    /// structured keys (`forward_acl`, `virtual_desktop_apps`).
    Set {
        /// Config key (as shown by `config ls`).
        key: String,
        /// The new value.
        value: String,
    },
    /// Clear one key back to its built-in default.
    Clear {
        /// Config key (as shown by `config ls`).
        key: String,
    },
}

/// FR-137 S-B2 — the one `roomler hive` verb left ([`Command::Hive`]).
#[derive(Debug, Subcommand)]
enum HiveAction {
    /// What Claude Code runs at those hooks: reads the hook's input on stdin
    /// and exits 0, printing nothing.
    #[command(hide = true)]
    Hook,
}

/// `roomler record …` — FR-85 local screen recording. Every verb talks to the
/// LOCAL daemon; `start`, `stop` and `rm` are refused unless the caller is the
/// person at the screen the daemon shows (another session must not record it).
#[derive(Debug, Subcommand)]
enum RecordAction {
    /// Start recording the screen. Answers once the recorder is encoding.
    Start {
        /// Frames per second (1–60). Default: 30.
        #[arg(long)]
        fps: Option<u32>,
        /// `auto` (hardware, then software) | `hardware` | `software`.
        #[arg(long)]
        encoder: Option<String>,
        /// Stop by itself after this many minutes. Default: 240.
        #[arg(long)]
        max_minutes: Option<u32>,
        /// Also record what the computer plays (Windows, Linux, macOS).
        #[arg(long)]
        system_audio: bool,
        /// Also record the microphone.
        #[arg(long)]
        microphone: bool,
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Stop the recording. Answers once the file is final.
    Stop {
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Whether a recording is running, and how the last one ended.
    Status {
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// The recordings folder and the recordings in it, newest first.
    Ls {
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Delete a recording (and its sidecar) by file name.
    Rm {
        /// File name, as `record ls` shows it.
        name: String,
    },
}

#[derive(Debug, Subcommand)]
enum KeepBusyAction {
    /// Whether keep busy is on, what it is doing, and who turned it on.
    Status {
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Stop keep busy on this computer.
    Off {
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Turn keep busy on, as the person at this computer. Root, SYSTEM and
    /// services are refused, so `sudo roomler keep-busy on` is, and so is a
    /// SYSTEM shell. It stays on until someone turns it off, and resumes at
    /// your next login.
    On {
        /// The pattern: circle, triangle, square, star, figure8, heart,
        /// spirograph, lissajous, rose, wave, wander (the most human),
        /// subtle (an invisible nudge every ~45 s) or shuffle.
        #[arg(long)]
        pattern: Option<String>,
        /// The pattern's size: s, m or l.
        #[arg(long)]
        size: Option<String>,
        /// slow, normal or fast.
        #[arg(long)]
        speed: Option<String>,
        /// Seconds the computer must be left alone before it resumes after
        /// someone used it (default 30).
        #[arg(long = "resume-after", value_name = "SECONDS")]
        resume_after: Option<u64>,
        /// Turn itself off after this many minutes (default: never).
        #[arg(long = "auto-off", value_name = "MINUTES")]
        auto_off: Option<u64>,
        #[command(flatten)]
        fmt: OutputFmt,
    },
}

/// `roomler rc …` — this device's own remote-control settings.
#[derive(Debug, Subcommand)]
enum RcAction {
    /// The external-access password (FR-52 gate 4) — what lets someone
    /// OUTSIDE this device's organization control it, the way TeamViewer's
    /// unattended password does.
    Password {
        #[command(subcommand)]
        action: RcPasswordAction,
    },
}

/// `roomler rc password …` — set, clear or inspect the device-held password.
///
/// The password is registered by the daemon as an OPAQUE record and is not
/// readable back, by anyone, including this CLI and including the server. There
/// is deliberately no way to set it from the dashboard: a password typed into a
/// web form has already crossed the server, which is the one thing gate 4
/// exists to prevent.
#[derive(Debug, Subcommand)]
enum RcPasswordAction {
    /// Set (or change) it. Prompted twice and never echoed.
    ///
    /// ⚠️ There is deliberately **no** `--password <value>` flag. A process's
    /// argv is readable by other local users through `/proc/<pid>/cmdline` on
    /// Linux, and it lands in shell history; a flag would make the documented
    /// way to use this command the insecure one. Unattended setup pipes the
    /// password on stdin instead.
    Set {
        /// Read the password from stdin (one line) instead of prompting, for
        /// unattended setup: `printf '%s' "$PW" | roomler rc password set --stdin`.
        /// Only the line terminator is stripped.
        #[arg(long)]
        stdin: bool,
    },
    /// Forget it — closes gate 4 on this device. Nothing outside the
    /// organization can connect afterwards, whatever the org has approved.
    Clear,
    /// What this device believes about the gates it owns: is a password set, is
    /// external access switched on, and can this build hold one at all.
    Status {
        #[command(flatten)]
        fmt: OutputFmt,
    },
}

/// `roomler route …` — declared-route management (P6). All verbs talk to
/// the LOCAL daemon over the LocalAPI; the daemon persists changes into
/// its own config and reconciles them into live flows.
#[derive(Debug, Subcommand)]
enum RouteAction {
    /// Declare a supervised route. With `--remote` it's a static forward;
    /// without, a SOCKS5 listener toward the node.
    Add {
        /// Target device id (24-hex) to reach.
        #[arg(long)]
        agent: String,
        /// Local loopback port to listen on.
        #[arg(long)]
        local: u16,
        /// Forward target `host:port` (as reachable FROM the device).
        /// Omit for a SOCKS5 route.
        #[arg(long)]
        remote: Option<String>,
        /// Transport preference: auto (default) | quic | webrtc.
        #[arg(long, value_enum, default_value_t = CliTransport::Auto)]
        transport: CliTransport,
        /// Route id (slug shown in `route ls`); generated when omitted.
        #[arg(long)]
        id: Option<String>,
        /// Declare disabled (enable later with `route enable`).
        #[arg(long)]
        disabled: bool,
    },
    /// Remove a declared route (kills its live flow, deletes it from the
    /// daemon config).
    Rm {
        /// Route id (from `route ls`).
        id: String,
    },
    /// List declared routes with their live state (pending / connecting /
    /// active / retrying / backoff / failed / disabled). `active` means the
    /// local port is bound and serving.
    Ls {
        #[command(flatten)]
        fmt: OutputFmt,
    },
    /// Enable a declared route (also clears a terminal `failed` state).
    Enable {
        /// Route id (from `route ls`).
        id: String,
    },
    /// Disable a declared route without deleting it (kills its live flow).
    Disable {
        /// Route id (from `route ls`).
        id: String,
    },
    /// Edit a declared route in place (FR-84). The daemon replaces it in
    /// ONE step: an invalid edit is refused and the old route keeps
    /// running; a valid one restarts the route with the new settings.
    Edit {
        /// Route id (from `route ls`).
        id: String,
        /// New target device id (24-hex).
        #[arg(long)]
        agent: Option<String>,
        /// New local loopback port.
        #[arg(long)]
        local: Option<u16>,
        /// New forward target `host:port` (turns a SOCKS5 route into a forward).
        #[arg(long, conflicts_with = "socks5")]
        remote: Option<String>,
        /// Make it a SOCKS5 route (drops the forward target).
        #[arg(long)]
        socks5: bool,
        /// New transport preference: auto | quic | webrtc.
        #[arg(long, value_enum)]
        transport: Option<CliTransport>,
    },
}

/// Which binary is hosting this command surface.
///
/// Only `self-update` branches on it today (see that arm), but it is the
/// honest place to hang any future "the daemon owns this concern" divergence
/// rather than sniffing argv[0] or an env var.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The standalone `roomler` binary on a tunnel-only host.
    Standalone,
    /// Dispatched from `roomlerd cli` on a daemon host.
    EmbeddedInDaemon,
}

/// FR-84 D3 — the `roomlerd` binary `roomler restart` runs `service start`
/// with, when bringing the daemon back is the caller's job (the Windows
/// Scheduled Task). Embedded in the daemon — `roomlerd cli`, which is what the
/// installed `roomler` shim re-execs — that is this very executable;
/// standalone, a sibling, else whatever `roomlerd` PATH finds.
fn daemon_exe(origin: Origin) -> Option<PathBuf> {
    let me = std::env::current_exe().ok();
    if origin == Origin::EmbeddedInDaemon {
        return me;
    }
    let name = if cfg!(windows) {
        "roomlerd.exe"
    } else {
        "roomlerd"
    };
    if let Some(sibling) = me
        .as_deref()
        .and_then(std::path::Path::parent)
        .map(|dir| dir.join(name))
        .filter(|p| p.is_file())
    {
        return Some(sibling);
    }
    Some(PathBuf::from(name))
}

/// The CLI's log subscriber: `env_filter`, then #3656's cap
/// (`upgrade_auth::may_log`). tungstenite writes the tunnel token's upgrade
/// request at TRACE, `Authorization` header included, and no `RUST_LOG` may
/// reach those lines. An embedded `roomlerd cli` logs through this subscriber
/// too: it runs before the daemon would set up its own log. #3938: the lines go
/// into `writer`, coloured only when `colour` says so ([`stdout_colour`]).
#[expect(
    clippy::disallowed_methods,
    reason = "the CLI's console: its colour is the caller's, from stdout_colour (root clippy.toml, #3938)"
)]
fn log_subscriber<W>(
    env_filter: tracing_subscriber::EnvFilter,
    writer: W,
    colour: bool,
) -> impl tracing::Subscriber + Send + Sync + 'static
where
    W: for<'w> tracing_subscriber::fmt::MakeWriter<'w> + Send + Sync + 'static,
{
    use tracing_subscriber::layer::SubscriberExt;
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_writer(writer)
        .with_ansi(colour)
        .finish()
        .with(tracing_subscriber::filter::filter_fn(
            roomler_ai_remote_control::upgrade_auth::may_log,
        ))
}

/// #4639 — what a write to a closed pipe or socket does to this process:
/// SIGPIPE's disposition, which is the whole process's. [`run_from`] sets it
/// for the command it runs ([`Command::on_broken_pipe`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnBrokenPipe {
    /// SIGPIPE at its default: the write ends the process, quietly, as a Unix
    /// CLI ends. Rust starts with it ignored, and then `roomler peers | head`
    /// panics with "failed printing to stdout: Broken pipe" the moment `head`
    /// closes the pipe (field-hit at rc.368, through `roomlerd cli`).
    EndQuietly,
    /// SIGPIPE ignored, as Rust starts: the write hands EPIPE back, and the
    /// command ends by its own path. A command that talks to the server from
    /// this process needs it, because on Linux a socket written with `writev`,
    /// which takes no `MSG_NOSIGNAL`, raises the signal once the server has
    /// closed it. rustls writes every TLS record that way, so under the
    /// default a write to a socket the server had already closed ended
    /// `roomler forward` by the signal (141 through the shim) before it read
    /// the refusal that ends it with 7 (#4639). hyper writes a plaintext
    /// request that way too (#4707). Under it `println!` panics on a stdout
    /// whose reader has gone, so a command that prints says its lines with
    /// `say!`.
    ReturnError,
}

impl OnBrokenPipe {
    /// Make this the process's SIGPIPE disposition. Nothing off Unix, which
    /// has no SIGPIPE.
    fn apply(self) {
        #[cfg(unix)]
        {
            let disposition = match self {
                OnBrokenPipe::EndQuietly => libc::SIG_DFL,
                OnBrokenPipe::ReturnError => libc::SIG_IGN,
            };
            // SAFETY: SIG_DFL and SIG_IGN install no handler, so no code of
            // ours ever runs in a signal's context.
            unsafe {
                libc::signal(libc::SIGPIPE, disposition);
            }
        }
    }
}

impl Command {
    /// #4639, #4707 — what a write to a closed peer does while this command
    /// runs ([`OnBrokenPipe`]). Every command and subcommand is named, with no
    /// wildcard, so a new one says which it is. The four that talk to the
    /// server from this process keep SIGPIPE ignored.
    ///
    /// `forward` and `socks5` run their tunnel in this process: the control
    /// socket, the data plane and the local listener live as long as it does,
    /// and the command ends by its own path (a refusal that cannot heal exits
    /// 7, [`forward::REFUSED_EXIT_CODE`]). With `--daemon` each is one LocalAPI
    /// request. `enroll` makes its request here and says what failed when the
    /// server closes mid-request: hyper writes a plaintext request, a loopback
    /// enrollment's, with `writev`; over TLS, native-tls writes with
    /// `send(MSG_NOSIGNAL)` (`SO_NOSIGPIPE` on macOS), and rustls, reqwest
    /// 0.13's default, would write every record with `writev`. `self-update`
    /// makes its requests the same way, plaintext to a loopback server or
    /// under the lab's `allow_plaintext_server`. The two say their lines with
    /// `say!`, which drops a line whose reader has gone, and `self-update`'s
    /// install says dpkg's lines by the same rule where a stream is not a
    /// terminal (`update::run_to_its_end`), so that the reader's going never
    /// cuts dpkg, whose SIGPIPE is at its default. Every other command
    /// prints and exits. `proxy` holds a TCP socket, but writes it with
    /// `send(MSG_NOSIGNAL)` (tokio's `copy`), and its stdout is `ssh`'s pipe,
    /// whose close is the end it should have; each of `restart`'s polls
    /// across the daemon's restart is one request.
    fn on_broken_pipe(&self) -> OnBrokenPipe {
        use OnBrokenPipe::{EndQuietly, ReturnError};
        match self {
            Command::Forward { daemon, .. } | Command::Socks5 { daemon, .. } => {
                if *daemon {
                    EndQuietly
                } else {
                    ReturnError
                }
            }
            Command::Enroll { .. } | Command::SelfUpdate { .. } => ReturnError,
            Command::Kill { .. }
            | Command::Route {
                action:
                    RouteAction::Add { .. }
                    | RouteAction::Rm { .. }
                    | RouteAction::Ls { .. }
                    | RouteAction::Enable { .. }
                    | RouteAction::Disable { .. }
                    | RouteAction::Edit { .. },
            }
            | Command::Run {}
            | Command::Diagnose { .. }
            | Command::Status { .. }
            | Command::Logs { .. }
            | Command::Peers { .. }
            | Command::Devices { .. }
            | Command::Why { .. }
            | Command::Netcheck { .. }
            | Command::Flows { .. }
            | Command::Rename { .. }
            | Command::Config {
                action:
                    ConfigAction::Ls { .. } | ConfigAction::Set { .. } | ConfigAction::Clear { .. },
            }
            | Command::Record {
                action:
                    RecordAction::Start { .. }
                    | RecordAction::Stop { .. }
                    | RecordAction::Status { .. }
                    | RecordAction::Ls { .. }
                    | RecordAction::Rm { .. },
            }
            | Command::KeepBusy {
                action:
                    KeepBusyAction::Status { .. }
                    | KeepBusyAction::Off { .. }
                    | KeepBusyAction::On { .. },
            }
            | Command::Hive {
                action: HiveAction::Hook,
            }
            | Command::Restart { .. }
            | Command::Rc {
                action:
                    RcAction::Password {
                        action:
                            RcPasswordAction::Set { .. }
                            | RcPasswordAction::Clear
                            | RcPasswordAction::Status { .. },
                    },
            }
            | Command::Ping { .. }
            | Command::Exec { .. }
            | Command::Ssh { .. }
            | Command::Proxy { .. }
            | Command::Diag {
                action: DiagAction::Host { .. } | DiagAction::Pair { .. },
            } => EndQuietly,
        }
    }
}

/// #4639 — the CLI's log on Unix: this process's stdout, where a line that
/// meets a reader who has gone (EPIPE) is dropped. Under
/// [`OnBrokenPipe::ReturnError`] the write hands EPIPE back, and
/// tracing-subscriber reports a failed write with `eprintln!`, which panics
/// when stderr is the same closed pipe (`roomler forward … 2>&1 | head`).
/// Dropped, the line costs a forward nothing, and it serves on. Under
/// [`OnBrokenPipe::EndQuietly`] the write ends the process before it returns,
/// as before.
#[cfg(unix)]
struct LogStdout;

#[cfg(unix)]
impl std::io::Write for LogStdout {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        unless_epipe(
            std::io::Write::write(&mut std::io::stdout(), buf),
            buf.len(),
        )
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        unless_epipe(std::io::Write::write_all(&mut std::io::stdout(), buf), ())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        unless_epipe(std::io::Write::flush(&mut std::io::stdout()), ())
    }
}

/// `written`, or `dropped` when the write met a reader who has gone: EPIPE on
/// Unix, and on Windows a closed pipe's `ERROR_NO_DATA`, which std reads as
/// `BrokenPipe` too.
fn unless_epipe<T>(written: std::io::Result<T>, dropped: T) -> std::io::Result<T> {
    match written {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(dropped),
        written => written,
    }
}

/// #4707 — `println!` for a command that keeps SIGPIPE ignored
/// ([`OnBrokenPipe::ReturnError`]) and prints: `enroll` and `self-update`,
/// through `say!`. There `println!` panics on a stdout whose reader has gone
/// ("failed printing to stdout"), as it does on Windows, which has no
/// SIGPIPE. Here such a line is dropped, by [`unless_epipe`]'s rule, and the
/// command goes on with its work, its status saying whether it did it. Any
/// other failure to write is the command's error, where `println!` panicked.
/// The line is formatted first and goes out in one `write_all`
/// ([`write_line`]).
pub(crate) fn print_line(line: std::fmt::Arguments<'_>) -> Result<()> {
    let mut text = line.to_string();
    text.push('\n');
    write_line(&mut std::io::stdout().lock(), text.as_bytes()).context("writing to stdout")
}

/// #4707 — `line` written whole on `out` and flushed, or dropped when its
/// reader has gone, by [`unless_epipe`]'s rule; any other failure is
/// returned. [`print_line`] writes with it, and so does `self-update`'s
/// install for each line dpkg writes, on this process's stdout or stderr,
/// where that is not a terminal (`update::run_to_its_end`). The flush:
/// stdout holds a line with no newline until one comes.
pub(crate) fn write_line(out: &mut impl std::io::Write, line: &[u8]) -> std::io::Result<()> {
    unless_epipe(out.write_all(line).and_then(|()| out.flush()), ())
}

/// [`print_line`] in `println!`'s form: each line keeps its format string,
/// inline captures and all, and gains only the `?`, as in
/// `say!("Updated to {latest_ver}.")?`.
macro_rules! say {
    ($($arg:tt)*) => {
        $crate::cli::print_line(format_args!($($arg)*))
    };
}
pub(crate) use say;

/// Entry point for the standalone `roomler` binary — parses the process's
/// own argv.
pub async fn run() -> Result<()> {
    run_from(std::env::args_os(), Origin::Standalone).await
}

/// Entry point for an EMBEDDED caller (P3e lever D): `roomlerd cli -- <args>`
/// dispatches here so a daemon host ships ONE copy of this CLI's code instead
/// of a second 22 MiB binary that is ~92 % the same crates. `args` follows the
/// usual convention — element 0 is the program name.
///
/// Logging init is `try_init`, not `init`, which PANICS on a second install.
/// `roomlerd` dispatches its embedded caller here before its own
/// `logging::init` (`embedded_cli_args` in its `app.rs`), so in both callers
/// this is the first install today; an `Err` would mean "someone else already
/// set logging up", which is right for both.
pub async fn run_from<I, T>(args: I, origin: Origin) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    // The normal Unix CLI contract until the command says otherwise below: a
    // write to a closed pipe ends the process quietly
    // ([`OnBrokenPipe::EndQuietly`]), parsing included (clap's help and usage).
    // Every command keeps it but the four that talk to the server from this
    // process, which keep SIGPIPE ignored ([`OnBrokenPipe::ReturnError`]):
    // `forward` and `socks5` without `--daemon`, `enroll` and `self-update`.
    // For BOTH callers: this entry is only ever a CLI invocation (the daemon's
    // `run` path never comes through here), so the process-wide disposition is
    // exactly scoped.
    OnBrokenPipe::EndQuietly.apply();

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    #[cfg(unix)]
    let log_writer = || LogStdout;
    #[cfg(not(unix))]
    let log_writer = std::io::stdout;
    let _ = tracing_subscriber::util::SubscriberInitExt::try_init(log_subscriber(
        env_filter,
        log_writer,
        stdout_colour(), // #3938: a terminal, and NO_COLOR unset or empty
    ));

    let cli = Cli::parse_from(args);
    // #4639, #4707 — the command's own: `forward` and `socks5` without
    // `--daemon`, `enroll` and `self-update` keep SIGPIPE ignored.
    cli.command.on_broken_pipe().apply();
    match cli.command {
        Command::Enroll {
            server,
            token,
            name,
        } => enroll_cmd(cli.config, server, token, name).await,
        Command::Forward {
            agent,
            local,
            remote,
            transport,
            daemon,
            start_transport,
        } => {
            if daemon {
                // Thin-client path: hand it to the local daemon over the
                // LocalAPI (no config/token — the pipe ACL is the boundary).
                // FR-86 P2 — the start-transport lever is a word ("" = none).
                localclient::create_forward(
                    &agent,
                    local,
                    &remote,
                    transport.as_word(),
                    start_transport.map(CliTransport::as_word).unwrap_or(""),
                )
                .await
            } else {
                if start_transport.is_some() {
                    anyhow::bail!(
                        "--start-transport requires --daemon (it is a daemon re-upgrade test lever)"
                    );
                }
                let mut cfg = config::load(cli.config.clone()).context("loading tunnel config")?;
                // FR-103 — renew a token that is due before dialling with it.
                crate::credential::renew_if_due(&mut cfg, cli.config.as_deref()).await;
                forward::run(cfg, &agent, local, &remote, transport.into()).await
            }
        }
        Command::Socks5 {
            agent,
            local,
            transport,
            daemon,
        } => {
            if daemon {
                let node = agent.context(
                    "--daemon socks5 requires --agent (daemon mesh mode is a later slice)",
                )?;
                localclient::create_socks5(&node, local, transport.as_word()).await
            } else {
                let mut cfg = config::load(cli.config.clone()).context("loading tunnel config")?;
                // FR-103 — renew a token that is due before dialling with it.
                crate::credential::renew_if_due(&mut cfg, cli.config.as_deref()).await;
                let transport = transport.into();
                match agent {
                    Some(agent) => forward::run_socks5(cfg, &agent, local, transport).await,
                    None => mesh::run_mesh(cfg, local, transport).await,
                }
            }
        }
        Command::Kill { id } => localclient::kill(&id).await,
        Command::Route { action } => match action {
            RouteAction::Add {
                agent,
                local,
                remote,
                transport,
                id,
                disabled,
            } => {
                localclient::route_add(
                    id.unwrap_or_default(),
                    &agent,
                    local,
                    remote,
                    transport.as_word(),
                    !disabled,
                )
                .await
            }
            RouteAction::Rm { id } => localclient::route_rm(&id).await,
            RouteAction::Ls { fmt } => localclient::route_ls(fmt.json).await,
            RouteAction::Enable { id } => localclient::route_set_enabled(&id, true).await,
            RouteAction::Disable { id } => localclient::route_set_enabled(&id, false).await,
            RouteAction::Edit {
                id,
                agent,
                local,
                remote,
                socks5,
                transport,
            } => {
                localclient::route_edit(localclient::RouteEdit {
                    id,
                    agent,
                    local,
                    remote,
                    socks5,
                    transport: transport.map(CliTransport::as_word),
                })
                .await
            }
        },
        Command::Run {} => bail!(
            "`run` was superseded by daemon-supervised declared routes — use `route add` \
             (persisted in the daemon config, restarts with the daemon)"
        ),
        Command::Diagnose { agent } => {
            bail!("T3: diagnose not yet wired (--agent {:?})", agent);
        }
        Command::SelfUpdate { check } => {
            // "One updater per role" (see CLAUDE.md, P4c-2): tunnel-ONLY hosts
            // self-update this binary; daemon hosts get the whole node stack
            // refreshed by the MSI. Before P3e lever D that distinction was
            // only a convention — a daemon host running `roomler self-update`
            // would happily overwrite the MSI-owned roomler.exe out from under
            // the installer. Now it would ALSO swap the 150 KB shim for a
            // 22 MiB standalone CLI, silently undoing the lever. Refuse, and
            // name the right updater instead.
            if origin == Origin::EmbeddedInDaemon {
                bail!(
                    "`self-update` is not available on a daemon host — this `roomler` is a shim \
                     over the installed daemon, and the MSI updates the whole node stack \
                     (daemon + CLI + desktop companion) as a unit.\n\
                     Update with:  roomlerd self-update"
                );
            }
            let cfg = update::config_for_self_update(cli.config)?;
            update::self_update(&cfg, check).await
        }
        // Read-only LocalAPI verbs: no config/token — talk straight to the
        // local daemon over its ACL-gated pipe/socket.
        Command::Status { fmt } => localclient::status(fmt.json).await,
        Command::Logs {
            source,
            max_bytes,
            grep,
            lines,
            fmt,
        } => localclient::logs(source, max_bytes, grep, lines, fmt.json).await,
        Command::Peers {
            org,
            display_name,
            names,
            fmt,
        } => {
            localclient::peers(localclient::PeersArgs {
                org,
                display_name,
                names,
                json: fmt.json,
            })
            .await
        }
        Command::Devices {
            org,
            q,
            sort,
            desc,
            page,
            per_page,
            fmt,
        } => {
            localclient::devices(localclient::DevicesArgs {
                org,
                q,
                sort,
                desc,
                page,
                per_page,
                json: fmt.json,
            })
            .await
        }
        Command::Why { peer, fmt } => localclient::why(&peer, fmt.json).await,
        Command::Netcheck { fmt } => localclient::netcheck(fmt.json).await,
        Command::Flows { fmt } => localclient::flows(fmt.json).await,
        Command::Rename { name } => localclient::rename(&name).await,
        Command::Config { action } => match action {
            ConfigAction::Ls { fmt } => localclient::config_ls(fmt.json).await,
            ConfigAction::Set { key, value } => localclient::config_set(&key, Some(&value)).await,
            ConfigAction::Clear { key } => localclient::config_set(&key, None).await,
        },
        // FR-137 S-B2 — take the hook's input and succeed, so no session's
        // start, stop or end fails on a hook this build no longer serves.
        Command::Hive {
            action: HiveAction::Hook,
        } => {
            use std::io::Read as _;
            let _ = std::io::stdin()
                .take(1024 * 1024)
                .read_to_end(&mut Vec::new());
            Ok(())
        }
        Command::Record { action } => match action {
            RecordAction::Start {
                fps,
                encoder,
                max_minutes,
                system_audio,
                microphone,
                fmt,
            } => {
                localclient::record_start(
                    fps,
                    encoder,
                    max_minutes,
                    system_audio,
                    microphone,
                    fmt.json,
                )
                .await
            }
            RecordAction::Stop { fmt } => localclient::record_stop(fmt.json).await,
            RecordAction::Status { fmt } => localclient::record_status(fmt.json).await,
            RecordAction::Ls { fmt } => localclient::recordings_ls(fmt.json).await,
            RecordAction::Rm { name } => localclient::recording_rm(&name).await,
        },
        Command::KeepBusy { action } => match action {
            KeepBusyAction::Status { fmt } => localclient::keep_busy_status(fmt.json).await,
            KeepBusyAction::Off { fmt } => localclient::keep_busy_off(fmt.json).await,
            KeepBusyAction::On {
                pattern,
                size,
                speed,
                resume_after,
                auto_off,
                fmt,
            } => {
                localclient::keep_busy_on(
                    localclient::KeepBusyStart {
                        pattern,
                        size,
                        speed,
                        resume_after_s: resume_after,
                        auto_off_min: auto_off,
                    },
                    fmt.json,
                )
                .await
            }
        },
        Command::Restart { reason, no_wait } => {
            localclient::restart(&reason, no_wait, daemon_exe(origin)).await
        }
        Command::Rc { action } => match action {
            RcAction::Password { action } => match action {
                RcPasswordAction::Set { stdin } => localclient::rc_password_set(stdin).await,
                RcPasswordAction::Clear => localclient::rc_password_clear().await,
                RcPasswordAction::Status { fmt } => localclient::rc_password_status(fmt.json).await,
            },
        },
        Command::Ping {
            target,
            timeout_ms,
            prefer_v6,
            fmt,
        } => localclient::ping(&target, timeout_ms, prefer_v6, fmt.json).await,
        Command::Exec {
            device,
            shell,
            timeout,
            fmt,
            command,
        } => {
            localclient::exec(
                &device,
                &shell,
                &command.join(" "),
                timeout.saturating_mul(1000),
                fmt.json,
            )
            .await
        }
        Command::Ssh {
            device,
            session_secs,
            args,
        } => {
            // Mirror ssh's own exit status, the same way `exec` mirrors the
            // remote command's — so `roomler ssh box -- false` composes in a
            // script instead of always looking successful.
            match crate::sshcmd::run(&device, session_secs, &args).await? {
                0 => Ok(()),
                code => std::process::exit(code),
            }
        }
        Command::Proxy { host, port } => crate::sshcmd::proxy(&host, port).await,
        Command::Diag { action } => match action {
            DiagAction::Host { device, fmt } => localclient::diag_bundle(&[device], fmt.json).await,
            DiagAction::Pair { a, b, fmt } => localclient::diag_bundle(&[a, b], fmt.json).await,
        },
    }
}

/// `roomler enroll` — exchange a tunnel-enrollment JWT for a
/// long-lived `TunnelClient` JWT via the server, then persist server
/// URL + token to the local config file.
async fn enroll_cmd(
    cfg_path: Option<PathBuf>,
    server_url: String,
    enrollment_token: String,
    machine_name: String,
) -> Result<()> {
    enroll_cmd_within(cfg_path, server_url, enrollment_token, machine_name, ENROLL).await
}

/// #4869 — [`enroll_cmd`] with `bound` for its request: [`ENROLL`], or a
/// test's.
async fn enroll_cmd_within(
    cfg_path: Option<PathBuf>,
    server_url: String,
    enrollment_token: String,
    machine_name: String,
    bound: roomler_node_core::http::Bound,
) -> Result<()> {
    // FR-101 P1b — the enrollment token travels over TLS, as the agent's does:
    // a remote `http://` URL is posted to, and saved, as `https://`.
    let server_url = config::enrollment_server_url(&server_url);
    let enroll_url = format!("{server_url}/api/tunnel-client/enroll");
    // A URL that does not parse ends the command here, before an id is read
    // or made: an id file is kept only for a request that can be sent.
    reqwest::Url::parse(&enroll_url).with_context(|| format!("POST {enroll_url}"))?;
    // FR-159 D6 — the config is written where it is used, once a Windows
    // config left in the old place has moved; the id is kept beside the
    // config's own place, which on Windows is the local app-data folder even
    // while a move that failed leaves the config in the old one.
    let (cfg_path, id_home) = match cfg_path {
        Some(path) => (path.clone(), path),
        None => (
            config::settled_config_path()?,
            config::default_config_path()?,
        ),
    };
    let before = config::read_file(&cfg_path);
    let ids = crate::identity::enroll_ids(&id_home, &machine_name);
    for note in &ids.notes {
        say!("{note}")?;
    }
    let body = enroll_body(&enrollment_token, &machine_name, &ids);
    let parsed = enroll_request(&enroll_url, &body, bound)
        .await
        .map_err(late_enrollment)?;
    let sent_id = ids.instance_id.is_some();
    if let Some(line) = crate::identity::keyed_note(sent_id, parsed.keyed_by.as_deref()) {
        say!("{line}")?;
    }
    if let Some(row) = &parsed.tunnel_client_id
        && let Some(line) = crate::identity::left_behind(
            ids.made_new,
            parsed.keyed_by.as_deref(),
            before.as_ref(),
            row,
        )
    {
        say!("{line}")?;
    }

    let cfg = config::TunnelConfig {
        server_url,
        tunnel_client_token: parsed.tunnel_client_token,
        machine_name,
        allow_plaintext_server: false,
    };
    let path = config::save(&cfg, Some(&cfg_path)).context("saving tunnel config")?;
    say!("Enrolled. Config written to {}", path.display())?;
    Ok(())
}

/// The server's answer to `POST /api/tunnel-client/enroll`.
#[derive(serde::Deserialize)]
struct EnrollResponse {
    tunnel_client_token: String,
    #[serde(default)]
    tunnel_client_id: Option<String>,
    /// FR-159 — `instance_id` or `machine_id`; absent from an older
    /// server, and from the answer to a request without an `instance_id`.
    #[serde(default)]
    keyed_by: Option<String>,
}

/// #4869 — the bound of `roomler enroll`'s request: 60 s for the whole and 30
/// s to connect, the bound of every other enrollment (#4815, #4865). The
/// tunnel client's is the same exchange on its own route, so it is the same
/// `const`. Before it the request had no bound at all, and a network that
/// accepted the connection and never answered left `roomler enroll` waiting
/// with no message.
const ENROLL: roomler_node_core::http::Bound = roomler_node_core::enrollment::ENROLL;

/// #4869 — `POST {enroll_url}` with `body`, on a client from the one builder
/// (`roomler_node_core::http::builder`) with `bound`: the server's answer, its
/// refusal, or why there is none.
async fn enroll_request(
    enroll_url: &str,
    body: &serde_json::Value,
    bound: roomler_node_core::http::Bound,
) -> Result<EnrollResponse> {
    let client = roomler_node_core::http::builder(bound)
        .build()
        .context("build http client")?;
    let resp = client
        .post(enroll_url)
        .json(body)
        .send()
        .await
        .with_context(|| format!("POST {enroll_url}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!("enrollment failed (HTTP {status}): {body}");
    }
    resp.json().await.context("parsing enrollment response")
}

/// #4869 — what `roomler enroll` says when its request ran out of its bound:
/// the server did not answer in time, and what to do next.
const LATE: &str = "the server did not answer in time. Check this computer's network or proxy, \
                    then run `roomler enroll` again.";

/// #4815's sentence, in `roomler enroll`'s terms: what a request that was
/// sent before the time ran out adds. The token is single-use, and the server
/// may have spent it and lost its answer; nothing here can tell.
const SPENT: &str = "The server may have used the enrollment token before its answer was lost: \
                     if `roomler enroll` then says the token was already used, get a new one \
                     and run it again.";

/// #4869 — `err`, a failed enrollment, with words on top when it ran out of
/// its bound (`roomler_node_core::http::RanOut::of`): [`LATE`], and [`SPENT`]
/// when the request was sent before the time ran out. A request that ran out
/// in its connect phase sent nothing, and says nothing of the token. Any
/// other failure (a refusal, a refused connection, a name that does not
/// resolve) comes back as it was.
fn late_enrollment(err: anyhow::Error) -> anyhow::Error {
    use roomler_node_core::http::RanOut;
    match RanOut::of(&err) {
        Some(RanOut::Connecting) => err.context(LATE),
        Some(RanOut::Sent) => err.context(format!("{LATE} {SPENT}")),
        None => err,
    }
}

/// The body of `POST /api/tunnel-client/enroll`: today's fields, and FR-159's
/// `instance_id` when the client has one.
fn enroll_body(
    enrollment_token: &str,
    machine_name: &str,
    ids: &crate::identity::EnrollIds,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "enrollment_token": enrollment_token,
        "machine_name": machine_name,
        "machine_id": ids.machine_id,
        // The server's TunnelEnrollRequest requires `os` (OsKind,
        // snake_case) + `client_version`. `std::env::consts::OS` already
        // yields the exact wire values ("windows" / "linux" / "macos").
        // Without these the enroll fails with HTTP 422 "missing field".
        "os": std::env::consts::OS,
        "client_version": env!("CARGO_PKG_VERSION"),
    });
    if let Some(instance_id) = &ids.instance_id {
        body["instance_id"] = serde_json::Value::from(instance_id.as_str());
    }
    body
}

/// FR-159 D2 — the request's `machine_id`, the legacy hash: `machine_name`
/// and the host variable, hashed as every client before FR-159 hashed them.
/// A row enrolled before FR-159 is found by it, so it stays byte for byte,
/// and it reads its two variables here, by design ([`hostname_lossy`]).
/// [`crate::identity::enroll_ids`] calls it for `roomler enroll` and the
/// setup wizard both.
pub(crate) fn derive_machine_id(machine_name: &str) -> String {
    legacy_machine_id(
        machine_name,
        &hostname_lossy(),
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// The legacy hash of its four inputs: the lowercase hex of the first 16
/// bytes of SHA-256(name, 0, host, 0, OS, 0, architecture).
pub(crate) fn legacy_machine_id(
    machine_name: &str,
    hostname: &str,
    os: &str,
    arch: &str,
) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(machine_name.as_bytes());
    h.update(b"\0");
    h.update(hostname.as_bytes());
    h.update(b"\0");
    h.update(os.as_bytes());
    h.update(b"\0");
    h.update(arch.as_bytes());
    let digest = h.finalize();
    hex::encode(&digest[..16])
}

fn hostname_lossy() -> String {
    #[cfg(unix)]
    {
        std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string())
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_string())
    }
    #[cfg(not(any(unix, windows)))]
    {
        "unknown".to_string()
    }
}

/// #3938 — whether the CLI's log lines are coloured: only when stdout is a
/// terminal and `NO_COLOR` is unset or empty. A script that captures `roomler`
/// or `roomlerd cli`, or a pipe into `grep`, gets plain text, with the same
/// words, levels, targets and fields.
///
/// The same rule, word for word, lives in three other homes, each with this
/// table test: the server (`crates/api/src/logging.rs`), the daemon, companion
/// and Setup wizard (`roomler_node_core::logging::colour`,
/// `crates/agent-core/src/logging.rs`) and the DERP relay
/// (`crates/derp-relay/src/main.rs`). The CLI does not depend on
/// `roomler-node-core`, and its other Roomler crates (tunnel-core, the wire
/// crate) are no home for a console rule, so it keeps this copy.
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// #3656 — no `RUST_LOG` writes the tunnel token's upgrade request, and
    /// everything else keeps what the spec gives it.
    #[test]
    fn no_rust_log_writes_the_upgrade_request() {
        use tracing::Level;
        let trace = tracing_subscriber::EnvFilter::new("trace");
        let dispatch = tracing::Dispatch::new(log_subscriber(trace, std::io::stdout, false));
        roomler_log_capture::with_dispatch(&dispatch, || {
            assert!(!tracing::enabled!(
                target: "tungstenite::handshake::client",
                Level::TRACE
            ));
            assert!(tracing::enabled!(
                target: "tungstenite::handshake::client",
                Level::DEBUG
            ));
            assert!(tracing::enabled!(target: "roomler_cli::forward", Level::TRACE));
        });
    }

    #[test]
    fn parses_forward() {
        let cli = Cli::try_parse_from([
            "roomler",
            "forward",
            "--agent",
            "507f1f77bcf86cd799439011",
            "--local",
            "5432",
            "--remote",
            "10.0.0.5:5432",
        ])
        .unwrap();
        match cli.command {
            Command::Forward {
                agent,
                local,
                remote,
                transport,
                daemon,
                start_transport,
            } => {
                assert_eq!(agent, "507f1f77bcf86cd799439011");
                assert_eq!(local, 5432);
                assert_eq!(remote, "10.0.0.5:5432");
                // No --transport given → default is auto (prefer QUIC,
                // fall back to WebRTC on setup failure).
                assert_eq!(transport, CliTransport::Auto);
                // No --daemon → in-process standalone (the current default).
                assert!(!daemon);
                // No --start-transport → no FR-86 P2 first-session override.
                assert_eq!(start_transport, None);
            }
            other => panic!("expected Forward, got {other:?}"),
        }
    }

    #[test]
    fn parses_forward_transport_quic() {
        let cli = Cli::try_parse_from([
            "roomler",
            "forward",
            "--agent",
            "507f1f77bcf86cd799439011",
            "--local",
            "5432",
            "--remote",
            "10.0.0.5:5432",
            "--transport",
            "quic",
        ])
        .unwrap();
        match cli.command {
            Command::Forward { transport, .. } => {
                assert_eq!(transport, CliTransport::Quic);
            }
            other => panic!("expected Forward, got {other:?}"),
        }
    }

    #[test]
    fn parses_forward_transport_auto() {
        let cli = Cli::try_parse_from([
            "roomler",
            "forward",
            "--agent",
            "507f1f77bcf86cd799439011",
            "--local",
            "5432",
            "--remote",
            "10.0.0.5:5432",
            "--transport",
            "auto",
        ])
        .unwrap();
        match cli.command {
            Command::Forward { transport, .. } => {
                assert_eq!(transport, CliTransport::Auto);
            }
            other => panic!("expected Forward, got {other:?}"),
        }
    }

    #[test]
    fn parses_socks5() {
        let cli = Cli::try_parse_from([
            "roomler",
            "socks5",
            "--agent",
            "507f1f77bcf86cd799439011",
            "--local",
            "1080",
        ])
        .unwrap();
        match cli.command {
            Command::Socks5 {
                agent,
                local,
                transport,
                daemon,
            } => {
                assert_eq!(agent.as_deref(), Some("507f1f77bcf86cd799439011"));
                assert_eq!(local, 1080);
                assert_eq!(transport, CliTransport::Auto);
                assert!(!daemon);
            }
            other => panic!("expected Socks5, got {other:?}"),
        }
    }

    #[test]
    fn parses_socks5_mesh_without_agent() {
        let cli = Cli::try_parse_from(["roomler", "socks5", "--local", "1080"]).unwrap();
        match cli.command {
            Command::Socks5 { agent, local, .. } => {
                assert_eq!(agent, None); // mesh mode
                assert_eq!(local, 1080);
            }
            other => panic!("expected Socks5, got {other:?}"),
        }
    }

    #[test]
    fn parses_forward_daemon_flag() {
        let cli = Cli::try_parse_from([
            "roomler",
            "forward",
            "--agent",
            "507f1f77bcf86cd799439011",
            "--local",
            "5432",
            "--remote",
            "10.0.0.5:5432",
            "--daemon",
        ])
        .unwrap();
        match cli.command {
            Command::Forward { daemon, .. } => assert!(daemon),
            other => panic!("expected Forward, got {other:?}"),
        }
    }

    #[test]
    fn parses_kill_verb() {
        let cli = Cli::try_parse_from(["roomler", "kill", "fl-7"]).unwrap();
        match cli.command {
            Command::Kill { id } => assert_eq!(id, "fl-7"),
            other => panic!("expected Kill, got {other:?}"),
        }
    }

    #[test]
    fn transport_as_word_matches_localapi_wire() {
        assert_eq!(CliTransport::Auto.as_word(), "auto");
        assert_eq!(CliTransport::Quic.as_word(), "quic");
        assert_eq!(CliTransport::Webrtc.as_word(), "webrtc");
    }

    #[test]
    fn parses_enroll() {
        let cli = Cli::try_parse_from([
            "roomler",
            "enroll",
            "--server",
            "https://roomler.ai",
            "--token",
            "eyJhbGciOiJIUzI1NiJ9.payload.sig",
            "--name",
            "example-laptop",
        ])
        .unwrap();
        match cli.command {
            Command::Enroll {
                server,
                token,
                name,
            } => {
                assert_eq!(server, "https://roomler.ai");
                assert_eq!(token, "eyJhbGciOiJIUzI1NiJ9.payload.sig");
                assert_eq!(name, "example-laptop");
            }
            other => panic!("expected Enroll, got {other:?}"),
        }
    }

    #[test]
    fn derive_machine_id_is_deterministic() {
        let a = derive_machine_id("test-name");
        let b = derive_machine_id("test-name");
        assert_eq!(a, b);
        assert_eq!(a.len(), 32); // 16 bytes hex-encoded
    }

    #[test]
    fn derive_machine_id_changes_with_name() {
        assert_ne!(derive_machine_id("a"), derive_machine_id("b"));
    }

    /// FR-159 D2 — a row enrolled before FR-159 is found by this hash, so it
    /// is master's, byte for byte. The values were computed outside Rust from
    /// master's derivation: SHA-256(name, 0, host, 0, OS, 0, architecture),
    /// the first 16 bytes as lowercase hex.
    #[test]
    fn the_legacy_machine_id_is_masters_byte_for_byte() {
        for (name, host, os, arch, pinned) in [
            (
                "example-laptop",
                "unknown",
                "linux",
                "x86_64",
                "354078cd44cc3ef2bd80efb71dd931c9",
            ),
            (
                "example-laptop",
                "BUILD-HOST",
                "windows",
                "x86_64",
                "6eee5a9f0bcd1e6e0e526748bbbe2fde",
            ),
            (
                "work mac",
                "unknown",
                "macos",
                "aarch64",
                "8d9c4369e34bd6ddbe07cb2acde7b5f8",
            ),
            (
                "",
                "",
                "linux",
                "x86_64",
                "8b46c114aa184e515e34f15f51ea318b",
            ),
        ] {
            assert_eq!(
                legacy_machine_id(name, host, os, arch),
                pinned,
                "{name:?} on {host:?}"
            );
        }
    }

    /// FR-159 — the request carries both ids when the client has its own,
    /// and today's request when it has none.
    #[test]
    fn the_enroll_request_carries_the_instance_id_when_there_is_one() {
        let mut ids = crate::identity::EnrollIds {
            machine_id: "354078cd44cc3ef2bd80efb71dd931c9".to_string(),
            instance_id: Some("0123456789abcdef0123456789abcdef".to_string()),
            made_new: true,
            notes: Vec::new(),
        };
        let body = enroll_body("t", "example-laptop", &ids);
        assert_eq!(body["machine_id"], "354078cd44cc3ef2bd80efb71dd931c9");
        assert_eq!(body["instance_id"], "0123456789abcdef0123456789abcdef");
        assert_eq!(body["machine_name"], "example-laptop");
        ids.instance_id = None;
        let today = enroll_body("t", "example-laptop", &ids);
        assert!(today.get("instance_id").is_none(), "{today}");
        assert_eq!(today["machine_id"], "354078cd44cc3ef2bd80efb71dd931c9");
    }

    #[test]
    fn parses_status_peers_flows() {
        for verb in ["status", "peers", "flows"] {
            let cli = Cli::try_parse_from(["roomler", verb]).unwrap();
            match (verb, cli.command) {
                ("status", Command::Status { fmt }) => assert!(!fmt.json),
                (
                    "peers",
                    Command::Peers {
                        org,
                        display_name,
                        names,
                        fmt,
                    },
                ) => {
                    assert!(!fmt.json);
                    // FR-49 - absent means "every org", never "the primary".
                    assert!(org.is_none());
                    // The default table is the mesh-name table, unfiltered.
                    assert!(!display_name);
                    assert!(names.is_empty());
                }
                ("flows", Command::Flows { fmt }) => assert!(!fmt.json),
                (v, other) => panic!("verb {v} parsed as {other:?}"),
            }
        }
    }

    /// `peers --display-name NAME…` — the flag, the positional filter (in
    /// order, spaces and all), `--org` and `--json` together; and the filter
    /// alone, without the flag.
    #[test]
    fn parses_peers_display_names_and_filter() {
        let cli = Cli::try_parse_from([
            "roomler",
            "peers",
            "--org",
            "acme",
            "--display-name",
            "laptop",
            "Office PC",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Peers {
                org,
                display_name,
                names,
                fmt,
            } => {
                assert_eq!(org.as_deref(), Some("acme"));
                assert!(display_name);
                assert_eq!(names, ["laptop", "Office PC"]);
                assert!(fmt.json);
            }
            other => panic!("expected Peers, got {other:?}"),
        }
        match Cli::try_parse_from(["roomler", "peers", "home-server"])
            .unwrap()
            .command
        {
            Command::Peers {
                display_name,
                names,
                ..
            } => {
                assert!(!display_name, "a filter does not switch the column");
                assert_eq!(names, ["home-server"]);
            }
            other => panic!("expected Peers, got {other:?}"),
        }
    }

    /// FR-84 D5b — `devices` with every flag, and with none (the primary,
    /// page 1, the server's default order).
    #[test]
    fn parses_devices() {
        let cli = Cli::try_parse_from([
            "roomler",
            "devices",
            "--org",
            "acme",
            "-q",
            "build box",
            "--sort",
            "last_seen_at",
            "--desc",
            "--page",
            "2",
            "--per-page",
            "10",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Devices {
                org,
                q,
                sort,
                desc,
                page,
                per_page,
                fmt,
            } => {
                assert_eq!(org.as_deref(), Some("acme"));
                assert_eq!(q.as_deref(), Some("build box"));
                assert_eq!(sort.as_deref(), Some("last_seen_at"));
                assert!(desc);
                assert_eq!((page, per_page), (2, 10));
                assert!(fmt.json);
            }
            other => panic!("expected Devices, got {other:?}"),
        }
        match Cli::try_parse_from(["roomler", "devices"]).unwrap().command {
            Command::Devices {
                org,
                q,
                sort,
                desc,
                page,
                per_page,
                fmt,
            } => {
                assert!(org.is_none() && q.is_none() && sort.is_none());
                assert!(!desc && !fmt.json);
                assert_eq!((page, per_page), (1, 50));
            }
            other => panic!("expected Devices, got {other:?}"),
        }
    }

    /// FR-92 — `status` and `off`, and deliberately no `on`: only a
    /// remote-desktop session with input turns keep busy on.
    #[test]
    fn parses_keep_busy_verbs_including_a_local_on() {
        let cli = Cli::try_parse_from(["roomler", "keep-busy", "status", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::KeepBusy {
                action: KeepBusyAction::Status { .. }
            }
        ));
        let cli = Cli::try_parse_from(["roomler", "keep-busy", "off"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::KeepBusy {
                action: KeepBusyAction::Off { .. }
            }
        ));
        // FR-92 P10 — a bare `on` is the product default…
        let cli = Cli::try_parse_from(["roomler", "keep-busy", "on"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::KeepBusy {
                action: KeepBusyAction::On {
                    pattern: None,
                    resume_after: None,
                    ..
                }
            }
        ));
        // …and every setting is a flag. The values are the agent's to check.
        let cli = Cli::try_parse_from([
            "roomler",
            "keep-busy",
            "on",
            "--pattern",
            "wander",
            "--size",
            "l",
            "--resume-after",
            "10",
            "--auto-off",
            "60",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::KeepBusy {
                action:
                    KeepBusyAction::On {
                        pattern,
                        size,
                        resume_after,
                        auto_off,
                        fmt,
                        ..
                    },
            } => {
                assert_eq!(pattern.as_deref(), Some("wander"));
                assert_eq!(size.as_deref(), Some("l"));
                assert_eq!(
                    (resume_after, auto_off, fmt.json),
                    (Some(10), Some(60), true)
                );
            }
            other => panic!("expected keep-busy on, got {other:?}"),
        }
    }

    #[test]
    fn parses_record_verbs() {
        let cli = Cli::try_parse_from([
            "roomler",
            "record",
            "start",
            "--fps",
            "60",
            "--encoder",
            "software",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Command::Record {
                action:
                    RecordAction::Start {
                        fps,
                        encoder,
                        max_minutes,
                        system_audio,
                        microphone,
                        fmt,
                    },
            } => {
                assert_eq!(fps, Some(60));
                assert_eq!(encoder.as_deref(), Some("software"));
                assert_eq!(max_minutes, None, "absent = the daemon's default");
                assert!(
                    !system_audio && !microphone,
                    "audio is OFF unless asked for"
                );
                assert!(fmt.json);
            }
            other => panic!("expected record start, got {other:?}"),
        }
        let cli = Cli::try_parse_from([
            "roomler",
            "record",
            "start",
            "--system-audio",
            "--microphone",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Record {
                action: RecordAction::Start {
                    system_audio: true,
                    microphone: true,
                    ..
                }
            }
        ));
        let cli = Cli::try_parse_from(["roomler", "record", "rm", "a.mp4"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Record {
                action: RecordAction::Rm { ref name }
            } if name == "a.mp4"
        ));
        for verb in ["stop", "status", "ls"] {
            let cli = Cli::try_parse_from(["roomler", "record", verb]).unwrap();
            assert!(matches!(cli.command, Command::Record { .. }), "{verb}");
        }
        // Audio flags belong to `start` alone.
        assert!(Cli::try_parse_from(["roomler", "record", "stop", "--microphone"]).is_err());
    }

    #[test]
    fn parses_status_json_flag() {
        let cli = Cli::try_parse_from(["roomler", "status", "--json"]).unwrap();
        match cli.command {
            Command::Status { fmt } => assert!(fmt.json),
            other => panic!("expected Status, got {other:?}"),
        }
    }

    #[test]
    fn json_flag_is_not_global() {
        // A fully-valid `forward` + `--json` must fail: `--json` belongs only to
        // the read verbs (flattened there), not globally.
        let r = Cli::try_parse_from([
            "roomler",
            "forward",
            "--agent",
            "507f1f77bcf86cd799439011",
            "--local",
            "5432",
            "--remote",
            "10.0.0.5:5432",
            "--json",
        ]);
        assert!(r.is_err(), "--json must not be accepted on `forward`");
    }

    /// #4639, #4707 — what a write to a closed peer does while each command
    /// runs ([`Command::on_broken_pipe`]). Only a command that talks to the
    /// server from this process keeps SIGPIPE ignored: `forward` and `socks5`
    /// that run their tunnel here, and `enroll` and `self-update`, which make
    /// their requests here. With `--daemon`, `forward` and `socks5` are each
    /// one LocalAPI request, which prints and exits as every other command
    /// does. Every command the parser knows has a row, and every subcommand.
    #[test]
    fn only_a_command_that_talks_to_the_server_keeps_sigpipe_ignored() {
        use OnBrokenPipe::{EndQuietly, ReturnError};
        const A: &str = "507f1f77bcf86cd799439011";
        let forward = ["forward", "--agent", A, "--local", "1", "--remote", "h:1"];
        let forward_quic = [&forward[..], &["--transport", "quic"]].concat();
        let forward_daemon = [&forward[..], &["--daemon"]].concat();
        let cells: &[(&[&str], OnBrokenPipe)] = &[
            (&forward, ReturnError),
            (&forward_quic, ReturnError),
            (&forward_daemon, EndQuietly),
            (&["socks5", "--agent", A, "--local", "1"], ReturnError),
            (&["socks5", "--local", "1"], ReturnError),
            (
                &["socks5", "--agent", A, "--local", "1", "--daemon"],
                EndQuietly,
            ),
            (
                &[
                    "enroll",
                    "--server",
                    "https://roomler.invalid",
                    "--token",
                    "t",
                    "--name",
                    "n",
                ],
                ReturnError,
            ),
            (&["kill", "f"], EndQuietly),
            (&["route", "add", "--agent", A, "--local", "1"], EndQuietly),
            (&["route", "rm", "r"], EndQuietly),
            (&["route", "ls"], EndQuietly),
            (&["route", "enable", "r"], EndQuietly),
            (&["route", "disable", "r"], EndQuietly),
            (&["route", "edit", "r"], EndQuietly),
            (&["run"], EndQuietly),
            (&["diagnose"], EndQuietly),
            (&["self-update"], ReturnError),
            (&["self-update", "--check"], ReturnError),
            (&["status"], EndQuietly),
            (&["logs"], EndQuietly),
            (&["peers"], EndQuietly),
            (&["devices"], EndQuietly),
            (&["why", "p"], EndQuietly),
            (&["netcheck"], EndQuietly),
            (&["flows"], EndQuietly),
            (&["rename", "n"], EndQuietly),
            (&["config", "ls"], EndQuietly),
            (&["config", "set", "k", "v"], EndQuietly),
            (&["config", "clear", "k"], EndQuietly),
            (&["record", "start"], EndQuietly),
            (&["record", "stop"], EndQuietly),
            (&["record", "status"], EndQuietly),
            (&["record", "ls"], EndQuietly),
            (&["record", "rm", "f"], EndQuietly),
            (&["keep-busy", "status"], EndQuietly),
            (&["keep-busy", "off"], EndQuietly),
            (&["keep-busy", "on"], EndQuietly),
            (&["hive", "hook"], EndQuietly),
            (&["restart"], EndQuietly),
            (&["rc", "password", "set"], EndQuietly),
            (&["rc", "password", "clear"], EndQuietly),
            (&["rc", "password", "status"], EndQuietly),
            (&["ping", "p"], EndQuietly),
            (&["exec", "d", "--", "uptime"], EndQuietly),
            (&["ssh", "d"], EndQuietly),
            (&["proxy", "h", "22"], EndQuietly),
            (&["diag", "host", "d"], EndQuietly),
            (&["diag", "pair", "a", "b"], EndQuietly),
        ];
        for (argv, want) in cells {
            let cli = Cli::try_parse_from(std::iter::once("roomler").chain(argv.iter().copied()))
                .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(cli.command.on_broken_pipe(), *want, "{argv:?}");
        }
        // Every command the parser knows, down to its last subcommand, has a
        // row above.
        fn leaves(command: &clap::Command, path: Vec<String>, out: &mut Vec<Vec<String>>) {
            let subs: Vec<&clap::Command> = command
                .get_subcommands()
                .filter(|c| c.get_name() != "help")
                .collect();
            if subs.is_empty() {
                out.push(path);
                return;
            }
            for sub in subs {
                let mut deeper = path.clone();
                deeper.push(sub.get_name().to_string());
                leaves(sub, deeper, out);
            }
        }
        let mut known = Vec::new();
        leaves(
            &<Cli as clap::CommandFactory>::command(),
            Vec::new(),
            &mut known,
        );
        assert!(
            known.iter().any(|path| path.join(" ") == "rc password set"),
            "the walk reaches the deepest subcommand: {known:?}"
        );
        for path in &known {
            assert!(
                cells.iter().any(|(argv, _)| {
                    argv.len() >= path.len() && argv.iter().zip(path).all(|(a, p)| *a == p.as_str())
                }),
                "`{}` has no row",
                path.join(" ")
            );
        }
    }

    /// #4869 — `roomler enroll`'s request has a bound, and a timed-out
    /// enrollment reads as one. Each runs the whole command, with a short
    /// bound, against a server that takes the connection and never answers.
    mod enroll_bound {
        use super::super::*;
        use crate::silent::{SHORT, SLACK};
        use roomler_node_core::http::RanOut;

        /// The command against `server`, with [`SHORT`]: its error, how long
        /// it took, and whether it wrote a config. The test fails when the
        /// command is still waiting at a time no bound of the test reaches.
        async fn enrolled_at(server: String) -> (anyhow::Error, std::time::Duration, bool) {
            let dir = tempfile::tempdir().expect("a temp dir");
            let config = dir.path().join("config.toml");
            let started = std::time::Instant::now();
            let run = enroll_cmd_within(
                Some(config.clone()),
                server,
                "an-enrollment-token".to_string(),
                "a-laptop".to_string(),
                SHORT,
            );
            let err = match tokio::time::timeout(SHORT.total() + SLACK * 2, run).await {
                Ok(Err(e)) => e,
                Ok(Ok(())) => panic!("a server that never answers enrolled this client"),
                Err(_) => panic!("`roomler enroll` still waiting past every bound"),
            };
            (err, started.elapsed(), config.exists())
        }

        /// #4869 — a request that was sent and gets no answer ends at its
        /// bound, as a timeout after its connect phase: the server may have
        /// used the token, and the words say so and what to do next. The
        /// cause is kept under them, and no config is written.
        #[tokio::test]
        async fn an_enrollment_that_gets_no_answer_ends_at_its_bound() {
            let silent = crate::silent::server().await;
            let (err, took, wrote) = enrolled_at(silent.base("http")).await;
            println!("after {took:?}: {err:#}");
            assert_eq!(RanOut::of(&err), Some(RanOut::Sent), "{err:#}");
            assert!(
                took >= SHORT.total() && took < SHORT.total() + SLACK,
                "ended after {took:?}, its bound is {:?}",
                SHORT.total()
            );
            let said = format!("{err:#}");
            assert!(said.starts_with(LATE), "{said}");
            assert!(said.contains(SPENT), "{said}");
            assert!(
                said.contains("POST http://127.0.0.1:"),
                "the cause stays: {said}"
            );
            assert!(!wrote, "an enrollment with no answer writes no config");
        }

        /// #4869 — a TLS handshake that never finishes (the server, or a
        /// middlebox, never answers its hello) ends at the connect phase's
        /// bound: nothing was sent, so the words say nothing of the token.
        #[tokio::test]
        async fn an_enrollment_whose_handshake_never_finishes_ends_at_the_connect_bound() {
            let silent = crate::silent::server().await;
            let (err, took, wrote) = enrolled_at(silent.base("https")).await;
            println!("after {took:?}: {err:#}");
            assert_eq!(RanOut::of(&err), Some(RanOut::Connecting), "{err:#}");
            assert!(
                took >= SHORT.connect() && took < SHORT.total(),
                "ended after {took:?}, its connect phase's bound is {:?}",
                SHORT.connect()
            );
            let said = format!("{err:#}");
            assert!(said.starts_with(LATE), "{said}");
            assert!(!said.contains("may have used"), "nothing was sent: {said}");
            assert!(!wrote, "an enrollment with no answer writes no config");
        }

        /// #4869 — the words, in `roomler enroll`'s terms: a late request
        /// says it was late and names its retry, and adds the token sentence
        /// only when it was sent. Any other failure comes back as it was.
        #[test]
        fn a_late_enrollment_says_so_in_the_clis_terms() {
            for words in [LATE, SPENT] {
                assert!(words.contains("`roomler enroll`"), "{words}");
            }
            assert!(LATE.starts_with("the server did not answer in time."));
            assert!(SPENT.contains("may have used the enrollment token"));
            let refused = anyhow::anyhow!("enrollment failed (HTTP 401 Unauthorized): used");
            let same = late_enrollment(refused);
            assert_eq!(
                format!("{same:#}"),
                "enrollment failed (HTTP 401 Unauthorized): used"
            );
        }
    }

    /// #3938 — the CLI's log colour. Each test writes one event with a field
    /// through [`log_subscriber`], the subscriber `run_from` installs, into a
    /// buffer and under a scoped subscriber: the test binary shares its process.
    mod colour {
        use super::super::*;
        use std::sync::{Arc, Mutex};

        /// What the CLI's stdout would have received: a script's capture, when
        /// a script runs `roomler`.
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
            let subscriber = log_subscriber(filter, out.clone(), colour);
            roomler_log_capture::with_default(subscriber, || {
                tracing::info!(peers = 3, "a CLI line with a field");
            });
            let bytes = out.0.lock().unwrap().clone();
            String::from_utf8(bytes).expect("the log is UTF-8")
        }

        /// With colour off the line holds no ESC byte, and its text is the same.
        #[test]
        fn a_log_line_without_colour_holds_no_escape_byte() {
            let line = written(false);
            assert!(
                line.contains("a CLI line with a field"),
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
                line.contains("a CLI line with a field"),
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

    /// #4639, #4707 — what a write to a closed peer does to the CLI. SIGPIPE's
    /// disposition is the whole process's, so each cell runs its subject in a
    /// process of its own: this test binary again, on that cell alone, with
    /// `ROOMLER_CLI_TEST_CHILD` naming the cell, and reads how the process
    /// ended. Unix only: Windows has no SIGPIPE.
    #[cfg(unix)]
    mod broken_pipe {
        use super::super::*;
        use bson::oid::ObjectId;
        use roomler_ai_remote_control::signaling::{ClientMsg, ServerMsg};
        use std::os::unix::process::ExitStatusExt as _;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::protocol::CloseFrame;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
        use tunnel_core::refusal::{OpenRefusal, Refused};
        use tunnel_core::transport::TRANSPORT_QUIC_V1;
        use tunnel_core::transport::quic::{self, QuicPeer, QuicSocket};

        /// Set in a cell's child, to the cell's name.
        const CHILD: &str = "ROOMLER_CLI_TEST_CHILD";

        /// The device a test forward names.
        const AGENT: &str = "507f1f77bcf86cd799439011";

        /// `forward`, which holds its sockets for the process's life, ending in
        /// its own arm before it reads a config or dials: `--start-transport`
        /// asks for `--daemon`.
        const A_FORWARD_THAT_ENDS_IN_ITS_ARM: [&str; 10] = [
            "roomler",
            "forward",
            "--agent",
            AGENT,
            "--local",
            "0",
            "--remote",
            "127.0.0.1:9",
            "--start-transport",
            "webrtc",
        ];

        /// `enroll`, which makes its request to the server, ending at that
        /// request before it opens a socket: a server URL with no scheme does
        /// not parse.
        const AN_ENROLL_THAT_ENDS_IN_ITS_ARM: [&str; 8] = [
            "roomler",
            "enroll",
            "--server",
            "no-scheme",
            "--token",
            "t",
            "--name",
            "n",
        ];

        /// `self-update`, which makes its requests to the server, ending in its
        /// arm before the first: the config it is pointed at is not there.
        const A_SELF_UPDATE_THAT_ENDS_IN_ITS_ARM: [&str; 4] = [
            "roomler",
            "self-update",
            "--config",
            "/nonexistent/roomler-cli-test/config.toml",
        ];

        /// Set in an `enroll` cell's child: the server it enrolls with.
        const SERVER: &str = "ROOMLER_CLI_TEST_SERVER";

        /// Set in an `enroll` cell's child: the config file it writes.
        const CONFIG: &str = "ROOMLER_CLI_TEST_CONFIG";

        /// What the upgrade tells a deleted client in its goodbye, as the
        /// 60 s check does: the server's `Refusal::reason`
        /// (`crates/modules/network/src/tunnel_admission.rs`).
        const UPGRADE_REFUSAL: &str = "tunnel client has been deleted";

        /// The token the server hands the client for its QUIC session, which
        /// the device checks.
        const SESSION_TOKEN: &str = "the-sessions-quic-token";

        /// What the cell's child prints when the write handed EPIPE back.
        const THE_WRITE_RETURNED_EPIPE: &str = "the write to the closed peer returned EPIPE";

        /// Whether this process is `cell`'s child.
        fn child_of(cell: &str) -> bool {
            std::env::var(CHILD).is_ok_and(|v| v == cell)
        }

        /// This test binary again, on `cell` alone, as its child, with `envs`
        /// over a log at `info`.
        fn child_command(cell: &str, envs: &[(&str, &str)]) -> std::process::Command {
            let (_, module) = module_path!()
                .split_once("::")
                .expect("a module of the crate");
            let test = format!("{module}::{cell}");
            let mut child =
                std::process::Command::new(std::env::current_exe().expect("the test binary"));
            child
                .args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
                .env(CHILD, cell)
                .env("RUST_LOG", "info")
                .env_remove("NO_COLOR")
                .env_remove("ROOMLER_TUNNEL_SERVER")
                .env_remove("ROOMLER_TUNNEL_TOKEN")
                .envs(envs.iter().copied());
            child
        }

        /// [`child_command`] run with no input: how it ended, and what it
        /// wrote.
        fn run_child(cell: &str, envs: &[(&str, &str)]) -> std::process::Output {
            child_command(cell, envs)
                .stdin(std::process::Stdio::null())
                .output()
                .expect("the child runs")
        }

        /// How a child ended and what it wrote, for an assertion's message.
        fn told(out: &std::process::Output) -> String {
            format!(
                "exit code {:?}, signal {:?}\n--- stdout\n{}\n--- stderr\n{}",
                out.status.code(),
                out.status.signal(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        }

        /// The CLI's entry as `roomler` runs it, on a runtime of its own.
        fn run_cli(argv: &[&str]) -> Result<()> {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("a runtime")
                .block_on(run_from(argv.iter().copied(), Origin::Standalone))
        }

        /// Point each of `fds` at a pipe whose reader is gone, as `| head`
        /// leaves its writer once it has read its lines.
        fn close_the_reader_of(fds: &[std::os::fd::RawFd]) {
            use std::os::fd::AsRawFd as _;
            let (reader, writer) = std::io::pipe().expect("a pipe");
            drop(reader);
            for &fd in fds {
                // SAFETY: `writer` is an open descriptor, and `fd` is one of
                // this process's standard streams, which dup2 replaces.
                let into = unsafe { libc::dup2(writer.as_raw_fd(), fd) };
                assert_eq!(into, fd, "dup2 onto fd {fd}");
            }
        }

        /// End this process with 98 once `after` has passed: a child that
        /// hangs must not hold its cell. Its line's failure is ignored:
        /// `eprintln!` panics on a stderr whose reader has gone, and the
        /// panic would end this thread before the exit.
        fn watchdog(after: Duration) {
            std::thread::spawn(move || {
                use std::io::Write as _;
                std::thread::sleep(after);
                let _ = writeln!(std::io::stderr(), "the child ran past {after:?}");
                std::process::exit(98);
            });
        }

        /// End this process as `roomler`'s `main` ends it (std's `Termination`
        /// for its `Result`): 0 on `Ok`; the error on stderr and 1 on `Err`.
        /// Before the test harness writes its verdict, which a stdout whose
        /// reader has gone would fail.
        fn exit_as_main_does(ended: Result<()>) -> ! {
            use std::io::Write as _;
            let code = match ended {
                Ok(()) => 0,
                Err(e) => {
                    let _ = writeln!(std::io::stderr(), "Error: {e:?}");
                    1
                }
            };
            std::process::exit(code)
        }

        /// End this process as `status` says its child ended: with its code,
        /// or by its signal, raised here at its default disposition, so the
        /// cell reads the child's own status.
        fn exit_as(status: std::process::ExitStatus) -> ! {
            if let Some(signal) = status.signal() {
                // SAFETY: SIG_DFL installs no handler, and `raise` signals
                // this thread, whose process the default action then ends.
                unsafe {
                    libc::signal(signal, libc::SIG_DFL);
                    libc::raise(signal);
                }
            }
            std::process::exit(status.code().unwrap_or(99))
        }

        /// `self-update`'s entry, which ends in its arm before any request
        /// and leaves its disposition as this process's.
        fn enter_self_update() {
            let ended = run_cli(&A_SELF_UPDATE_THAT_ENDS_IN_ITS_ARM);
            assert!(ended.is_err(), "`self-update` ends in its arm: {ended:?}");
        }

        /// How many numbered lines the stand-in for dpkg writes on each of
        /// its stdout and stderr: with [`PAD`], more than a pipe holds, so
        /// a stream the install stopped draining would stall the stand-in.
        const LINES_EACH: usize = 1000;

        /// The rest of each of the stand-in's lines.
        const PAD: &str =
            "................................................................................";

        /// The stand-in's lines: `out <n> <PAD>` on its stdout and `err <n>
        /// <PAD>` on its stderr, in turn.
        const ITS_LINES: &str = r#"i=0
while [ "$i" -lt "$EACH" ]; do
  printf 'out %04d %s\n' "$i" "$PAD"
  printf 'err %04d %s\n' "$i" "$PAD" >&2
  i=$((i + 1))
done"#;

        /// A stand-in for dpkg, with no root and no dpkg: `sh` runs `first`,
        /// then writes [`ITS_LINES`], then exits 0. Its SIGPIPE is at the
        /// default, as std's spawn leaves every child's, and as dpkg's is.
        fn a_stand_in_for_dpkg(first: &str) -> std::process::Command {
            let mut sh = std::process::Command::new("sh");
            sh.arg("-c")
                .arg(format!("{first}\n{ITS_LINES}"))
                .env("EACH", LINES_EACH.to_string())
                .env("PAD", PAD);
            sh
        }

        /// The stand-in run as the install runs dpkg
        /// (`update::run_to_its_end`); then this process ends as it did.
        /// First a newline, for a reader: one test at a time, libtest writes
        /// `test <name> ... ` before the test runs and ends that line after
        /// it, so the stand-in's first line would share it.
        fn install_with_the_stand_in(first: &str) -> ! {
            use std::io::Write as _;
            let _ = std::io::stdout().write_all(b"\n");
            exit_as(
                crate::update::run_to_its_end(a_stand_in_for_dpkg(first))
                    .expect("the stand-in runs"),
            )
        }

        /// Whether `written` holds the stand-in's lines on the stream whose
        /// lines start with `stream`, every one, in order, and no more.
        fn said_in_order(written: &[u8], stream: &str) -> std::result::Result<(), String> {
            let written = String::from_utf8_lossy(written);
            let mut said = written
                .lines()
                .filter(|l| l.starts_with(&format!("{stream} ")));
            for n in 0..LINES_EACH {
                let want = format!("{stream} {n:04} {PAD}");
                match said.next() {
                    Some(line) if line == want => {}
                    Some(line) => return Err(format!("{stream} line {n} is {line:?}")),
                    None => return Err(format!("{stream} ends after {n} lines")),
                }
            }
            match said.next() {
                Some(more) => Err(format!("{stream} has a line too many: {more:?}")),
                None => Ok(()),
            }
        }

        /// What `from` gives up to and with the first line that ends with
        /// `line`, or to its end.
        fn read_to_line(from: &mut impl std::io::BufRead, line: &str) -> String {
            let mut read = String::new();
            loop {
                let start = read.len();
                match from.read_line(&mut read) {
                    Ok(0) | Err(_) => return read,
                    Ok(_) if read[start..].trim_end_matches('\n').ends_with(line) => return read,
                    Ok(_) => {}
                }
            }
        }

        /// #4639's field run: a forward whose session met a socket the server
        /// had closed died of SIGPIPE (141 through the shim) before it read the
        /// refusal that ends it with 7. The child runs the CLI's entry for
        /// `forward`, then writes to a TCP peer that has closed with `writev`,
        /// the call rustls makes for every TLS record a `wss://` socket sends
        /// (`ChunkVecBuffer::write_to`). std's plain `write` passes
        /// `MSG_NOSIGNAL` and never raises the signal; `writev` takes no flags.
        /// A command that holds a socket gets EPIPE back, for its own end path.
        #[test]
        fn a_command_that_holds_a_socket_lives_through_a_write_to_a_closed_peer() {
            const CELL: &str =
                "a_command_that_holds_a_socket_lives_through_a_write_to_a_closed_peer";
            if child_of(CELL) {
                write_to_a_closed_peer(&A_FORWARD_THAT_ENDS_IN_ITS_ARM);
                return;
            }
            lived_through_a_write_to_a_closed_peer(CELL, "forward");
        }

        /// #4707 — `enroll` makes its request to the server, which can close
        /// the connection while the request is written. hyper writes a
        /// plaintext request (a loopback enrollment) with `writev`, which
        /// takes no `MSG_NOSIGNAL`, so under the default a server that closed
        /// mid-request ended `enroll` by the signal; rustls, reqwest 0.13's
        /// default TLS, writes every TLS record the same way. The child runs
        /// `enroll`'s entry, then that write: under `enroll`'s disposition it
        /// hands EPIPE back.
        #[test]
        fn enroll_lives_through_a_write_to_a_closed_peer() {
            const CELL: &str = "enroll_lives_through_a_write_to_a_closed_peer";
            if child_of(CELL) {
                write_to_a_closed_peer(&AN_ENROLL_THAT_ENDS_IN_ITS_ARM);
                return;
            }
            lived_through_a_write_to_a_closed_peer(CELL, "enroll");
        }

        /// #4707 — `self-update` makes its requests the same way, plaintext to
        /// a loopback server or under `allow_plaintext_server`: the child runs
        /// its entry, then the write, which hands EPIPE back.
        #[test]
        fn self_update_lives_through_a_write_to_a_closed_peer() {
            const CELL: &str = "self_update_lives_through_a_write_to_a_closed_peer";
            if child_of(CELL) {
                write_to_a_closed_peer(&A_SELF_UPDATE_THAT_ENDS_IN_ITS_ARM);
                return;
            }
            lived_through_a_write_to_a_closed_peer(CELL, "self-update");
        }

        /// The parent's half of a cell whose child is [`write_to_a_closed_peer`]
        /// after `command`'s entry: the child lived through the write, which
        /// handed EPIPE back.
        fn lived_through_a_write_to_a_closed_peer(cell: &str, command: &str) {
            let out = run_child(cell, &[]);
            let seen = told(&out);
            assert_eq!(
                out.status.signal(),
                None,
                "a write to a closed peer ended `{command}` by a signal: {seen}"
            );
            assert!(out.status.success(), "{seen}");
            assert!(
                String::from_utf8_lossy(&out.stdout).contains(THE_WRITE_RETURNED_EPIPE),
                "{seen}"
            );
        }

        /// The child's half: the CLI's entry for `entry`, a command that ends
        /// in its arm, then `writev` to a TCP peer that has closed until the
        /// kernel answers EPIPE. The first write after the peer's FIN goes out
        /// and draws its RST; a later one meets EPIPE (ECONNRESET first, when
        /// the RST lands before the FIN is read).
        fn write_to_a_closed_peer(entry: &[&str]) {
            use std::io::Write as _;
            let ended = run_cli(entry);
            assert!(ended.is_err(), "{entry:?} ends in its arm: {ended:?}");
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
            let mut ours =
                std::net::TcpStream::connect(listener.local_addr().expect("its address"))
                    .expect("a connection");
            let (theirs, _) = listener.accept().expect("the peer's end");
            drop(theirs);
            for _ in 0..250 {
                match ours.write_vectored(&[std::io::IoSlice::new(b"after the peer closed")]) {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                        println!("{THE_WRITE_RETURNED_EPIPE}");
                        return;
                    }
                    Err(e) => panic!("an unexpected write error: {e}"),
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("no write met EPIPE within 5 s");
        }

        /// `roomler peers | head`: a command that prints and exits still ends
        /// quietly when its reader goes, by SIGPIPE, as a Unix CLI does: no
        /// panic, and no "failed printing to stdout". `run` stands for them: it
        /// ends at once, in its arm.
        #[test]
        fn a_command_that_prints_and_exits_ends_quietly_when_its_reader_goes() {
            const CELL: &str = "a_command_that_prints_and_exits_ends_quietly_when_its_reader_goes";
            if child_of(CELL) {
                let ended = run_cli(&["roomler", "run"]);
                assert!(ended.is_err(), "`run` ends in its arm: {ended:?}");
                close_the_reader_of(&[libc::STDOUT_FILENO]);
                println!("a line nobody reads");
                return;
            }
            let out = run_child(CELL, &[]);
            let seen = told(&out);
            assert_eq!(out.status.signal(), Some(libc::SIGPIPE), "{seen}");
            assert!(
                !String::from_utf8_lossy(&out.stderr).contains("failed printing"),
                "{seen}"
            );
        }

        /// `roomler forward … 2>&1 | head`: a command that holds a socket ends
        /// by its own path when its pipes close under it. A log line that
        /// meets the closed pipe is dropped, never a panic (tracing-subscriber
        /// reports a failed write on stderr, the same closed pipe), and a
        /// refusal that cannot heal still ends it with 7, its last line gone
        /// with the pipe.
        #[test]
        fn a_command_that_holds_a_socket_ends_by_its_own_path_when_its_pipes_close() {
            const CELL: &str =
                "a_command_that_holds_a_socket_ends_by_its_own_path_when_its_pipes_close";
            if child_of(CELL) {
                let ended = run_cli(&A_FORWARD_THAT_ENDS_IN_ITS_ARM);
                assert!(ended.is_err(), "the forward ends in its arm: {ended:?}");
                close_the_reader_of(&[libc::STDOUT_FILENO, libc::STDERR_FILENO]);
                tracing::info!("a log line nobody reads");
                let refused: anyhow::Error = OpenRefusal::Revoked {
                    reason: UPGRADE_REFUSAL.to_string(),
                }
                .into();
                crate::forward::exit_refused(&refused, Refused::Origin);
            }
            let out = run_child(CELL, &[]);
            let seen = told(&out);
            assert_eq!(out.status.signal(), None, "{seen}");
            assert_eq!(
                out.status.code(),
                Some(crate::forward::REFUSED_EXIT_CODE),
                "{seen}"
            );
        }

        /// #4707 — `roomler enroll … | head -0`: an `enroll` whose stdout
        /// reader has gone does its work and says by its status whether it
        /// did, with no panic. Its line is dropped. A server that takes the
        /// enrollment: the config is written, and the status is 0. A server
        /// that refuses it: no config, and the status is 1, as `main` ends.
        #[test]
        fn enroll_whose_stdout_reader_goes_exits_0_once_enrolled_and_1_when_refused() {
            const CELL: &str =
                "enroll_whose_stdout_reader_goes_exits_0_once_enrolled_and_1_when_refused";
            if child_of(CELL) {
                watchdog(Duration::from_secs(60));
                let server = std::env::var(SERVER).expect("the server");
                let config = std::env::var(CONFIG).expect("the config");
                close_the_reader_of(&[libc::STDOUT_FILENO]);
                exit_as_main_does(run_cli(&[
                    "roomler",
                    "enroll",
                    "--server",
                    server.as_str(),
                    "--token",
                    "an-enrollment-token",
                    "--name",
                    "a-laptop",
                    "--config",
                    config.as_str(),
                ]));
            }
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("a runtime");
            let dir = tempfile::tempdir().expect("a temp dir");

            let (taken, requests) = runtime.block_on(a_server_that_answers(
                "200 OK",
                r#"{"tunnel_client_token":"the-new-clients-token"}"#,
            ));
            let config = dir.path().join("enrolled.toml");
            let out = run_child(
                CELL,
                &[
                    (SERVER, taken.as_str()),
                    (CONFIG, config.to_str().expect("a UTF-8 path")),
                    ("NO_PROXY", "127.0.0.1"),
                ],
            );
            let seen = told(&out);
            assert_eq!(out.status.signal(), None, "{seen}");
            assert_eq!(out.status.code(), Some(0), "{seen}");
            assert!(
                !String::from_utf8_lossy(&out.stderr).contains("panicked"),
                "{seen}"
            );
            assert_eq!(requests.load(Ordering::SeqCst), 1, "{seen}");
            let written = std::fs::read_to_string(&config)
                .unwrap_or_else(|e| panic!("the config is written: {e}\n{seen}"));
            assert!(written.contains("the-new-clients-token"), "{written}");

            let (refused, requests) = runtime.block_on(a_server_that_answers(
                "403 Forbidden",
                r#"{"error":"the enrollment token was already used"}"#,
            ));
            let config = dir.path().join("refused.toml");
            let out = run_child(
                CELL,
                &[
                    (SERVER, refused.as_str()),
                    (CONFIG, config.to_str().expect("a UTF-8 path")),
                    ("NO_PROXY", "127.0.0.1"),
                ],
            );
            let seen = told(&out);
            assert_eq!(out.status.signal(), None, "{seen}");
            assert_eq!(out.status.code(), Some(1), "{seen}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!stderr.contains("panicked"), "{seen}");
            assert!(stderr.contains("enrollment failed (HTTP 403"), "{seen}");
            assert_eq!(requests.load(Ordering::SeqCst), 1, "{seen}");
            assert!(!config.exists(), "a refused enrollment writes no config");
        }

        /// #4707 — `roomler self-update --check | head -0`: a check whose
        /// stdout reader has gone reads the release feed and says by its
        /// status whether it did, with no panic. Its lines are dropped. A feed
        /// that offers a newer release: 0. A feed that fails: 1.
        #[test]
        fn self_update_check_whose_stdout_reader_goes_exits_0_and_1_when_the_feed_fails() {
            const CELL: &str =
                "self_update_check_whose_stdout_reader_goes_exits_0_and_1_when_the_feed_fails";
            if child_of(CELL) {
                watchdog(Duration::from_secs(60));
                close_the_reader_of(&[libc::STDOUT_FILENO]);
                exit_as_main_does(run_cli(&["roomler", "self-update", "--check"]));
            }
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("a runtime");

            let (feed, requests) = runtime.block_on(a_server_that_answers(
                "200 OK",
                r#"[{"tag_name":"tunnel-v999.0.0","assets":[]}]"#,
            ));
            let out = run_child(
                CELL,
                &[
                    ("ROOMLER_TUNNEL_SERVER", feed.as_str()),
                    ("ROOMLER_TUNNEL_TOKEN", "a-clients-token"),
                    ("NO_PROXY", "127.0.0.1"),
                ],
            );
            let seen = told(&out);
            assert_eq!(out.status.signal(), None, "{seen}");
            assert_eq!(out.status.code(), Some(0), "{seen}");
            assert!(
                !String::from_utf8_lossy(&out.stderr).contains("panicked"),
                "{seen}"
            );
            assert_eq!(requests.load(Ordering::SeqCst), 1, "{seen}");

            let (feed, requests) =
                runtime.block_on(a_server_that_answers("503 Service Unavailable", ""));
            let out = run_child(
                CELL,
                &[
                    ("ROOMLER_TUNNEL_SERVER", feed.as_str()),
                    ("ROOMLER_TUNNEL_TOKEN", "a-clients-token"),
                    ("NO_PROXY", "127.0.0.1"),
                ],
            );
            let seen = told(&out);
            assert_eq!(out.status.signal(), None, "{seen}");
            assert_eq!(out.status.code(), Some(1), "{seen}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!stderr.contains("panicked"), "{seen}");
            assert!(stderr.contains("latest-release HTTP status"), "{seen}");
            assert_eq!(requests.load(Ordering::SeqCst), 1, "{seen}");
        }

        /// #4707 — `roomler self-update 2>&1 | head -0` where dpkg owns the
        /// binary: `self-update` drops its own lines and goes on to the
        /// install. dpkg, and what it runs, must never write into the pipe
        /// whose reader has gone: SIGPIPE is at its default there, so such a
        /// write ends the install part-way. The child runs `self-update`'s
        /// entry, closes its stdout's and stderr's readers, then a stand-in
        /// for dpkg as the install runs it, and ends as the stand-in did:
        /// it ran to its end, and exited 0.
        #[test]
        fn dpkg_runs_to_its_end_when_its_readers_have_gone() {
            const CELL: &str = "dpkg_runs_to_its_end_when_its_readers_have_gone";
            if child_of(CELL) {
                watchdog(Duration::from_secs(60));
                enter_self_update();
                close_the_reader_of(&[libc::STDOUT_FILENO, libc::STDERR_FILENO]);
                install_with_the_stand_in("");
            }
            let out = run_child(CELL, &[]);
            let seen = told(&out);
            assert_eq!(
                out.status.signal(),
                None,
                "dpkg was ended by a signal: {seen}"
            );
            assert_eq!(out.status.code(), Some(0), "{seen}");
        }

        /// #4707 — the same when the readers go while dpkg writes
        /// (`| head -4`): its first lines reach them, and once they have
        /// gone dpkg still runs to its end. The stand-in writes a line on
        /// each stream, then waits on its stdin, which the parent closes
        /// once it has read both lines and closed its readers.
        #[test]
        fn dpkg_runs_to_its_end_when_its_readers_go_part_way() {
            const CELL: &str = "dpkg_runs_to_its_end_when_its_readers_go_part_way";
            if child_of(CELL) {
                watchdog(Duration::from_secs(60));
                enter_self_update();
                install_with_the_stand_in(
                    "printf 'out before\\n'; printf 'err before\\n' >&2; read -r go",
                );
            }
            let mut child = child_command(CELL, &[])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("the child runs");
            let go = child.stdin.take().expect("its stdin");
            let mut stdout = std::io::BufReader::new(child.stdout.take().expect("its stdout"));
            let mut stderr = std::io::BufReader::new(child.stderr.take().expect("its stderr"));
            let out = read_to_line(&mut stdout, "out before");
            let err = read_to_line(&mut stderr, "err before");
            // The readers go, then the stand-in goes on.
            drop(stdout);
            drop(stderr);
            drop(go);
            let status = child.wait().expect("the child ends");
            let seen = format!(
                "exit code {:?}, signal {:?}\n--- stdout, read\n{out}\n--- stderr, read\n{err}",
                status.code(),
                status.signal()
            );
            assert!(out.lines().any(|l| l.ends_with("out before")), "{seen}");
            assert!(err.lines().any(|l| l.ends_with("err before")), "{seen}");
            assert_eq!(status.signal(), None, "dpkg was ended by a signal: {seen}");
            assert_eq!(status.code(), Some(0), "{seen}");
        }

        /// #4707 — with live readers, every line dpkg writes reaches them, in
        /// order within each stream. Each stream carries more than a pipe
        /// holds, so the install must drain both at once: a stream left
        /// alone would stall the stand-in until the watchdog ended it.
        #[test]
        fn every_dpkg_line_reaches_a_live_reader_in_order() {
            const CELL: &str = "every_dpkg_line_reaches_a_live_reader_in_order";
            if child_of(CELL) {
                watchdog(Duration::from_secs(60));
                enter_self_update();
                install_with_the_stand_in("");
            }
            let out = run_child(CELL, &[]);
            let ended = format!(
                "exit code {:?}, signal {:?}",
                out.status.code(),
                out.status.signal()
            );
            assert_eq!(out.status.signal(), None, "{}", told(&out));
            assert_eq!(out.status.code(), Some(0), "{}", told(&out));
            said_in_order(&out.stdout, "out").unwrap_or_else(|e| panic!("{e}; {ended}"));
            said_in_order(&out.stderr, "err").unwrap_or_else(|e| panic!("{e}; {ended}"));
        }

        /// #4639, end to end: a `forward` whose tunnel client is deleted while
        /// it forwards logs the revoke, dials once more, ends with the
        /// upgrade's refusal as its last line, and exits 7. The server is
        /// [`a_server_that_deletes_its_client`], over plain `ws://`; the device
        /// is a QUIC endpoint of tunnel-core's own. Nothing here raises SIGPIPE
        /// whatever the disposition: tungstenite over plain TCP writes with
        /// `send(MSG_NOSIGNAL)`. What raised it in the field is rustls's
        /// `writev` under `wss://`, which the first cell stands for. The CLI's
        /// own QUIC client binds `0.0.0.0:0` (production's), which no Windows
        /// run of this unix-only cell asks about.
        #[test]
        fn a_deleted_tunnel_client_exits_7_after_one_dial() {
            const CELL: &str = "a_deleted_tunnel_client_exits_7_after_one_dial";
            if child_of(CELL) {
                watchdog(Duration::from_secs(60));
                let ended = run_cli(&[
                    "roomler",
                    "forward",
                    "--agent",
                    AGENT,
                    "--local",
                    "0",
                    "--remote",
                    "127.0.0.1:9",
                    "--transport",
                    "quic",
                ]);
                panic!("the forward returned instead of exiting 7: {ended:?}");
            }
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("a runtime");
            let (server, upgrades) = runtime.block_on(a_server_that_deletes_its_client());
            let out = run_child(
                CELL,
                &[
                    ("ROOMLER_TUNNEL_SERVER", server.as_str()),
                    ("ROOMLER_TUNNEL_TOKEN", "a-deleted-clients-token"),
                    ("ROOMLER_TUNNEL_ALLOW_PLAINTEXT", "1"),
                ],
            );
            let seen = told(&out);
            assert_eq!(out.status.signal(), None, "{seen}");
            assert_eq!(
                out.status.code(),
                Some(crate::forward::REFUSED_EXIT_CODE),
                "{seen}"
            );
            assert_eq!(
                upgrades.load(Ordering::SeqCst),
                2,
                "one dial after the revoke: {seen}"
            );
            let log = String::from_utf8_lossy(&out.stdout);
            assert_eq!(log.matches("connecting websocket").count(), 2, "{seen}");
            let mut from = 0;
            for line in [
                "tunnel established",
                "rc:tunnel.revoked",
                "control channel closed",
                "tunnel session ended; reconnecting",
                "connecting websocket",
                "tunnel session refused for good",
            ] {
                let at = log[from..].find(line).unwrap_or_else(|| {
                    panic!("{line:?} is not in the log after byte {from}: {seen}")
                });
                from += at + line.len();
            }
            let stderr = String::from_utf8_lossy(&out.stderr);
            let last = stderr
                .lines()
                .rfind(|l| !l.trim().is_empty())
                .unwrap_or_default();
            let refused = format!(
                "roomler: refused for good, not dialling again: tunnel revoked by server during \
                 open: {UPGRADE_REFUSAL}."
            );
            assert!(last.starts_with(&refused), "{seen}");
        }

        /// The server's side of a socket, as the fake server below holds it.
        type ServerWs = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

        /// A loopback `ws://` server for a tunnel client that is deleted while
        /// it forwards, with the device its session reaches: a QUIC endpoint
        /// of tunnel-core's own, on loopback. The first upgrade opens a
        /// `quic-v1` session onto the device and, once the device has taken
        /// the client's token, ends the socket as the 60 s check does
        /// (`end_socket`): `rc:tunnel.revoked`, then the close. Every later
        /// upgrade hears the goodbye the upgrade gives a deleted client
        /// (`send_goodbye_and_close`): `rc:tunnel.revoked`, then close 4003.
        /// The server's URL, and the count of the upgrades it took.
        async fn a_server_that_deletes_its_client() -> (String, Arc<AtomicUsize>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("a loopback listener");
            let url = format!("http://{}", listener.local_addr().expect("its address"));
            let upgrades = Arc::new(AtomicUsize::new(0));
            let counted = upgrades.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                        continue;
                    };
                    if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                        tokio::spawn(revoke_the_session(ws));
                    } else {
                        tokio::spawn(refuse_the_upgrade(ws));
                    }
                }
            });
            (url, upgrades)
        }

        /// One server message, as a text frame.
        async fn send(ws: &mut ServerWs, msg: &ServerMsg) {
            use futures::SinkExt as _;
            let json = serde_json::to_string(msg).expect("a server message serialises");
            let _ = ws.send(Message::text(json)).await;
        }

        /// The first upgrade: the session opens onto the device, and is
        /// revoked once the device has taken the client's token.
        async fn revoke_the_session(mut ws: ServerWs) {
            use futures::StreamExt as _;
            let (device, fingerprint) = QuicPeer::server_with(
                "127.0.0.1:0".parse().expect("a loopback address"),
                QuicSocket::Loopback,
            )
            .expect("the device's endpoint");
            let device_at = device.local_addr().expect("the device's address");
            let (authenticated, client_is_in) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let Some(Ok(conn)) = device.accept().await else {
                    return;
                };
                if quic::server_authenticate(&conn, SESSION_TOKEN)
                    .await
                    .is_ok()
                {
                    let _ = authenticated.send(());
                }
                // Held until the client closes it, as a device holds its end.
                let _ = conn.closed().await;
                drop(device);
            });
            loop {
                let Some(Ok(frame)) = ws.next().await else {
                    return;
                };
                if let Message::Text(text) = frame
                    && let Ok(ClientMsg::TunnelOpen { .. }) =
                        serde_json::from_str::<ClientMsg>(text.as_str())
                {
                    break;
                }
            }
            let session_id = ObjectId::new();
            let opened = ServerMsg::TunnelOpened {
                session_id,
                transport: TRANSPORT_QUIC_V1.to_string(),
                dc_pool_size: 0,
                sctp_rwnd_bytes: 0,
                ice_servers: Vec::new(),
                quic_auth_token: Some(SESSION_TOKEN.to_string()),
                open_nonce: None,
            };
            send(&mut ws, &opened).await;
            let ready = ServerMsg::TunnelQuicReady {
                session_id,
                cert_fingerprint: fingerprint,
                addrs: vec![device_at.to_string()],
                derp_pubkey: None,
            };
            send(&mut ws, &ready).await;
            // The session carries; then the 60 s check reads the row deleted.
            let _ = tokio::time::timeout(Duration::from_secs(30), client_is_in).await;
            let revoked = ServerMsg::TunnelRevoked {
                reason: "tunnel client has been deleted".to_string(),
            };
            send(&mut ws, &revoked).await;
            let _ = ws.close(None).await;
        }

        /// Every later upgrade: the goodbye the upgrade gives a deleted client.
        async fn refuse_the_upgrade(mut ws: ServerWs) {
            use futures::SinkExt as _;
            let revoked = ServerMsg::TunnelRevoked {
                reason: UPGRADE_REFUSAL.to_string(),
            };
            send(&mut ws, &revoked).await;
            let close = CloseFrame {
                code: CloseCode::from(4003),
                reason: "tunnel_client_deleted".into(),
            };
            let _ = ws.send(Message::Close(Some(close))).await;
        }

        /// A loopback HTTP server, the server `enroll` or `self-update`
        /// reaches: it reads each request whole, counts it, answers it with
        /// `status` and `body`, and closes. Its URL, and the count of the
        /// requests it read. A request is counted before its answer goes out,
        /// so a child that has read the answer was counted.
        async fn a_server_that_answers(
            status: &'static str,
            body: &'static str,
        ) -> (String, Arc<AtomicUsize>) {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("a loopback listener");
            let url = format!("http://{}", listener.local_addr().expect("its address"));
            let requests = Arc::new(AtomicUsize::new(0));
            let counted = requests.clone();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let counted = counted.clone();
                    tokio::spawn(async move {
                        // The head, then the body its `content-length` names.
                        let mut request = Vec::new();
                        let mut chunk = [0u8; 4096];
                        loop {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => request.extend_from_slice(&chunk[..n]),
                            }
                            let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n")
                            else {
                                continue;
                            };
                            let head =
                                String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                            let length = head
                                .lines()
                                .find_map(|line| line.strip_prefix("content-length:"))
                                .and_then(|value| value.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            if request.len() >= end + 4 + length {
                                break;
                            }
                        }
                        counted.fetch_add(1, Ordering::SeqCst);
                        let answer = format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(answer.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            (url, requests)
        }
    }
}
