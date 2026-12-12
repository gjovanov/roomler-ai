// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
// RETIRED-NAME-ANCHOR(4): names the PRE-RENAME appdirs segment a host installed before
// P4b still has; appdirs::app_segment resolves it, so it is an input.
//! Agent on-disk configuration.
//!
//! Stored at `<user config dir>/roomler/config.toml`. On Linux that
//! resolves to `$XDG_CONFIG_HOME/roomler/` or `~/.config/roomler/`. A host
//! installed before the rename keeps its `roomler-agent` tree — see
//! [`crate::appdirs`], whose `app_segment` picks the old segment only when
//! that tree already exists.
//!
//! The file holds the enrolled agent's identity, its long-lived agent
//! token, and the server URL. It is the user's responsibility to keep
//! the file at mode 0600; on Linux/macOS we set that permission on write.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::acl::AgentForwardAcl;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Base URL of the Roomler API, e.g. `https://roomler.live`. No trailing slash.
    pub server_url: String,
    /// Derived WSS URL; recomputed from `server_url` if absent.
    #[serde(default)]
    pub ws_url: Option<String>,
    /// Opaque agent JWT issued by `/api/agent/enroll`.
    pub agent_token: String,
    /// Server-assigned agent id (hex ObjectId).
    pub agent_id: String,
    /// Server-assigned tenant id (hex ObjectId).
    pub tenant_id: String,
    /// Stable machine fingerprint. Persisted so re-enrollment maps to the
    /// same `agents` row.
    ///
    /// ⚠️ For an [`ephemeral`](Self::ephemeral) enrollment this is NOT the
    /// derived fingerprint — it is random per enrollment (FR-51 F1), which is
    /// exactly why a restart of an ephemeral device is a NEW device.
    pub machine_id: String,
    /// User-friendly name shown in the admin UI.
    pub machine_name: String,
    /// FR-51 P3 — this enrollment declared itself temporary (it arrived on an
    /// ephemeral enrollment key): the server reaps the row after silence, and
    /// the daemon de-enrolls itself on SIGTERM/SIGINT so a clean stop removes
    /// the device in seconds instead of on the deadline.
    ///
    /// Recorded FROM THE SERVER'S ENROLL RESPONSE on every enrollment, a fold
    /// into an existing file too (#4331), never from a local flag or the old
    /// file: the answer is the row's, and the config must not disagree with it.
    /// Absent (every pre-FR-51 config) = a permanent device, today's behaviour.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
    /// Encoder preference: `auto` (default), `hardware`, or `software`.
    /// Can be overridden at launch by `ROOMLERD_ENCODER` env var or
    /// `--encoder` CLI flag.
    #[serde(default)]
    pub encoder_preference: EncoderPreferenceChoice,

    /// How often (hours) the auto-updater runs the release check (the roomler.ai
    /// proxy first, GitHub as the fallback). `None` keeps the built-in default (4 h, see
    /// `updater::CHECK_INTERVAL`). Override at launch via the
    /// `ROOMLERD_UPDATE_INTERVAL_H` env var. Setting this to a
    /// large value (e.g. 168 = weekly) is the recommended way to
    /// dampen update load on bandwidth-constrained fleets.
    #[serde(default)]
    pub update_check_interval_h: Option<u32>,

    /// FR-84 D1 — how many LocalAPI named-pipe instances the daemon keeps
    /// LISTENING at once (Windows; the unix socket has a kernel backlog and
    /// ignores this). Every thin client — the companion's pollers, the
    /// `roomler` CLI, the wizard — opens the pipe fresh per request, and a
    /// client that finds no listening instance is refused with
    /// `ERROR_PIPE_BUSY` on the spot: the Routes page blanking every few
    /// seconds was three such opens racing ONE instance. `None` = the
    /// built-in default (4, `roomler_localapi::DEFAULT_PIPE_POOL`); `1` =
    /// one instance, the pre-FR-84 behaviour (the kill switch). Clamped to
    /// 1..=16; read once at startup (restart required).
    #[serde(default)]
    pub localapi_pipe_pool: Option<u32>,

    /// Whether the agent answers `files:dir` (filesystem browse)
    /// requests from the browser controller. Default `true` to
    /// preserve self-controlled-host auto-grant semantics
    /// (`docs/remote-control.md` §11.2). Operators on org-controlled
    /// fleets can disable per-host via `config.toml`. When `false`,
    /// `files:dir` returns `dir-error { message: "remote browse
    /// disabled" }`. Single-file downloads (`files:get`) and uploads
    /// are NOT gated by this flag — they're consent-bound by the
    /// session itself.
    #[serde(default = "default_enable_remote_browse")]
    pub enable_remote_browse: bool,

    /// FR-84 D4 — where files dropped onto a remote-control session land.
    /// Absolute, or `~/…` for the ACTIVE user's profile (expanded at use
    /// time, so one machine-global config is right for whoever is logged
    /// in). `None` = the default ladder in `files::download_dir` (the
    /// active user's Downloads). Validated by [`crate::files_dir`]: shape
    /// in `config_surface::apply`, placement + writability in the daemon,
    /// at set time AND at every drop — when the daemon runs as SYSTEM/root
    /// the folder must be inside the active user's profile, or a non-admin
    /// at the LocalAPI could make SYSTEM write remote-supplied files
    /// anywhere. Live: the daemon re-reads it per transfer, no restart.
    #[serde(default)]
    pub files_dir: Option<String>,

    /// This device's own floor under the consent decision for a
    /// remote-control session and for `exec`: the stricter of the
    /// server's directive and this setting wins (FR-27,
    /// `consent::strictest_of`). Read at start.
    ///
    /// - `true` (the default) adds nothing, so the directive decides. An
    ///   `Auto` directive (the device owner, unless the device asks the
    ///   owner too; an ADMINISTRATOR's break-glass; a device whose consent
    ///   policy is `auto`) starts without a prompt, and every other
    ///   directive asks the person at this machine.
    /// - `false` turns an `Auto` directive into that prompt too, so every
    ///   session and every `exec` asks someone here, the owner's included.
    ///
    /// A prompt nobody answers within the server's window is refused; with
    /// no surface to show it on, the refusal is `NoPromptSurface`. With no
    /// directive (an older server) this setting is the whole answer. A
    /// session from outside the organization is floored the same way against
    /// `external_consent_mode`. SSH asks under its own policy and does not
    /// read this, and nothing inside a granted session (its file channel
    /// included) is prompted by it.
    #[serde(default = "default_auto_grant_session")]
    pub auto_grant_session: bool,

    /// Fleet RPC — gate 4 of four. Whether this device will run a
    /// `rc:rpc.exec` command at all.
    ///
    /// Default **`false`**, unlike every other capability flag here. The
    /// other three gates (org kill-switch, caller permission, the device's
    /// server-side `ExecPolicy`) all live on the control plane; this one
    /// belongs to whoever physically holds the box, and it is the only
    /// refusal that survives a compromised server. Defaulting it on would
    /// make the other three the whole story.
    ///
    /// Commands run as root under systemd; on Windows as SYSTEM once anchored
    /// (FR-94), else as the console worker: the signed-in user, or SYSTEM in
    /// SystemContext mode. Turning this on grants that, as the admin UI says.
    #[serde(default)]
    pub exec_enabled: bool,

    /// FR-43 P1 — on macOS, let the ROOT daemon spawn and babysit the
    /// GUI-session worker instead of leaving that to a separate LaunchAgent.
    /// First step toward ONE enrollment (one device row) for a Mac: two
    /// processes are forced by the OS, two device rows are not.
    ///
    /// Default OFF — with it off the two halves behave exactly as today. Even
    /// ON, the supervisor stands down whenever the LaunchAgent is loaded, so
    /// one enrollment is never served twice (the hub displaces the older
    /// control WS, which would flap). See `macos_supervisor`.
    ///
    /// No effect on any other platform.
    #[serde(default)]
    pub macos_supervise_gui_worker: bool,

    /// FR-43 P3 — on macOS, ONE device row: the GUI worker holds no enrollment
    /// of its own (`run --supervised --unenrolled`), so the root daemon's row
    /// serves every session. Read by the root daemon at its start, and only
    /// with [`Self::macos_supervise_gui_worker`] on: with no supervisor there
    /// is no worker to run that way.
    ///
    /// Default OFF: a person's enrollment on this Mac stays what the worker
    /// runs on, and a Mac with none has no worker. Device-owned like the key
    /// above, so it is absent from `DesiredConfig` and no server can push it.
    ///
    /// No effect on any other platform.
    #[serde(default)]
    pub macos_one_row: bool,

    /// FR-55 — whether this device asks the OS to stay awake so it remains
    /// reachable: `never` (default) | `on-ac` | `always`.
    ///
    /// ⚠️ Device-owned and default OFF, the same last-word rule as
    /// `exec_enabled` and `ssh_enabled`: a remote-access tool that silently
    /// drains a laptop battery earns the reputation it gets. An unrecognised
    /// value parses to `never`, so a typo costs reachability rather than a
    /// battery.
    ///
    /// ⚠️ This does NOT govern a live session — an rc or SSH session always
    /// holds the machine awake, whatever this says, because cutting a session
    /// someone is watching with an idle timer is never what was wanted.
    #[serde(default)]
    pub power_policy: String,

    /// FR-84 D6 — whether the service opens the desktop companion once after
    /// installation and keeps it registered to start at login.
    ///
    /// Default **on**: the companion is this device's consent prompt and the
    /// only place that explains what the device can do, and an install that
    /// ends with nothing on screen leaves a person unsure it worked. OFF is
    /// the kill switch for the whole of D6's launch behaviour: the one-shot
    /// post-install launch is skipped, and the Windows Run value
    /// (`HKLM`/`HKCU\…\Run\Roomler Desktop`) is removed at the next service
    /// start. The companion itself still runs when someone opens it.
    ///
    /// ⚠️ This is the DEVICE's switch. A person's own "Start Roomler at login"
    /// choice lives in the companion's per-user state
    /// ([`crate::desktop_state`]) and needs no admin.
    #[serde(default = "default_true")]
    pub companion_autostart: bool,

    /// Whether this device accepts configuration pushed from its control
    /// plane (see `docs/remote-config.md`).
    ///
    /// Default **`false`**, and **never settable by the server** — that
    /// exclusion is the entire point, not an oversight. [`Self::exec_enabled`]
    /// and [`Self::ssh_enabled`] are "the only refusal that survives a
    /// compromised server" for exactly one reason: the server cannot write
    /// them. A config-push feature deletes that property unless something
    /// replaces it, and this key is that replacement — a device that has not
    /// opted in cannot be opened by any control plane, compromised or not.
    ///
    /// ⚠️ Be honest about what turning it ON costs: it delegates that last
    /// refusal to the control plane for every key the push covers. It trades a
    /// per-key local decision for a one-time local decision. That is a real
    /// reduction in safety and the reason the default is OFF — opting in has
    /// to be a deliberate act by whoever holds the box.
    ///
    /// ⚠️ If the server could set this, the whole design would be one push
    /// away from meaningless. Any future config-push handler must refuse to
    /// apply this field, and the refusal belongs in the handler rather than in
    /// a comment.
    ///
    /// Inert on its own: nothing reads it yet. The key lands first so that a
    /// device can be opted in before the mechanism exists, rather than the
    /// mechanism arriving and finding every device closed.
    #[serde(default)]
    pub remote_config_enabled: bool,

    /// FR-84 D3 — whether a LOCAL client (the companion's "Apply now",
    /// `roomler restart`) may ask the daemon to restart itself through its
    /// supervisor (`Request::RestartDaemon`).
    ///
    /// Default **`true`**, unlike the gate-4 keys above: this grants nothing —
    /// it only spares a person a trip to the service manager — so OFF is not
    /// the fail-safe direction, it is the choice of an owner who wants no
    /// restarts offered on this machine (a kiosk, a shared host). LIVE: the
    /// verb re-reads the file on every request.
    ///
    /// ⚠️ Not a security boundary against the person at the machine: the
    /// LocalAPI admits the interactive user, who can `config set` it back on,
    /// as for every key on that surface. And it has no remote half — the
    /// server can neither set it nor restart a daemon (docs/remote-config.md
    /// §7b).
    #[serde(default = "default_true")]
    pub local_restart_enabled: bool,

    /// FR-52 gate 3 — let someone **outside this device's organization**
    /// control it.
    ///
    /// Default **`false`**, and the strictest member of the
    /// `exec_enabled` / `ssh_enabled` / `remote_config_enabled` family: those
    /// decide what a COLLEAGUE may do, this decides whether a stranger may do
    /// anything at all. Turning it on still opens nothing by itself — an org
    /// admin must approve the device (gate 2), the outsider must prove the
    /// password this device holds (gate 4), and whoever is at the machine is
    /// still asked (gate 5).
    ///
    /// ⚠️ **Not server-settable, structurally.** Like `remote_config_enabled`,
    /// this key is absent from `DesiredConfig` and a test matches the whole
    /// `external_*` PREFIX so the next key added to the surface inherits the
    /// guard rather than needing to remember it. A server able to set this
    /// could admit a stranger to a machine whose owner never agreed, which is
    /// the single move FR-52's design exists to prevent.
    ///
    /// ⚠️ Advertising [`RpcCap::ExternalAccess`] is a property of the BUILD and
    /// says nothing about this key — the server reads the verb to know the
    /// device could *explain* an outside controller to the person at the
    /// machine, and reads nothing at all about whether it has opted in. The
    /// two are deliberately independent so "too old to be approved" and
    /// "approved but opted out" stay different states on the fleet view.
    ///
    /// Inert on its own for now: the session path that reads it is FR-52 P4.
    /// The key lands first for the reason `remote_config_enabled`'s did — a
    /// device can be opted in before the mechanism exists, rather than the
    /// mechanism arriving to find every device closed.
    ///
    /// [`RpcCap::ExternalAccess`]: roomler_ai_remote_control::models::RpcCap::ExternalAccess
    #[serde(default)]
    pub external_access_enabled: bool,

    /// FR-52 gate 4 — the OPAQUE **server setup**, base64.
    ///
    /// Long-lived, per-device, and minted once on the first
    /// `rc password set`. OPAQUE needs it for both registration and every
    /// later login, so losing it invalidates the stored password record — it
    /// travels with [`Self::external_access_verifier`] and neither is useful
    /// alone.
    ///
    /// ⚠️ **A secret.** Deliberately absent from the config SURFACE, so
    /// `roomler config get` cannot print it and `roomler config set` cannot
    /// paste one in: a settable verifier would let anyone who can write the
    /// config choose the password, which is the property gate 4 exists to
    /// deny. It is written by `rc password set` and nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_access_setup: Option<String>,

    /// FR-52 gate 4 — the OPAQUE **registration record** for this device's
    /// external-access password, base64. `None` = no password is set, which is
    /// what every device has until its owner sets one.
    ///
    /// ⚠️ This is a VERIFIER, not the password: OPAQUE's registration record
    /// is not password-equivalent, and (with the `argon2` KSF) recovering the
    /// password from a stolen record costs a full offline attack against a
    /// memory-hard function. That is the property that makes it safe to keep
    /// on the device at all — and the reason the server is never given a copy.
    ///
    /// ⚠️ Same surface exclusion as [`Self::external_access_setup`], and the
    /// same persistence rule as `ssh_host_key`: if it cannot be written
    /// durably the feature stays OFF rather than running on a value that
    /// disappears at reboot, because a password that silently stops working is
    /// worse than one that was never set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_access_verifier: Option<String>,

    /// FR-52 gate 5 — how consent is obtained for an EXTERNAL controller.
    ///
    /// `None` = `prompt`, the attended default, and deliberately not
    /// `AccessPolicy.consent_mode`: the org's answer for a colleague is not
    /// automatically its answer for a stranger. `auto` is reachable — an
    /// unattended headless box is the case the password exists for — but it
    /// has to be chosen here, on the device, by whoever holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_consent_mode: Option<String>,

    /// FR-52 — the device's OWN ceiling on what an external session may be
    /// granted, in the pipe-separated form (`"VIEW | INPUT"`).
    ///
    /// `None` = defer to the org's ceiling. Where both are set the session
    /// gets the INTERSECTION: a device may narrow what its org allows, never
    /// widen it, which is the same direction every other gate runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_max_permissions: Option<String>,

    /// Serve SSH on this node's overlay address, in-process.
    ///
    /// Default **`false`**, for the same reason as [`Self::exec_enabled`] and
    /// then some: an SSH session is a superset of a Fleet-RPC command (it is
    /// interactive, it carries file transfer and port forwarding, and it lasts).
    /// The gate that belongs to whoever holds the box has to be off until they
    /// say otherwise, and it is the refusal that survives a compromised server.
    ///
    /// ⚠️ Turning this on changes *who answers* for mesh traffic to
    /// `<overlay ip>:<ssh_port>`: the daemon intercepts those packets before the
    /// OS sees them (see `tunnel_core::overlay::split_tun`), so on a host whose
    /// `sshd` already serves that address the in-process server takes over for
    /// peers. The daemon logs a warning when it detects that case at start-up.
    ///
    /// The owner's value, or the pushed document's, and nothing else (#3353).
    /// A start that cannot make or save the host key turns SSH off for its
    /// own run in [`Self::ssh_off_this_run`] and leaves this as it found it.
    /// Whether this process serves SSH is [`Self::ssh_on_this_run`].
    #[serde(default)]
    pub ssh_enabled: bool,

    /// TCP port intercepted on the overlay address when [`Self::ssh_enabled`]
    /// is on. `None` = the built-in default, **2222**.
    ///
    /// The default is deliberately not 22: four of the seven hosts in the first
    /// field survey already had something on `:22` (`sshd` on `0.0.0.0:22` on
    /// the Linux boxes, `sshd` bound to the overlay address on `devbox`, WSL's
    /// relay on `corplap`'s loopback). 2222 lets roomler SSH and an existing `sshd`
    /// coexist while the fleet migrates; set it to 22 per device once the
    /// in-process server is the one you want peers to reach.
    #[serde(default)]
    pub ssh_port: Option<u16>,

    /// OpenSSH public keys allowed to open an SSH session, one entry per key
    /// in `authorized_keys` form (`ssh-ed25519 AAAA… comment`).
    ///
    /// **Empty, the default, refuses only a key-list session.** P3 made
    /// server-minted, short-lived session grants tied to a roomler user the
    /// primary path, and a grant needs no entry here (#4325). The list stays
    /// as the break-glass route for when the control plane is the thing that is
    /// broken, which is exactly when a remote shell is most wanted.
    ///
    /// ⚠️ A key here is only half of it: set [`Self::ssh_account_mode`] too, or
    /// the session authenticates and then runs nothing. Break-glass access that
    /// silently ran as SYSTEM/root is what that key exists to end.
    ///
    /// Reaching the port at all already requires clearing WireGuard as an
    /// enrolled peer of this org; this is the second, device-owned factor.
    #[serde(default)]
    pub ssh_authorized_keys: Vec<String>,

    /// This node's SSH host private key, OpenSSH format, generated on the first
    /// SSH-enabled start.
    ///
    /// It lives in the config rather than a file of its own so it inherits
    /// every protection the config already has: atomic write with `sync_all`
    /// before the rename, `.prev` rotation, `0600` on Unix and the hardened
    /// ACL on a machine-global Windows install. The file already holds
    /// `agent_token`, so this changes the file's sensitivity not at all.
    ///
    /// Rotating it makes every client that pinned the old fingerprint refuse to
    /// connect, which is the correct behaviour — clear the key only when you
    /// mean to invalidate that trust.
    #[serde(default)]
    pub ssh_host_key: Option<String>,

    /// Which local account a session authenticated by
    /// [`Self::ssh_authorized_keys`] runs as: `daemon` | `console_user` |
    /// `named:<account>`.
    ///
    /// **Unset means sessions authenticate but run nothing.** That is
    /// deliberate. A key-list session carries no server policy, so there is
    /// nothing to infer an identity from — and the previous behaviour,
    /// silently falling back to the daemon's own identity, meant listing a key
    /// handed out SYSTEM/root without ever saying so. It also made a device
    /// policy of `account_mode = console_user` a lie for that path: the policy
    /// said one thing and the key list did another.
    ///
    /// So the operator who lists a key also states what it gets. Same rule the
    /// `RunAs` type enforces everywhere else: never run as something more
    /// privileged than was actually asked for.
    ///
    /// Server-minted grants are unaffected by THIS key — they carry their own
    /// account mode from the device's `SshPolicy`. See
    /// [`Self::ssh_max_privilege`] for the device-owned ceiling that does
    /// apply to them.
    #[serde(default)]
    pub ssh_account_mode: Option<String>,

    /// The most privileged identity a SERVER-GRANTED ssh session may run as.
    /// Default unset = no device-side limit.
    ///
    /// ## What this is for
    ///
    /// A grant arrives from the control plane carrying its own `account_mode`
    /// and `consent_mode`, and until this key existed the device had no say in
    /// either: a server that sent `account_mode: daemon` + `consent_mode: auto`
    /// got an unattended SYSTEM/root shell, on every device, whatever the
    /// device's owner had configured. `ssh_account_mode` did not help — it
    /// governs only the key-list path.
    ///
    /// That is the whole M5 question: what does a device still refuse when the
    /// server asking is the compromised thing? `ssh_enabled` and
    /// `exec_enabled` are already answers of that shape — device-owned
    /// switches a server cannot talk past. This is the same idea applied to
    /// how much privilege a grant may claim.
    ///
    /// ## Values, and why unset is permissive
    ///
    /// `daemon` (or unset) — no additional limit; a grant may ask for
    /// anything. `console_user` — a grant asking for the daemon identity is
    /// REFUSED, not quietly downgraded, because a caller who asked for root
    /// and silently got a user shell has been told something untrue about
    /// their own session.
    ///
    /// ⚠️ Unset is permissive **so that shipping this changes nothing**. A
    /// device-side default of `console_user` would have been the fail-safe
    /// direction and matches how `ssh_enabled` / `exec_enabled` default, but
    /// it would revoke a working configuration during a fleet update, and the
    /// device you lose root SSH to may be the one you needed it for. Measured
    /// on the fleet 2026-08-25: exactly ONE device is currently configured
    /// `account_mode=daemon, consent_mode=auto`. Flipping this default is a
    /// deliberate operator decision, not a side effect of an agent roll.
    ///
    /// The agent logs a WARN at startup naming this key whenever SSH is on and
    /// no ceiling is set, so the exposure is visible rather than implicit.
    #[serde(default)]
    pub ssh_max_privilege: Option<String>,

    /// Report SSH session activity to the org (P8). Default **off**.
    ///
    /// When on, the device tells the server what it did inside a session —
    /// commands and their exit codes, that a shell or SFTP subsystem opened,
    /// which forwards it allowed or refused. It never reports session
    /// CONTENT: no pty byte stream, no command output. Recording those would
    /// ship whatever the operator typed, passwords included, off this host,
    /// which is the property this whole subsystem is built not to have.
    ///
    /// Off by default because it is the DEVICE that decides what it says
    /// about itself, exactly as `ssh_enabled` and `exec_enabled` are the
    /// device's last word. That is not a weakening: a server can never force
    /// a host to self-report honestly, so making the switch explicit says out
    /// loud what was always true. The org's own record of who was ALLOWED in
    /// lives in `ssh_audit` and does not depend on this key.
    #[serde(default)]
    pub ssh_activity_log: bool,

    /// FR-89 — stream a one-shot command's output (`ssh <node> 'cmd'`) to
    /// the client as it is produced. Default **on**.
    ///
    /// ON: no output ceiling and no wall-clock timeout. The command lives as
    /// long as the channel does — closing it, disconnecting, or the grant's
    /// session limit kills the command and its process tree — redaction runs
    /// over the stream, and a client that stops reading stops the command
    /// rather than growing the daemon.
    ///
    /// OFF is the kill switch: the pre-FR-89 path, where the command runs
    /// inside the Fleet-RPC engine's bounds — output buffered up to a 1 MiB
    /// combined ceiling (then cut, with a notice on stderr) and a 300 s wall
    /// clock. Read at daemon start; a change applies on the next restart.
    ///
    /// Device-owned and never settable by the server: it grants nothing, but
    /// a control plane that could switch a device's data path from under its
    /// owner would be a precedent this surface has refused since
    /// `remote_config_enabled`. Fleet RPC (`roomler exec`) is unaffected
    /// either way.
    #[serde(default = "default_true")]
    pub ssh_exec_streaming: bool,

    // ─── S2: env-bridged operator knobs ──────────────────────────────────
    // Each mirrors an env var read through `tunnel_core::env::node_env`
    // (precedence: env — either prefix — > this config key > built-in
    // default). `None` keeps the default. All are applied at daemon
    // startup, so changes take effect on the next service restart.
    /// QUIC-over-TURN overlay carrier (`ROOMLERD_OVERLAY_QUIC`).
    /// Built-in default: off.
    #[serde(default)]
    pub overlay_quic: Option<bool>,
    /// Direct (LAN / hole-punched) overlay carriers
    /// (`ROOMLERD_OVERLAY_DIRECT`). Built-in default: on.
    #[serde(default)]
    pub overlay_direct: Option<bool>,
    /// DERP (WS-relay) overlay fallback tier (`ROOMLERD_OVERLAY_DERP`).
    /// Built-in default: on.
    #[serde(default)]
    pub overlay_derp: Option<bool>,
    /// U2 — accept the server's computed relay-tier verdict in place of the
    /// local `relay_strategy()` derivation
    /// (`ROOMLERD_OVERLAY_SERVER_RELAY_STRATEGY`). Built-in default: **on**
    /// since D1 (overlay v3); `false` is the per-host off-switch — the server
    /// withholds stamps unless BOTH ends advertise, so opting out cleanly
    /// reverts that host's pairs to the client-authoritative path.
    #[serde(default)]
    pub overlay_server_relay_strategy: Option<bool>,
    /// Phase A (overlay v3) — DERP always-on floor: open the central `/derp`
    /// mux at startup unconditionally, advertise `supports_derp_floor`, and
    /// floor fresh pairs at birth (`ROOMLERD_OVERLAY_DERP_FLOOR`).
    /// Built-in default: **on** since rc.400 (soak-proven); explicit `false`
    /// is the per-host off-switch.
    #[serde(default)]
    pub overlay_derp_floor: Option<bool>,
    /// FR-19 P4b — ride tenant-owned org relays (tunnel-core
    /// `OVERLAY_ORG_RELAY`). Opt-in; `None` = off.
    pub overlay_org_relay: Option<bool>,
    /// Phase B (overlay v3) — netcheck: measure egress capabilities (relay-band
    /// probe, STUN/NAT, /derp health) every ~20 min and publish the CapVector
    /// (`ROOMLERD_OVERLAY_NETCHECK`). Built-in default: on.
    #[serde(default)]
    pub overlay_netcheck: Option<bool>,
    /// FR-19 — offer this node as an **org relay**: bind `relay_server_port`
    /// and answer reachability probes. Opt-IN, default **off**
    /// (`ROOMLER_NODE_RELAY_SERVER_ENABLED`).
    ///
    /// ⚠️ This is FR-19's gate 4 — the refusal that survives a compromised
    /// server — so it is deliberately device-local and must **never** become
    /// server-pushable: it is structurally absent from `DesiredConfig`, and a
    /// test asserts no `relay_*` key ever appears in one.
    #[serde(default)]
    pub relay_server_enabled: Option<bool>,
    /// FR-19 — UDP port for the org-relay listener. Built-in default **3478**,
    /// which is not a guess: E2E-3 measured the corp-managed target host
    /// reaching 3478 on an arbitrary public IP and **no other port** (11000 and
    /// 41641 both failed), so any other default is unreachable by the
    /// population the feature exists for.
    ///
    /// ⚠️ A successful bind does NOT prove reachability. On a host with a
    /// coturn DNAT the port can be fully consumed in `PREROUTING` while
    /// `ss -ulnp` shows it free and the listener receives nothing — measured on
    /// mars, where this exact confound nearly inverted E2E-3's result.
    #[serde(default)]
    pub relay_server_port: Option<u32>,
    /// R4 — tunnel `quic-derp-v1` fallback: after repeated quick tunnel
    /// session deaths (a corp capture window killing fresh TURN/TLS legs),
    /// lead the next attempt with QUIC over the ESTABLISHED `/derp` WS
    /// (`ROOMLERD_TUNNEL_DERP_FALLBACK`). Built-in default: off while the
    /// leg is field-proven. Client-side only (the flow supervisor reads it).
    #[serde(default)]
    pub tunnel_derp_fallback: Option<bool>,
    /// FR-86 P2 — make-before-break tunnel transport RE-UPGRADE: an `auto`
    /// declared route that fell back to a lower transport probes for the best
    /// one (`quic-v1`) in the background and, when it comes up, switches to it
    /// without cutting any established connection (`ROOMLERD_TUNNEL_REUPGRADE`).
    /// Built-in default: ON. Client-side only (the flow supervisor reads it).
    /// Set false to keep the P1 behaviour (a route keeps whatever transport it
    /// happened to land on). Read at each serving epoch, so a config change
    /// takes effect on the next daemon restart; the env var flips it live.
    #[serde(default)]
    pub tunnel_reupgrade: Option<bool>,
    /// R3 — keep established tunnel QUIC peers ALIVE across a control-WS
    /// reattach instead of tearing them down on every transient WS drop
    /// (`ROOMLERD_TUNNEL_PEERS_SURVIVE_REATTACH`). QUIC flows self-signal
    /// over their own streams (no welded control-WS sender), so a QUIC/derp
    /// data plane survives a corp-VPN control-WS blip. Needs the server-side
    /// grace (`ROOMLER__RC__TUNNEL_GRACE_SECS`) to be useful. Built-in
    /// default: off while field-proven. Agent (target) side.
    #[serde(default)]
    pub tunnel_peers_survive_reattach: Option<bool>,
    /// FR-158 P3 — keep this device's live quic-v1 tunnel sessions through the
    /// loss of its control socket, for the window the server announces
    /// (capped at 120 s), and claim them back in the next hello, instead of
    /// ending them with the socket (`ROOMLERD_TUNNEL_SESSIONS_SURVIVE_REATTACH`).
    /// Built-in default: OFF. The device's own switch: no desired config can
    /// push it. See `tunnel_sessions_survive_reattach` in the config surface.
    #[serde(default)]
    pub tunnel_sessions_survive_reattach: Option<bool>,
    /// Make-before-break carrier upgrades (`ROOMLERD_OVERLAY_MBB`).
    /// Built-in default: on.
    #[serde(default)]
    pub overlay_mbb: Option<bool>,
    /// LAN-gather virtual-interface filter — drop WSL/Hyper-V/other-VPN
    /// adapters from advertised LAN endpoints
    /// (`ROOMLERD_OVERLAY_LAN_IFACE_FILTER`). Built-in default: on.
    #[serde(default)]
    pub overlay_lan_iface_filter: Option<bool>,
    /// WSL2 mirrored-networking guard — a mirrored guest shares the Windows
    /// host's adapters, so its visible LAN addresses are the HOST's; binding
    /// them starves the host agent's own sockets
    /// (`ROOMLERD_OVERLAY_WSL_MIRRORED_GUARD`). Built-in default: on.
    #[serde(default)]
    pub overlay_wsl_mirrored_guard: Option<bool>,
    /// Auth-first type-1 routing on a multi-org carrier plane — an inbound
    /// handshake initiation is routed by trial-authentication, never by the
    /// source-keyed shortcut that fed the sibling org's inits to whichever
    /// org held a session at that source first (the dual-org direct lockout)
    /// (`ROOMLERD_OVERLAY_INIT_AUTH_FIRST`). Built-in default: on.
    #[serde(default)]
    pub overlay_init_auth_first: Option<bool>,
    /// srflx SEEKING mode — when the shared gather finds NO public candidate,
    /// keep re-gathering with backoff (20 s → ×3 → 300 s cap) plus an
    /// immediate retry on interface events, instead of the pre-W5 sticky
    /// "srflx NONE for the daemon lifetime"
    /// (`ROOMLERD_OVERLAY_SRFLX_SEEK`). Built-in default: on.
    #[serde(default)]
    pub overlay_srflx_seek: Option<bool>,
    /// W4(d) — restore the LEGACY ReplacedByNewer escalation (3 displacements
    /// in the window ⇒ sentinel + process exit). Built-in default: OFF —
    /// displacement storms on TLS-inspected paths are zombie half-open
    /// WSes, and exiting tore down the whole overlay for an event that
    /// needed none of it (`ROOMLERD_WS_REPLACED_EXIT`).
    #[serde(default)]
    pub ws_replaced_exit: Option<bool>,
    /// FR-28 — redial the control WS and the central `/derp` WS at a flat pace
    /// while the front load balancer answers 502, instead of climbing the ladder
    /// (`ROOMLERD_WS_FLAT_REDIAL`). Built-in default: OFF. See `ws_flat_redial`
    /// in the config surface.
    #[serde(default)]
    pub ws_flat_redial: Option<bool>,
    /// FR-22 P6 — after a control-socket dial that got no HTTP answer, end the
    /// reconnect wait sooner once another socket of this daemon completes its
    /// upgrade to the same server (`ROOMLERD_WS_PATH_WAKE`). Built-in default:
    /// ON. See `ws_path_wake` in the config surface.
    #[serde(default)]
    pub ws_path_wake: Option<bool>,
    /// FR-138 — keep a live remote-control session's peer through the loss of
    /// the control socket, for the window the server announces (capped at
    /// 120 s), instead of closing it with the socket
    /// (`ROOMLERD_RC_SESSIONS_SURVIVE_REATTACH`). Built-in default: ON (P4-1). See
    /// `rc_sessions_survive_reattach` in the config surface.
    #[serde(default)]
    pub rc_sessions_survive_reattach: Option<bool>,
    /// FR-22 Part 5 — the device's own say on the hand-over of its control
    /// socket: `off`, `shadow` (unset; the default) or `act`. On a connection
    /// whose server says so too, a MAJOR network change also dials a
    /// replacement socket and times it against the old one's answer. `shadow`
    /// closes it unused and writes one log line. `act` continues on it when
    /// the old socket stays silent. Live: read at each change, no restart.
    /// Local only. See `control_ws_handover` in the config surface.
    #[serde(default)]
    pub control_ws_handover: Option<String>,
    /// C4 stage 1 — the standing warm TURN/UDP allocation, established
    /// while UDP works and kept alive so corp-VPN flow-grandfathering
    /// preserves a UDP relay leg across a VPN connect. Measurement-only
    /// in stage 1 (`ROOMLERD_OVERLAY_WARM_RELAY`). Built-in default: off.
    #[serde(default)]
    pub overlay_warm_relay: Option<bool>,
    /// W6 phase 3 — raw-first QUIC-over-TURN upgrade: commit the raw relay
    /// immediately, rendezvous in the background (90 s window) and swap in
    /// on success (`ROOMLERD_OVERLAY_QUIC_ASYNC`). Built-in default: on.
    #[serde(default)]
    pub overlay_quic_async: Option<bool>,
    /// R2 — srflx gather falls back to the wildcard public-dial socket when
    /// every LAN-bound vantage is dead (full-tunnel VPN rescue: AnyConnect-
    /// class clients filter the physical NICs while the tunnel passes UDP;
    /// field corplap-3 2026-08-15). Built-in default: on
    /// (`ROOMLERD_OVERLAY_VPN_VANTAGE`).
    #[serde(default)]
    pub overlay_vpn_vantage: Option<bool>,
    /// Track A stage 1 — spawn the session-independent network daemon
    /// (`roomlerd netd`) as a SECOND supervisor child. SCAFFOLD ONLY for
    /// now: netd heartbeats and hosts nothing; the network plane still
    /// lives in the session worker. Read by the SUPERVISOR at service
    /// start (change needs a service restart). Built-in default: off.
    #[serde(default)]
    pub overlay_netd: Option<bool>,
    /// Overlay PathMonitor engagement (`ROOMLERD_OVERLAY_PATHMON`):
    /// `on` (authoritative — the built-in default since PR-D's two green
    /// soaks) | `shadow` (fed + compared, legacy decides — the per-host
    /// revert rail) | `off`. Multi-state, so a string key, not a tribool.
    #[serde(default)]
    pub overlay_pathmon: Option<String>,
    /// P4 — event-driven route guard (OS route-table change subscription:
    /// NotifyRouteChange2 / `ip monitor route`)
    /// (`ROOMLERD_OVERLAY_ROUTE_EVENTS`). Built-in default: on.
    #[serde(default)]
    pub overlay_route_events: Option<bool>,
    /// P4 demotion — route-guard blind-tick seconds while the route-event
    /// subscription is live (`ROOMLERD_OVERLAY_ROUTE_TICK_SECS`, 2–300).
    /// Built-in default: 30 (the demoted heartbeat); `2` = the pre-demotion
    /// war cadence (operator revert). Without a live subscription the tick
    /// is always 2 s regardless of this key.
    #[serde(default)]
    pub overlay_route_tick_secs: Option<u32>,
    /// netstate — the process-wide network monitor (ONE OS change
    /// subscription, typed snapshots/deltas, non-blocking fan-out)
    /// (`ROOMLERD_OVERLAY_NETMON`). Built-in default: on.
    #[serde(default)]
    pub overlay_netmon: Option<bool>,
    /// netstate — debounce window in ms for coalescing OS signal bursts
    /// into one delta (`ROOMLERD_OVERLAY_NETMON_DEBOUNCE_MS`, 100–5000).
    /// Built-in default: 750.
    #[serde(default)]
    pub overlay_netmon_debounce_ms: Option<u32>,
    /// FR-65 P3 — seconds a signal burst with no snapshot delta waits behind
    /// the last forced revalidation
    /// (`ROOMLERD_OVERLAY_NETCHANGE_POKE_QUIET_SECS`, 0–3600). Built-in
    /// default: 60. `0` restores the arm as it was before the gate. A real
    /// network move never waits on this.
    #[serde(default)]
    pub overlay_netchange_poke_quiet_secs: Option<u32>,
    /// Force overlay coturn allocations onto the TURNS/TCP (TLS) tier —
    /// the corp-VPN field probe (`ROOMLERD_OVERLAY_RELAY_TLS`).
    /// Built-in default: off.
    #[serde(default)]
    pub overlay_relay_tls: Option<bool>,
    /// Multi-org v2 shared carrier plane — ONE process-wide direct-socket
    /// set shared by every org's engine, inbound demultiplexed by WireGuard
    /// receiver index (`ROOMLERD_OVERLAY_SHARED_CARRIER`). Retires the
    /// per-org stable-port band race (which org holds the base port stops
    /// being spawn-order timing). Built-in default: on since rc.339
    /// (explicit `false` is the kill switch).
    #[serde(default)]
    pub overlay_shared_carrier: Option<bool>,
    /// A3 — WG-style endpoint roaming: adopt a peer's observed source after an
    /// AUTHENTICATED inbound from it, repointing the carrier in place
    /// (`ROOMLERD_OVERLAY_ROAM`). Completes a punch from a symmetric-NAT
    /// peer whose real per-destination mapping differs from its advert, and
    /// heals a mid-session NAT rebind without waiting out rx-staleness.
    /// Built-in default: on (explicit `false` restores the strict no-roam
    /// demux).
    #[serde(default)]
    pub overlay_roam: Option<bool>,
    /// B4 — carrier-plane socket-liveness watchdog: when the shared plane's
    /// punch-socket keepalive fails N consecutive cycles (reader-less /
    /// wedged socket), self-heal by forcing a debounced plane rebuild
    /// (`ROOMLERD_OVERLAY_PLANE_WATCHDOG`). Built-in default: on
    /// (explicit `false` = warn-only, never auto-rebuild).
    #[serde(default)]
    pub overlay_plane_watchdog: Option<bool>,
    /// Diagnostic — per-session plane-demux + carrier-health traces
    /// (`ROOMLERD_OVERLAY_SESSION_TRACE`). Verbose; enable briefly on an
    /// affected host to field-diagnose a specific peer's carrier. Built-in
    /// default: off.
    #[serde(default)]
    pub overlay_session_trace: Option<bool>,
    /// RETIRED in C1 — the in-tunnel data-probe is deleted (it could only
    /// catch a fully-dead path, and shipping its prober before the fleet had
    /// responders caused the rc.346 false-positive demotes). Kept as a DEAD,
    /// IGNORED key for one release so an existing `overlay_data_probe=…` in a
    /// deployed config still parses instead of failing the whole file.
    #[serde(default)]
    pub overlay_data_probe: Option<bool>,
    /// C1 — answer out-of-tunnel disco echoes on the carrier socket
    /// (`ROOMLERD_OVERLAY_DISCO_RESPOND`). Answering only; nothing on this
    /// node probes yet. Built-in default: ON.
    #[serde(default)]
    pub overlay_disco_respond: Option<bool>,
    /// C2 — PROBE peers with disco echoes and record per-path loss + RTT
    /// (`ROOMLERD_OVERLAY_DISCO_PROBE`). Measurement only; nothing acts
    /// on the table. Built-in default: OFF (enable only where every peer is
    /// already running the C1 responder).
    #[serde(default)]
    pub overlay_disco_probe: Option<bool>,
    /// #33 — answer a peer's direct handshake initiation even while that tier
    /// is suppressed, when accepting cannot cost us the relay
    /// (`ROOMLERD_OVERLAY_ANSWER_WHILE_FOLLOWED`). The demote-follow
    /// hold-down otherwise makes this node stop ANSWERING for up to 15 min, so
    /// two followed ends go mutually deaf and a perfectly good LAN pair sits on
    /// relay. Built-in default: ON since 0.4.2 — set `false` as the kill switch.
    #[serde(default)]
    pub overlay_answer_while_followed: Option<bool>,
    /// Stable Wintun adapter identity — constant requested GUID + boot
    /// stray-adapter sweep, Windows only
    /// (`ROOMLERD_OVERLAY_TUN_STABLE_GUID`). Built-in default: on.
    #[serde(default)]
    pub overlay_tun_stable_guid: Option<bool>,
    /// Route-war eviction — delete competing VPN-installed routes for
    /// overlay prefixes (peer + own `/32`s), Windows only
    /// (`ROOMLERD_OVERLAY_ROUTE_EVICT`). Built-in default: on.
    #[serde(default)]
    pub overlay_route_evict: Option<bool>,
    /// Route-war stolen-path reclaim — repoint destinations whose OS
    /// forwarding cache a corp VPN captured at an equal-metric tie
    /// (targeted evict + immediate cache pin), and debounce the in-block
    /// eviction to evict-on-change, Windows only
    /// (`ROOMLERD_OVERLAY_ROUTE_RECLAIM`). Built-in default: on; off
    /// restores the pre-rc.409 blind per-wave eviction.
    #[serde(default)]
    pub overlay_route_reclaim: Option<bool>,
    /// #1405 — evict a competing VPN route only when it WINS the FIB
    /// decision, Windows only (`ROOMLERD_OVERLAY_ROUTE_EVICT_WINNERS_ONLY`).
    /// Built-in default: on; off restores evicting every competing row on
    /// every wave.
    #[serde(default)]
    pub overlay_route_evict_winners_only: Option<bool>,
    /// Repair a LAN interface's OWN prefix route when its next hop is not on
    /// that LAN (a VPN's stale gateway), by adding the prefix on-link as two
    /// halves; never routes around another interface's capture. Windows only
    /// (`ROOMLERD_OVERLAY_LAN_ROUTE_REPAIR`). Built-in default: on; off
    /// removes the halves.
    #[serde(default)]
    pub overlay_lan_route_repair: Option<bool>,
    /// Keep the overlay TUN device alive across signaling reconnects
    /// (process-lifetime cache in the agent's TUN factory)
    /// (`ROOMLERD_OVERLAY_TUN_PERSIST`). Built-in default: on.
    #[serde(default)]
    pub overlay_tun_persist: Option<bool>,
    /// Install defended peer `/32`s (and the ULA `/96` + connected `/10`) at
    /// route metric 0 so they outrank a corp VPN's metric-1 mirror routes,
    /// Windows only (`ROOMLERD_OVERLAY_ROUTE_METRIC0`). Built-in
    /// default: **off** — AnyConnect's route monitor deletes routes that
    /// would out-rank its own, which leaves the prefix unrouted (rc.289);
    /// opt-in experiment, auto-yields to metric 1 when it doesn't stick.
    #[serde(default)]
    pub overlay_route_metric0: Option<bool>,
    /// #1342 — WIN the contested prefixes outright instead of evicting a
    /// competitor off them forever. Windows only
    /// (`ROOMLERD_OVERLAY_ROUTE_WIN`). Built-in default: **off**.
    ///
    /// Two halves, and ⚠️ the second is NOT v6-only:
    ///   * pin the overlay adapter's **IPv6** interface metric, the lever
    ///     IPv4 has had since rc.410 and IPv6 never got;
    ///   * assert the derived-ULA `/96` **and the CONNECTED v4 prefix** (the
    ///     carved block / legacy `/10`) at the defended route metric 1
    ///     instead of the stock connected-route 256.
    ///
    /// Measured against a corp VPN: v6 was **261 for us vs 26 for the VPN**,
    /// lost outright — which is why the guard evicts the VPN's mirrored
    /// `/96` ~20/min forever on a host whose IPv4 is perfectly quiet. The v4
    /// half closes rc.288's unfinished business: the VPN holds the carved
    /// `/22` at effective 2 against our 256, so a block address outside the
    /// `/24`s separately defended falls through into the corp tunnel.
    ///
    /// ⚠️ NOT the rc.289 metric-0 variant that the VPN deletes outright:
    /// this uses the same metric 1 IPv4 has run fleet-wide for months.
    #[serde(default)]
    pub overlay_route_win: Option<bool>,
    /// Stable UDP port for the overlay's direct sockets
    /// (`ROOMLERD_OVERLAY_DIRECT_PORT`). Built-in default: **derived
    /// per machine** — `43648 + (fnv1a(machine_id) % 16) × 8` (see
    /// [`derived_default_direct_port`]) — so two nodes behind ONE NAT pick
    /// distinct stable ports by construction (2026-08-15: both household
    /// laptops pinned the old fleet-wide 43648 behind one Fritz!Box; only
    /// one could hold a destination-independent external mapping, the
    /// other's srflx went per-destination and every inbound punch landed
    /// on the sibling ⇒ relay-locked pairs). Per-interface LAN sockets
    /// bind the base; the public/srflx dialer takes base+128; a swallowed
    /// base walks an 8-port band. Explicit value = pinned (set 43648 to
    /// restore the old fleet-wide constant); `0` = ephemeral ports (the
    /// pre-rc.307 behavior). Rationale for stability: stateful corp
    /// firewalls (Check Point) grandfather UDP flows that predate the
    /// VPN's session table — with a stable port a rebuilt carrier (agent
    /// update, control-WS reconnect) reproduces the SAME 5-tuple and keeps
    /// riding the grandfathered session instead of relay-locking until the
    /// next VPN-off window (winhost-a, 2026-08-05). A bind conflict falls
    /// back to an ephemeral port with a WARN, restoring the old behavior.
    #[serde(default)]
    pub overlay_direct_port: Option<u32>,
    /// The overlay NIC's IPv4 interface metric, Windows only
    /// (`ROOMLERD_OVERLAY_IFACE_METRIC`). Built-in default: **0** — the
    /// route war's decisive lever. Windows ranks routes by route metric +
    /// INTERFACE metric, and corp endpoint managers mirror overlay prefixes
    /// at route metric 1 on an interface also pinned to 1, so the historical
    /// pin of 1 tied at every prefix length and lost the ifIndex tie-break.
    /// Unlike metric-0 routes (which those products delete), an interface
    /// metric has no route-monitor hook. Raise it only to make the overlay
    /// deliberately lose against another interface.
    #[serde(default)]
    pub overlay_iface_metric: Option<u32>,
    /// Loopback-TURN corp-relay for co-located controllers
    /// (`ROOMLERD_LOCAL_TURN`). Built-in default: on.
    #[serde(default)]
    pub local_turn: Option<bool>,
    /// MagicDNS AAAA answers for derived overlay v6
    /// (`ROOMLERD_DNS_AAAA`). Built-in default: on.
    #[serde(default)]
    pub dns_aaaa: Option<bool>,
    /// FR-72 P6 - the MagicDNS hosts-file fallback
    /// (`ROOMLERD_MAGICDNS_HOSTS`). Built-in default: OFF. Only engages where
    /// the OS DNS steer is MEASURED not to reach our resolver.
    #[serde(default)]
    pub magicdns_hosts: Option<bool>,
    /// The periodic self-updater (`ROOMLERD_AUTO_UPDATE`).
    /// Built-in default: on. Disabling also ignores web-pushed
    /// forced updates.
    #[serde(default)]
    pub auto_update: Option<bool>,
    /// Disable the centralized log uploader
    /// (`ROOMLERD_LOGS_UPLOAD_DISABLED`). `Some(true)` = uploads
    /// OFF. Built-in default: uploads on.
    #[serde(default)]
    pub logs_upload_disabled: Option<bool>,
    /// Per-codec maxrate ceiling factor overrides, percent (50–400).
    /// (`ROOMLERD_RATE_FACTOR_H264` etc.) Built-ins: H264 150,
    /// HEVC 125, VP9 100, AV1 100.
    #[serde(default)]
    pub rate_factor_h264: Option<u32>,
    #[serde(default)]
    pub rate_factor_hevc: Option<u32>,
    #[serde(default)]
    pub rate_factor_vp9: Option<u32>,
    #[serde(default)]
    pub rate_factor_av1: Option<u32>,
    /// FR-77 P3 — the chroma column of the ceiling table: the factor a
    /// 4:4:4 cell applies ON TOP of the codec factor, percent (50–400)
    /// (`ROOMLERD_RATE_FACTOR_H264_444` etc.). Built-in 150 for every codec —
    /// what the libvpx 4:4:4 pump used before the column existed — until a
    /// cell's field test sets its own. AV1 has no 4:4:4 cell, so no key.
    #[serde(default)]
    pub rate_factor_h264_444: Option<u32>,
    #[serde(default)]
    pub rate_factor_hevc_444: Option<u32>,
    #[serde(default)]
    pub rate_factor_vp9_444: Option<u32>,
    /// P7 — minimum linear downscale (percent) at which the Lanczos-3
    /// filter engages; shallower shrinks fall back to box
    /// (`ROOMLERD_LANCZOS_MIN_PCT`). Built-in default: 34 — covers the
    /// Smoother rungs; 56 restores the pre-P7 gate; 0 = Lanczos always.
    #[serde(default)]
    pub lanczos_min_pct: Option<u32>,
    /// P7 — NVENC spatial AQ (`ROOMLERD_NVENC_SPATIAL_AQ`).
    /// Built-in default: OFF (AQ softens desktop text); `Some(true)`
    /// restores it for camera-heavy hosts.
    #[serde(default)]
    pub nvenc_spatial_aq: Option<bool>,
    /// P7 — CQ sharpening steps granted at deep resolution rungs
    /// (`ROOMLERD_SCALE_CQ_BOOST`). Built-in default: 4; 0 disables.
    #[serde(default)]
    pub scale_cq_boost: Option<u32>,
    /// P7 — idle native-rung refinement: lift the resolution cap when the
    /// scene settles so text is crisp at rest
    /// (`ROOMLERD_IDLE_REFINE`). Built-in default: on (Smoother scope).
    #[serde(default)]
    pub idle_refine: Option<bool>,
    /// P7 — idle refinement on Balanced+relay sessions (lifts the B1
    /// physics cap at idle) (`ROOMLERD_IDLE_REFINE_BALANCED`).
    /// Built-in default: ON since P7c (was opt-in at v1).
    #[serde(default)]
    pub idle_refine_balanced: Option<bool>,
    /// HW-downscale Phase B — GPU scale-before-readback on D3D11 capture
    /// backends (`ROOMLERD_GPU_SCALE`). Built-in default: ON; off
    /// reverts to the Phase-A CPU resample (a field A/B in one flip).
    #[serde(default)]
    pub gpu_scale: Option<bool>,
    /// FR-33 — probe each LAN prefix for a VPN split-prefix capture and
    /// surface it (`ROOMLERD_OVERLAY_LAN_CAPTURE_PROBE`). Built-in default:
    /// ON; a read-only route lookup per LAN address per netstate snapshot.
    #[serde(default)]
    pub overlay_lan_capture_probe: Option<bool>,
    /// FR-35 — let the constrained (relay) ceiling grow above the nominal on
    /// delivery evidence and remember the pair's stable rate
    /// (`ROOMLERD_RELAY_CEILING_LEARN`). Built-in default: ON.
    #[serde(default)]
    pub relay_ceiling_learn: Option<bool>,
    /// FR-36 — capture the scanout framebuffer via DRM/KMS, below the
    /// compositor (`ROOMLERD_DRM_CAPTURE`). Built-in default: **OFF**. The only
    /// backend that can see a Wayland desktop, a locked screen or the login
    /// greeter — but it carries no damage information, so turning it on where
    /// X11 works costs the FR-29 idle-CPU win. Restart required.
    #[serde(default)]
    pub drm_capture: Option<bool>,
    /// FR-36 — inject input through `/dev/uinput`, below the compositor
    /// (`ROOMLERD_UINPUT`). Built-in default: **OFF**. Pair with `drm_capture`
    /// on a Wayland host: XTest reaches Xwayland clients only, so without this
    /// a captured Wayland session is read-only. ⚠️ A uinput device is
    /// host-global and injects into whatever has focus. Restart required.
    #[serde(default)]
    pub uinput: Option<bool>,
    /// FR-45 — capture a Wayland desktop through xdg-desktop-portal
    /// ScreenCast and PipeWire (`ROOMLERD_PORTAL_CAPTURE`). Built-in default: **OFF** — the
    /// portal is ATTENDED-only (needs a logged-in user; the first use shows
    /// that user a consent dialog), so defaulting it on would leave an
    /// unattended host waiting on a dialog nobody will answer. Tried after
    /// DRM, before X11. Restart required.
    #[serde(default)]
    pub portal_capture: Option<bool>,
    /// FR-45 P4 — inject input through the portal's RemoteDesktop interface,
    /// riding the SAME session as the portal's capture (`ROOMLERD_PORTAL_INPUT`).
    ///
    /// Unset, it depends on who chose the portal arm (FR-93 P4b):
    /// - the **automatic** portal (`wayland_auto`: a per-user session where
    ///   mutter is absent, such as KDE) asks for remote control, seeing and
    ///   controlling, in its one dialog. `false` keeps it a screen share.
    /// - a **configured** `portal_capture` takes input only with this key
    ///   `true`. An input session needs its own grant and restore token, so
    ///   switching it on makes an already-granted screen share ask again.
    ///
    /// Either way, a person who refuses remote control is then asked for the
    /// screen only: input never costs capture. On a configured mutter arm
    /// (`mutter_capture`) it means mutter's own RemoteDesktop. Restart required.
    ///
    /// ⚠️ Measured 2026-09-01: on GNOME this key is NOT sufficient on its own. The
    /// consent dialog carries a SEPARATE "Allow Remote Interaction" switch
    /// that is OFF by default, and a human who just clicks "Share" grants
    /// capture only — the session then reports no input and runs view-only.
    #[serde(default)]
    pub portal_input: Option<bool>,
    /// FR-45 P5 - take screencast frames from `org.gnome.Mutter.ScreenCast`
    /// DIRECTLY instead of the desktop portal (`ROOMLERD_MUTTER_CAPTURE`).
    /// Built-in default: **OFF**.
    ///
    /// For hosts where no portal backend can run at all - measured on WSL2,
    /// where `xdg-desktop-portal-gnome` exits without a GNOME session while
    /// mutter itself works. GNOME-only.
    ///
    /// **UNATTENDED: this shows NO consent dialog.** Its peer in *behaviour*
    /// is `drm_capture`, not `portal_capture`. Restart required.
    ///
    /// ⚠️ **Inert unless `portal_capture` is on as well.** It is a MODE of the
    /// portal backend, read inside it (`capture/portal/backend.rs`), and the
    /// capture cascade only enters that backend under `portal_capture`
    /// (`capture/mod.rs`) — FR-45 field-verified P5 with both keys set. Set
    /// alone it does nothing: the cascade falls through to X11, which on a
    /// Wayland session is Xwayland's EMPTY root — a live stream of a black
    /// picture, with nothing anywhere saying why. The vmtest Ubuntu lane ran
    /// that way for weeks (#1719).
    #[serde(default)]
    pub mutter_capture: Option<bool>,
    /// FR-56 P4 - capture ONE application window instead of the whole monitor
    /// (`ROOMLERD_WINDOW_CAPTURE`). Built-in default: **OFF**.
    ///
    /// The RAIL-shaped half of Remote Apps: the viewer sees one app rather
    /// than the desktop.
    ///
    /// **Attended by construction** - the portal answers this by showing the
    /// person at the screen a WINDOW PICKER, and nothing on the agent side can
    /// name a window (GNOME refuses `Introspect.GetWindows`). On a host with
    /// nobody at it the capture simply never starts. Restart required.
    #[serde(default)]
    pub window_capture: Option<bool>,
    /// FR-93 — name a Wayland desktop that nothing on this device may capture,
    /// instead of calling the host headless or streaming black
    /// (`ROOMLERD_WAYLAND_AWARE`). Built-in default: **ON**.
    ///
    /// It switches no capture on. With every Wayland arm off, a root daemon
    /// reported `no_display` ("headless") for a host with GNOME on its seat —
    /// a root unit has none of the session's variables — and a per-user daemon
    /// streamed Xwayland's empty root window: a live black picture with no
    /// reason given. With this on, both report `wayland_not_enabled` and name
    /// the keys that would capture it. `false` is the kill switch: the
    /// behaviour before FR-93, unchanged. Restart required.
    #[serde(default)]
    pub wayland_aware: Option<bool>,
    /// FR-93 P2 (decision D1) — a per-user install in a Wayland session,
    /// with no capture key set, switches capture on by itself
    /// (`ROOMLERD_WAYLAND_AUTO`). Built-in default: **ON**.
    ///
    /// The automatic arm is mutter's own screencast, which asks nobody (GNOME),
    /// and where mutter is absent the desktop portal, which asks the person at
    /// the screen once and restores their answer afterwards (FR-93 P2d-3). It
    /// asks for remote control, unless `portal_input` is `false` (P4b). A
    /// root (system) install never switches an arm on by itself: D1 keeps DRM
    /// and uinput opt-in there until a desktop companion ships for non-Debian
    /// hosts. Any capture key set, to anything, takes the choice back. `false`
    /// is the kill switch: the behaviour before P2, unchanged. Restart
    /// required.
    #[serde(default)]
    pub wayland_auto: Option<bool>,
    /// FR-95 P2 — the SYSTEM half of `wayland_auto`
    /// (`ROOMLERD_WAYLAND_AUTO_SYSTEM`). A root install on a Wayland desktop,
    /// with no capture key set, switches DRM and uinput on by itself where the
    /// person at the screen can be told they are being viewed (the companion,
    /// or the desktop's notifications), and for their own session only: it
    /// reads the screen while that session is on it, unlocked, and never the
    /// greeter or the lock screen. Built-in default: **ON**. `false` is the
    /// kill switch: the behaviour before FR-95. `wayland_auto = false` turns it
    /// off too. Restart required.
    #[serde(default)]
    pub wayland_auto_system: Option<bool>,
    /// FR-113 P1 — the same system half for an **X11** desktop
    /// (`ROOMLERD_X11_AUTO_SYSTEM`): a root install, with no capture key set,
    /// switches DRM and uinput on by itself for the person's X11 session on
    /// screen, on the same terms (told first; read only while that session is
    /// on screen, unlocked; never the greeter or the lock screen), and only
    /// where the desktop reports its lock to logind (GNOME, KDE): any other
    /// X11 desktop is refused with `x11_not_enabled`. It skips an idle X11
    /// desktop's unchanged frames by dense rows. Built-in default:
    /// **ON**. `false` is the kill switch: 0.4.143 exactly (no picture of an
    /// X11 seat by default, `no_display`). `wayland_auto = false` turns it off
    /// too. Restart required.
    #[serde(default)]
    pub x11_auto_system: Option<bool>,
    /// FR-93 P4 — a mutter screencast is driven by mutter's own RemoteDesktop,
    /// which takes the viewer's mouse and keyboard (`ROOMLERD_MUTTER_INPUT`).
    /// Built-in default: **ON**.
    ///
    /// It asks nobody, like the mutter screencast it drives, so it follows that
    /// arm: the automatic one (`wayland_auto`, a per-user GNOME session) carries
    /// input; a configured one (`mutter_capture`) carries it only with
    /// `portal_input` too, input staying opt-in wherever the operator chose the
    /// arm. `false` is the kill switch: mutter capture is view-only again, the
    /// behaviour before P4. Restart required.
    #[serde(default)]
    pub mutter_input: Option<bool>,
    /// FR-29 — skip the XShm readback when XDAMAGE proves the screen is
    /// unchanged (`ROOMLERD_X11_DAMAGE`). Built-in default: ON; took a Linux
    /// host's idle capture from 45.8 % of a core to 2.8 %. Restart required.
    #[serde(default)]
    pub x11_damage: Option<bool>,
    /// FR-40 — honour `rc:agent.key_rotate` (an admin retiring this device's
    /// overlay key from the dashboard; `ROOMLERD_OVERLAY_KEY_ROTATION`).
    /// Built-in default: ON. A kill switch for a defective implementation,
    /// not a gate — the order mints locally and leaks nothing.
    #[serde(default)]
    pub overlay_key_rotation: Option<bool>,
    /// P7 — long-edge cap for the refined rung
    /// (`ROOMLERD_IDLE_REFINE_MAX_EDGE`). Built-in default: 0 = full
    /// native.
    #[serde(default)]
    pub idle_refine_max_edge: Option<u32>,
    /// FR-35 — upper bound (kbps) for the learned relay ceiling
    /// (`ROOMLERD_RELAY_MAX_HI_KBPS`). Built-in default: 8000; 0 = learning
    /// off.
    #[serde(default)]
    pub relay_max_hi_kbps: Option<u32>,
    /// P7c — encoded-size floor (KiB) for a frame to count as motion in
    /// the idle-refine machine; smaller deltas (caret, keystrokes) are
    /// invisible to it (`ROOMLERD_IDLE_REFINE_MIN_FRAME_KB`).
    /// Built-in default: 12; 0 = every real frame counts.
    #[serde(default)]
    pub idle_refine_min_frame_kb: Option<u32>,
    /// P8a-2 — MAJOR-motion area floor (permille of the frame) on
    /// tracked-damage backends: only damage at/above it can restore the
    /// resolution cap; smaller damage (typing, popups, windowed
    /// terminal scrolls) stays at native
    /// (`ROOMLERD_IDLE_REFINE_MAJOR_AREA_PERMILLE`). Built-in
    /// default: 400 (40 %); 0 = any non-empty tracked damage counts.
    #[serde(default)]
    pub idle_refine_major_area_permille: Option<u32>,
    /// P8a-2 — up-flip settle (ms) on tracked-damage backends: the cap
    /// lifts this long after the last major-damage frame
    /// (`ROOMLERD_IDLE_REFINE_SETTLE_MS`). Built-in default: 500;
    /// clamped 100-5000.
    #[serde(default)]
    pub idle_refine_settle_ms: Option<u32>,
    /// Phase B — the tracked settle on CONSTRAINED transports
    /// (`ROOMLERD_IDLE_REFINE_SETTLE_CONSTRAINED_MS`). Built-in
    /// default: 1200 (2000 before the constrained HRD trim bounded the
    /// refine IDR); clamped 100-10000. The Up must outlast its own
    /// refined IDR's transmission time on the link it rides.
    #[serde(default)]
    pub idle_refine_settle_constrained_ms: Option<u32>,
    /// Constrained-motion CQ relief (softening steps applied at the
    /// resolution rung of a RELAY session —
    /// `ROOMLERD_CONSTRAINED_CQ_RELIEF`). Built-in default: 4;
    /// 0 = no relief; clamped 0-12. Field 2026-08-21: the P7 sharpening
    /// bias at the constrained rung produced frames too big for the
    /// clamped pipe to drain per frame interval — the "9 fps during
    /// motion" equilibrium.
    #[serde(default)]
    pub constrained_cq_relief: Option<u32>,
    /// Constrained send-queue byte budget, in milliseconds of the relay
    /// ceiling (`ROOMLERD_CONSTRAINED_QUEUE_MS`). Built-in default:
    /// 450; 0 = unbounded (pre-rc.442 posture); clamped 0-2000. Bounds
    /// the viewer lag a relay session can accumulate in queued frames.
    #[serde(default)]
    pub constrained_queue_ms: Option<u32>,
    /// HRD/VBV window for constrained sessions, percent of maxrate
    /// (`ROOMLERD_CONSTRAINED_HRD_PCT`). Built-in default: 200 (the
    /// rc.234 window — rc.442's 75 % default was reverted in rc.443
    /// after av1_qsv died on an over-budget forced IDR); clamped 25-200.
    /// Sub-100 values are per-host experiments only.
    #[serde(default)]
    pub constrained_hrd_pct: Option<u32>,
    /// 2026-08-26 drag-latency P1 — DIRECT-path send-queue byte budget,
    /// in milliseconds of the AIMD's live target
    /// (`ROOMLERD_DIRECT_QUEUE_MS`). Built-in default: 150; 0 =
    /// unbounded (the pre-P1 posture); clamped 0-2000. Bounds the
    /// standing queue a drag burst can build on a direct session — the
    /// field "sluggish, bulky" lag.
    #[serde(default)]
    pub direct_queue_ms: Option<u32>,
    /// 2026-08-26 drag-latency P4 — HRD/VBV window for DIRECT sessions,
    /// percent of maxrate (`ROOMLERD_DIRECT_HRD_PCT`). Built-in
    /// default: 100 (half the rc.234 2× window — the 2× reservoir
    /// legalised the drag-start burst that became the standing queue);
    /// clamped 25-200. `av1_*` encoders are floored at 200 regardless
    /// (rc.443 — Intel AV1 VDENC errors on an over-reservoir IDR).
    #[serde(default)]
    pub direct_hrd_pct: Option<u32>,
    /// 2026-08-26 drag-latency P4 — area-scaled AIMD bitrate floor
    /// (`ROOMLERD_AREA_MIN_BITRATE`). Default ON: the flat 1.5 Mbps
    /// floor was a 1080p legibility tuning and is mush at 5+ MPix; the
    /// scaled floor is ~3.1 M at 2880×1800, capped 4 M, direct-only.
    /// `false` restores the flat floor.
    #[serde(default)]
    pub area_min_bitrate: Option<bool>,
    /// 2026-08-27 drag-latency P2 — measured-rate stage 1
    /// (`ROOMLERD_MEASURED_CEILING`). Default ON: the bitrate
    /// ceiling is clamped to 85 % of the session's MEASURED drain rate
    /// while an estimate holds, so the encoder converges just under the
    /// pipe instead of congesting the send queue on every burst (the
    /// "chunky" production skips). Only ever lowers the nominal
    /// ceiling; confidence decays after 60 s without evidence. `false`
    /// = observe-and-report only (the pre-P2 posture).
    #[serde(default)]
    pub measured_ceiling: Option<bool>,
    /// FR-59 P1 — the AIMD's legibility floor descends toward a MEASURED
    /// pipe on a constrained transport (`ROOMLERD_SLOW_LINK_FLOOR`).
    /// Built-in default: on. The flat 1.5 Mbps floor is calibrated for
    /// the 2-9 Mbps band every measured relay sat in; on a slower link it
    /// is not a floor but a PIN, because it is also where the
    /// multiplicative decrease bottoms out. Evidence-gated: with no held
    /// goodput estimate the nominal floor stands. `false` = flat floor.
    #[serde(default)]
    pub slow_link_floor: Option<bool>,
    /// FR-62 A1 — in-place encoder rate changes (QSV) + corrected NVENC HRD
    /// sizing. Default OFF; ships inert. See `encoder_inplace_rate` in the
    /// config surface.
    #[serde(default)]
    pub encoder_inplace_rate: Option<bool>,
    /// Pin remote-control's ICE to a TURN relay so the encoder runs its
    /// CONSTRAINED posture on demand. Default OFF. A diagnostic pin that
    /// degrades an otherwise-direct session — see `ice_relay_tcp` in the
    /// config surface.
    #[serde(default)]
    pub ice_relay_tcp: Option<bool>,
    /// FR-148 P4 — the carrier rank: `0` (unset; off, as before), `prio`, `1` or `route`.
    /// On, a remote-desktop session whose mesh link to the viewer is not direct ranks its
    /// mesh candidates below every relay; `1` also marks them ` network-cost 999`, and
    /// `route` (D49) is `1`, ranking pairs by their route. Env `ROOMLERD_RC_CARRIER_RANK`, read
    /// once per session. Local only. Temporary: FR-148 P5 deletes it.
    #[serde(default)]
    pub rc_carrier_rank: Option<String>,
    /// FR-148 P1 — the path model's switch: `off`, `shadow` (unset; the
    /// default) or `on`. `on` lets the path model's entry decide the opening
    /// of a constrained remote-desktop session (D25, D26). Env
    /// `ROOMLERD_PATH_MODEL`, read once per session. Local only.
    #[serde(default)]
    pub path_model: Option<String>,
    /// FR-148 D46 — the in-flight budget's switch: `off` (unset; the
    /// default), `shadow` or `on`. `shadow` computes the budget on the
    /// data-channel pumps and writes its fields on the `path delivery` line;
    /// it holds nothing. `on` (D46 B3) holds a relayed session's frames. Env
    /// `ROOMLERD_INFLIGHT_BUDGET`, read once per session. Local only.
    #[serde(default)]
    pub inflight_budget: Option<String>,
    /// FR-148 P4b-3 (D55) — the deadline-limited video channel's switch:
    /// `off` (unset; the default), `shadow` or `on`. `on` sends a framed
    /// session's video on the viewer's `video-deadline` channel when its
    /// carrier is TCP somewhere, switching at a key frame, and drops a frame
    /// older than D there; `shadow` only logs and counts what `on` would do.
    /// Env `ROOMLERD_VIDEO_DEADLINE`, read once per pump. Local only.
    #[serde(default)]
    pub video_deadline: Option<String>,
    /// FR-148 P0 step 4b (D37) and P3 (D94) — the path probe's switch: `off`
    /// (unset; the default), `open` or `session`. `open` runs the train
    /// beside the open of a session that leads its FFmpeg data-channel
    /// pipeline, and writes a line at each session entry point that runs no
    /// train, saying why (4b-7, 4b-8). `session` (P3-3) is `open`, and probes
    /// in the session on both data-channel pumps that move only the shadow
    /// model's bracket; an agent before P3-3 reads it as `off`. Env
    /// `ROOMLERD_PATH_PROBE`, read once per pump and at each entry point.
    /// Local only.
    #[serde(default)]
    pub path_probe: Option<String>,
    /// Bitrate ceiling for a CONSTRAINED (relay) remote-control transport,
    /// kbps. Built-in default 3000; clamped 100-100000. See `relay_max_kbps`
    /// in the config surface.
    #[serde(default)]
    pub relay_max_kbps: Option<u32>,
    /// FR-63 — open a session with slow-start instead of committing to a
    /// constant rate. Default OFF (a controller change ships behind evidence).
    /// See `rate_slow_start` in the config surface.
    #[serde(default)]
    pub rate_slow_start: Option<bool>,
    /// FR-70 M1 — the encoder runs on its own OS thread per session behind a
    /// command channel instead of `block_in_place` on a runtime worker.
    /// Default ON since 0.4.70 (M1c met its gate on 0.4.69); `false` restores
    /// the inline encode. See `media_thread`.
    pub media_thread: Option<bool>,
    /// FR-65 P0 — the pump stall watch. Default ON. See `pump_stall_watch`.
    #[serde(default)]
    pub pump_stall_watch: Option<bool>,
    /// FR-65 P0 — the stall threshold in ms. Built-in default 100; clamped
    /// 10-5000. See `pump_stall_warn_ms` in the config surface.
    #[serde(default)]
    pub pump_stall_warn_ms: Option<u32>,
    /// FR-65 — run a CONSTRAINED encoder rebuild off the pump thread too.
    /// Default ON. See `bg_rebuild_constrained` in the config surface.
    #[serde(default)]
    pub bg_rebuild_constrained: Option<bool>,
    /// FR-59 P1 — absolute stop for that relief, bps
    /// (`ROOMLERD_SLOW_LINK_MIN_BITRATE`). Built-in default: 200000;
    /// clamped 50000-1500000. Below roughly this a full-resolution frame
    /// is illegible at any QP and the honest lever is fewer PIXELS.
    #[serde(default)]
    pub slow_link_min_bitrate: Option<u32>,
    /// FR-59 P2 — denominate the CONSTRAINED send-queue byte budget in
    /// the MEASURED drain rate rather than the nominal relay ceiling
    /// (`ROOMLERD_CONSTRAINED_QUEUE_MEASURED`). Built-in default: on. A
    /// budget in milliseconds is a lie unless the bits-per-second it
    /// divides by is the pipe's: 450 ms of a nominal 3 Mbps is 168750
    /// bytes, which on a measured 395 kbps link is 3.4 SECONDS of queue.
    /// A measurement may only ever LOWER the reference. `false` =
    /// pre-FR-59 (once-resolved nominal budget).
    #[serde(default)]
    pub constrained_queue_measured: Option<bool>,
    /// FR-59 P6 — a held goodput measurement far below the FR-35
    /// learned/seeded ceiling abandons it back to the nominal band
    /// (`ROOMLERD_SEED_CONTRADICTION`). Built-in default: on. The rate
    /// memory keys on the nominated pair's remote address, which on a
    /// relayed session is the RELAY's — so one fast day writes a number
    /// later sessions through that relay inherit for 7 days regardless of
    /// the client's own network. `false` = keep the seed until the AIMD
    /// walks it down.
    #[serde(default)]
    pub seed_contradiction: Option<bool>,
    /// FR-59 P3 — the VIEWER's own report of what is arriving (bytes/s
    /// received, and how much its transit queue grew) drives the
    /// constrained rate loop (`ROOMLERD_VIEWER_RATE_CLAMP`). Built-in
    /// default: on. This is the signal the agent cannot produce for
    /// itself: on a relayed path its send channel reads empty while
    /// seconds of video sit in the relay and the carrier. Needs no clock
    /// probe, so it survives the links where FR-15's age report is
    /// absent or rejected. `false` = observe-and-report only.
    #[serde(default)]
    pub viewer_rate_clamp: Option<bool>,
    /// FR-59 P4 — a transit queue too deep to cut our way out of is
    /// DRAINED by pausing production for a bounded, sub-second window
    /// (`ROOMLERD_QUEUE_DRAIN`). Built-in default: on. A rate cut alone
    /// drains a queue at capacity minus inflow, the slowest possible way:
    /// converging to 90% of a 400 kbps pipe clears a 2 s backlog at
    /// 40 kbps, i.e. over ~20 s. Pausing sets inflow to zero, so it
    /// clears in the ~2 s it represents. No forced keyframe on resume - a
    /// pause loses no frames. `false` = rate control only.
    #[serde(default)]
    pub queue_drain: Option<bool>,
    /// FR-79 V5b — only a measurement is evidence about the rate
    /// (`ROOMLERD_MEASURED_EVIDENCE`). Built-in default: on. A transit stall is
    /// judged against a live reading and never the prior's stand-in, a later
    /// delivery at twice a reading takes the reading out, a hold reaches the
    /// pair memory only if a valid window carried it, the memory records a
    /// reading or nothing, and a growing viewer queue counts only while the
    /// sender offered more than arrived. `false` = V5a's rules.
    #[serde(default)]
    pub measured_evidence: Option<bool>,
    /// FR-59 P5 — a constrained session whose pair the rate memory
    /// remembers as SLOW opens with fewer pixels and fewer frames
    /// (`ROOMLERD_SLOW_LINK_PROFILE`). Built-in default: on. The bitrate
    /// levers can make the encoder track a 400 kbps pipe; they cannot make
    /// 1920x1200 at 30 fps legible through it (~1.7 KB per frame).
    /// Resolved ONCE at pump start, never as a mid-session rung, because
    /// every rung flip pays a blocking encoder open. `false` = open at the
    /// normal size regardless.
    #[serde(default)]
    pub slow_link_profile: Option<bool>,
    /// FR-59 P5 — remembered rate at or below which that profile engages,
    /// bps (`ROOMLERD_SLOW_LINK_PROFILE_BPS`). Built-in default: 1000000;
    /// 0 = never engage. A pair with NO memory never engages it: an
    /// unknown link is not a slow one.
    #[serde(default)]
    pub slow_link_profile_bps: Option<u32>,
    /// 2026-08-27 drag-latency P3 — background encoder rebuild
    /// (`ROOMLERD_BG_REBUILD`). Default ON: on encoders with no
    /// in-place bitrate reconfigure (QSV/AMF), a bitrate change opens
    /// the replacement on a blocking thread while the current encoder
    /// keeps producing, then swaps between frames — no mid-drag stall,
    /// and rate drops land DURING motion as smaller frames instead of
    /// production skips. `false` restores the rc.445 motion-defer
    /// (applies held until 1.2 s of quiet, then a blocking re-open).
    #[serde(default)]
    pub bg_rebuild: Option<bool>,
    /// 2026-08-27 drag-latency P5 — parallel colour conversion
    /// (`ROOMLERD_PAR_CONVERT`). Default ON: big frames run the
    /// BGRA→NV12/I444 convert in row bands across threads
    /// (byte-identical output, roughly halves the convert share of the
    /// encode time at 2880×1800+). `false` restores the single-threaded
    /// call.
    #[serde(default)]
    pub par_convert: Option<bool>,
    /// 2026-08-27 drag-latency P5 — fps-first cadence pacing on HW
    /// encoders (`ROOMLERD_FPS_PACE`). Default ON: when the encoder
    /// can't hold target fps, the pump consumes frames on an even grid
    /// at the sustainable rate (quantized to 5 fps, floor 15) instead of
    /// letting the capture layer drop ~33 % at random phases — even
    /// cadence beats a higher-but-jittery rate. While engaged the
    /// encode-pressure bitrate factor is masked at 1.0 (pixels-bound HW
    /// encode time doesn't respond to bitrate); the resolution tier
    /// stays the second lever. `false` restores the unpaced pre-P5
    /// behaviour.
    #[serde(default)]
    pub fps_pace: Option<bool>,
    /// 2026-08-27 FR-10 — relay IDR thrift
    /// (`ROOMLERD_RELAY_IDR_THRIFT`). Default ON: constrained (relay)
    /// sessions suppress the idle-settle keyframe (a quality refresh, not
    /// a correctness need on a reliable DC — the request-driven resync
    /// stays) and space deferred bitrate re-opens to ≥15 s unless the
    /// move is ≥40 % — each such IDR was a single ~300 KB frame ≈
    /// 1.2–1.5 s of a ~2 Mbps relay (the CORPLAP-3 "bulky" lumps). `false`
    /// restores the previous relay behaviour. Direct sessions unaffected.
    #[serde(default)]
    pub relay_idr_thrift: Option<bool>,
    /// FR-15 — constrained-transport age feedback (2026-08-27). Default
    /// ON: the viewer reports the paint age of the frames it actually
    /// showed, the agent learns the session floor, and sustained excess
    /// over it caps send-fps AND feeds the AIMD a congestion sample. It
    /// exists because a relay backlog lives BELOW every agent counter:
    /// field 2026-08-27 measured 1000 ms of viewer age against a 26 KB
    /// agent queue.  = the open-loop 0.4.7 relay posture. Direct
    /// sessions are unaffected (they have the measured ceiling + byte
    /// gate). Env: ROOMLERD_RELAY_AGE_FEEDBACK. Restart required.
    #[serde(default)]
    pub relay_age_feedback: Option<bool>,
    /// How long ONE frame may sit inside the DataChannel send call before
    /// the pump treats it as congestion, ms (default 250; 0 disables).
    ///
    /// `send_wait` measures the pipe's refusal to drain directly — no clock,
    /// no viewer, both transports — so it is the one congestion signal that
    /// still works on a relay, where the goodput clamp is off and the age
    /// loop rides a probe the congestion itself biases. Acted on for
    /// CONSTRAINED sessions only. Env: ROOMLER_NODE_SEND_STALL_MS.
    #[serde(default)]
    pub send_stall_ms: Option<u32>,
    /// rc.445 — restore the pre-rc.445 Priority-dial resolution caps
    /// (Smoother 1024 everywhere / Balanced 1280 on relay;
    /// `ROOMLERD_PRIORITY_RES_CAP`). Default OFF: every mid-motion
    /// rung flip costs a blocking encoder open (0.65-0.87 s measured on
    /// Iris Xe) and the field verdict was "never flipping beats the
    /// rung"; the dial's bit-shedding moved to the rebuild-free ceiling
    /// factors below.
    #[serde(default)]
    pub priority_res_cap: Option<bool>,
    /// rc.445 — Smoother's bitrate-ceiling factor, percent
    /// (`ROOMLERD_SMOOTHER_RATE_PCT`). Built-in default: 70; clamped
    /// 30-100. A lower ceiling makes the HRD raise QP during motion
    /// continuously (smaller frames, steadier fps) with zero rebuilds;
    /// at-rest quality is untouched.
    #[serde(default)]
    pub smoother_rate_pct: Option<u32>,
    /// rc.445 — Balanced's bitrate-ceiling factor, percent
    /// (`ROOMLERD_BALANCED_RATE_PCT`). Built-in default: 85; clamped
    /// 30-100.
    #[serde(default)]
    pub balanced_rate_pct: Option<u32>,
    /// HW-downscale Phase A — worker threads for the CPU resampler's
    /// row-banded passes (`ROOMLERD_SCALE_THREADS`). Built-in
    /// default: 1 (inline, no threads spawned); clamped 1-8. A lever for
    /// weak hosts where the Smoother rung's downscale eats the frame
    /// budget; HW-encode hosts have idle cores during motion.
    #[serde(default)]
    pub scale_threads: Option<u32>,
    /// Media-ICE follow-renomination policy
    /// (`ROOMLER_ICE_FOLLOW_RENOMINATION`, raw env in the vendored
    /// webrtc-ice — bridged via a set_var-if-unset shim in `run_cmd`).
    /// `None`/"auto" = built-in upward-only+stale policy (rc.268);
    /// `Some(true)`/"always" = legacy follow-everything (rc.260 —
    /// thrash-prone, diagnostics only); `Some(false)`/"never" = pin to
    /// first nomination (rc.262 semantics).
    #[serde(default)]
    pub ice_follow_renomination: Option<bool>,
    /// Warm-standby keepalive pings on validated-but-unselected media
    /// ICE pairs (`ROOMLER_ICE_WARM_STANDBY`, vendored-crate raw env —
    /// same shim). Built-in default: on.
    #[serde(default)]
    pub ice_warm_standby: Option<bool>,
    /// Deprioritize overlay-TUN host candidates in media ICE
    /// (`ROOMLER_ICE_OVERLAY_HOST_DEPRIORITIZE`, vendored-crate raw
    /// env — same shim). Built-in default: on.
    #[serde(default)]
    pub ice_overlay_host_deprioritize: Option<bool>,
    /// Overlay-carrier-aware constrained detection in the media pumps
    /// (`ROOMLERD_OVERLAY_TIER_DETECT`). Built-in default: on.
    #[serde(default)]
    pub overlay_tier_detect: Option<bool>,
    /// B1 — feed the 15 s overlay RTT probes into the PathMonitor's
    /// quality plane (`ROOMLERD_OVERLAY_RTT_Q`). Q-only — never
    /// eligibility. Built-in default: on (kill switch).
    #[serde(default)]
    pub overlay_rtt_q: Option<bool>,
    /// Multi-region relay PoPs — probe the server-pushed region list (timed
    /// STUN binding per PoP) and report RTTs so the server derives this
    /// node's `relay_home` (`ROOMLERD_RELAY_PROBE`). Built-in default:
    /// on (kill switch).
    #[serde(default)]
    pub relay_probe: Option<bool>,
    /// 2026-08-04 - KeyText modifier neutralization: temporarily release
    /// physically-held Shift/Ctrl/Alt that the remote layout does NOT
    /// want around a scancode tap (fixes '+'->'*' / dead '|' on non-US
    /// hosts), restoring them after (`ROOMLERD_TEXT_MOD_NEUTRALIZE`).
    /// Built-in default: on (kill switch).
    #[serde(default)]
    pub text_mod_neutralize: Option<bool>,
    /// FR-77 P3 — cache the hardware encoder probe across daemon restarts
    /// (`ROOMLERD_CAPS_CACHE`): keyed by GPU + driver + OS build + roomlerd
    /// build, re-probed on any change or after 7 days, and only ever a
    /// result that opened a hardware cell. Built-in: on.
    #[serde(default)]
    pub caps_cache: Option<bool>,
    /// #3267 — when the encoder probe's `base` child dies inside one cell, run
    /// it again and cost that cell rather than the host
    /// (`ROOMLERD_CAPS_LEARN_DENY`). Off puts back one child, whose death means
    /// no hardware. Built-in: on. Read at start.
    #[serde(default)]
    pub caps_learn_deny: Option<bool>,
    /// #3280 — when the encoder probe's first answer ran short of time, try again
    /// by itself, with more time and no restart, giving way to any session
    /// (`ROOMLERD_CAPS_PROBE_RETRY`). Off: that answer stands until the next start.
    /// Built-in: on. Read at start.
    #[serde(default)]
    pub caps_probe_retry: Option<bool>,
    /// FR-119 — offer a viewer that asks a frame rate above 60
    /// (`ROOMLERD_FPS_HIGH`): advertise `fps-high`, and grant a higher rate
    /// only on a direct path, on a rate class this host has proven (or as a
    /// trial), and where the pipe covers it. Built-in: off. Read at start,
    /// with the hello's capabilities, so a change needs a restart.
    #[serde(default)]
    pub fps_high: Option<bool>,
    /// FR-77 — encoder cells this device must not open or advertise,
    /// comma-separated `name:chroma` (`hevc_qsv:yuv444`). Unset = the
    /// built-in list; `none` = deny nothing. Env
    /// `ROOMLERD_ENCODER_CELLS_DENY`. Pushable through remote config: it is
    /// the matrix's kill switch, not a security gate — it only ever REMOVES
    /// cells, so `MANAGE_AGENTS` is enough and no opt-in beyond
    /// `remote_config_enabled` is needed.
    #[serde(default)]
    pub encoder_cells_deny: Option<String>,
    /// FR-119 P2b — frame rates this device must not grant above its usual
    /// rate, comma-separated `name:fps` (`hevc_qsv:120`, `*:144` for every
    /// encoder). Unset = deny nothing. Env `ROOMLERD_FPS_DENY`, read once per
    /// session. Pushable through remote config for the same reason as
    /// `encoder_cells_deny`: it only ever REMOVES rates.
    #[serde(default)]
    pub fps_deny: Option<String>,
    /// FR-118 — keep a captured frame on the GPU until the encoder takes it
    /// (`ROOMLERD_ZERO_COPY`): the SystemContext DXGI arm's frames go to QSV,
    /// the WGC arm's to NVENC, and on macOS the display stream's IOSurfaces to
    /// VideoToolbox, each without a CPU copy once the capability probe has
    /// proven that encoder's GPU-input form. `true` takes it on every proven
    /// cell, `false` on none; unset (the built-in) only on the cells on the
    /// agent's built-in default list (FR-132 P2), and that list is empty for
    /// now, so unset is off. Read when a capture or an encoder
    /// opens and by the probe, so a change needs a restart. On a supervised Mac
    /// the root's value binds the GUI worker.
    #[serde(default)]
    pub zero_copy: Option<bool>,
    /// FR-130 — every encoder writes the colour description it converted
    /// with (the BT.601 matrix at limited range) into its stream
    /// (`ROOMLERD_COLOR_DESCRIPTION`), so a decoder stops guessing BT.709 for
    /// an HD picture and shifting every saturated colour. Built-in: on;
    /// `false` writes the undescribed stream every earlier agent sent. Read at
    /// every encoder open and by the probe, so a change needs a restart. On a
    /// supervised Mac the root's value binds the GUI worker.
    #[serde(default)]
    pub color_description: Option<bool>,
    /// FR-118 — GPU-input cells this device must not open, comma-separated
    /// `name:gpu` (`hevc_qsv:gpu`). Unset or `none` = deny nothing. Env
    /// `ROOMLERD_ZERO_COPY_DENY`, read by the probe and at every encoder open.
    /// Pushable through remote config (FR-132 P1) for the reason the two
    /// denylists above are: it only ever REMOVES a GPU form, so it is the
    /// fleet's kill switch for a GPU-input cell once a cell is on by default.
    /// `zero_copy` itself is NOT pushable (FR-132 decision 1).
    #[serde(default)]
    pub zero_copy_deny: Option<String>,
    /// FR-135 §7.1 — media paths a session must run on their OLD code,
    /// comma-separated (`media_plan`, `stats`, … one name per FR-135 phase).
    /// Unset or `none` = no entries. Entries match whole names, never a prefix;
    /// an unknown name is ignored. LIVE: read at each session's open, so the
    /// next session runs the new value with no restart. Pushable through remote
    /// config: a push can send sessions back to code they already ran, or clear
    /// the list to the defaults, never turn new code on early. Pushed and local
    /// values share this one key, so a cleared push also clears an entry set
    /// here, as `zero_copy_deny`'s does. On a supervised Mac the root's entries
    /// travel with each session to the GUI worker that builds it. Beats
    /// `rc_media_canary`. Temporary: it is removed when FR-135's last old path
    /// is deleted.
    #[serde(default)]
    pub rc_media_legacy: Option<String>,
    /// FR-135 §7.1 — media paths a session runs on their NEW code before the
    /// built-in default does, comma-separated, the same names as
    /// `rc_media_legacy`. LOCAL ONLY: never pushable, because turning a path on
    /// stays a decision made on the device or by a release. Live like
    /// `rc_media_legacy`, which it loses to. Temporary, like it.
    #[serde(default)]
    pub rc_media_canary: Option<String>,
    /// FR-119 P2b-10 — how NVENC splits a frame across its engines above
    /// 60 fps: `auto` (unset; the driver picks the number of strips), `off`
    /// (never ask, as before P2b-10), or a strip count `2`–`4` (applied only
    /// on a GPU with that many engines). Env `ROOMLERD_NVENC_SPLIT`, read at
    /// every encoder open. Local only: the fleet's kill switch for a rate is
    /// `fps_deny`.
    #[serde(default)]
    pub nvenc_split: Option<String>,
    /// FR-148 P2 (FR-62 A5) — the rate control an HEVC or H.264 QSV encoder
    /// opens in: `cbr` (unset; constant bitrate, as before) or `qvbr` (the
    /// target at 0.9 × the cap, under the cap, at the open's quality; a driver
    /// that refuses it opens as `cbr`). Env `ROOMLERD_QSV_RATE_MODE`, read at
    /// every encoder open. Local only: turning new encoder code on stays the
    /// device's decision, or a release's. Temporary: FR-148 P5 deletes it.
    #[serde(default)]
    pub qsv_rate_mode: Option<String>,
    /// FR-77 P4 — pin the VAAPI render node (`ROOMLERD_VAAPI_DEVICE`,
    /// e.g. `/dev/dri/renderD129`). Unset = the first node libva opens, in
    /// order `/dev/dri/renderD128`…`renderD135`. Read once per process at
    /// the first VAAPI open.
    #[serde(default)]
    pub vaapi_device: Option<String>,
    /// FR-78 P1 — pin the DXGI adapter index the D3D12 video-encode device
    /// opens on (`ROOMLERD_D3D12_ADAPTER`, e.g. `1`). Unset = adapters
    /// `0`…`3` in order, the first FFmpeg accepts. Windows only.
    #[serde(default)]
    pub d3d12_adapter: Option<String>,
    /// FR-78 P1 — pin the Vulkan physical device by index or name
    /// (`ROOMLERD_VULKAN_DEVICE`, e.g. `1` or `NVIDIA GeForce RTX 5090`).
    /// Unset = the loader's default device.
    #[serde(default)]
    pub vulkan_device: Option<String>,
    /// FR-85 — where screen recordings go. Unset = the per-user default
    /// (`Videos\Roomler` on Windows when local and writable, `~/Movies/Roomler`,
    /// the XDG videos dir + `Roomler`). Validated by
    /// [`crate::recording_dir::validate_record_dir`]. ⚠️ Device-owned: a
    /// server-pushed path would pick where the recorder writes, so it is
    /// structurally absent from `DesiredConfig` (the `record_` prefix test).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_dir: Option<String>,
    /// FR-85 P3 — let a remote controller record this screen. Default OFF.
    /// The recording is made and kept on this device; the controller
    /// downloads it over the session. The agent advertises the `record`
    /// capability only while this is on, so the server never grants
    /// `Permissions::RECORD` to a controller of a device whose owner did not
    /// opt in. Read live: OFF also stops a remote recording in progress.
    /// ⚠️ Device-owned: structurally absent from `DesiredConfig` (the
    /// `record_` prefix test), like `record_dir`.
    #[serde(default)]
    pub record_remote_enabled: bool,
    /// FR-85 P3 — let a remote recording include what the computer plays.
    /// Default OFF, and meaningless without `record_remote_enabled`. The
    /// microphone is never a remote option.
    #[serde(default)]
    pub record_remote_audio: bool,
    /// FR-92 — let a remote controller holding INPUT turn on keep busy here:
    /// mouse patterns that keep this computer active (no screensaver, idle
    /// lock or "Away") until switched off, paused whenever a real person uses
    /// it. Default ON (operator decision, 2026-10-10). Read LIVE: off also
    /// stops a keep-busy in progress, and the capability follows on the next
    /// heartbeat.
    ///
    /// ⚠️ Device-owned: structurally absent from `DesiredConfig` (the
    /// `keep_busy_` twin of the `record_` prefix test), so no server can turn
    /// it back on. ⚠️ While keep busy runs it overrides `power_policy =
    /// never`: injected input is user activity, and user activity defeats
    /// idle sleep.
    #[serde(default = "default_true")]
    pub keep_busy_enabled: bool,
    /// FR-99 — let a remote controller cover this screen with a privacy
    /// curtain during a session: the person in front of it sees a notice, the
    /// controller still sees the desktop. Default OFF. The agent advertises
    /// `privacy-mode` only while this is on, so the server never grants
    /// `Permissions::PRIVACY` for a device whose owner did not opt in — and the
    /// agent re-reads it at every "on" all the same. Read LIVE: off also takes
    /// a curtain that is up down.
    ///
    /// ⚠️ Device-owned: structurally absent from `DesiredConfig` (the
    /// `privacy_` twin of the `record_` prefix test), and set over the
    /// LocalAPI only by the person at the console, whose screen it covers.
    #[serde(default)]
    pub privacy_mode_allowed: bool,
    /// FR-99 P3 — what this device does to its screen when the last remote
    /// session ends: `never` (the default), `auto` (lock when the session
    /// began on a locked screen or with nobody at the computer) or `always`.
    /// Read LIVE: the decision is taken at each session's start and applied
    /// when the last one ends. A fresh Windows service install is written with
    /// `auto` (decision 3, `enrollment::apply_service_install_defaults`); a
    /// config that lacks the key reads `never`.
    ///
    /// ⚠️ Device-owned: absent from `DesiredConfig`, and set over the LocalAPI
    /// only by the person at the console, whose screen it locks. A server may
    /// ask for stricter on a session (P3b), never lower this floor.
    #[serde(default)]
    pub lock_on_end: roomler_ai_remote_control::models::LockOnEnd,
    /// FR-164 — how this device reads its console's lock. Unset or `true`
    /// (the built-in): every caller reads the console session's own lock
    /// state first, and the input desktop's name only where that cannot
    /// answer. `false`, the kill switch: each caller reads what it read
    /// before FR-164. `ROOMLERD_LOCK_FROM_SESSION` wins when set. Read LIVE:
    /// re-seeded after every local `ConfigSet`.
    ///
    /// ⚠️ Device-owned: set at the device, as `lock_on_end` is, never pushed.
    /// Absent from `DesiredConfig`, and set over the LocalAPI only by the
    /// person at the console or the daemon's own account.
    #[serde(default)]
    pub lock_from_session: Option<bool>,
    /// FR-164 P2a — how this device's lock readings wait. Unset or `true`
    /// (the built-in): each kind of reading shares one reading in flight,
    /// which its callers join and wait on for a bounded time. `false`, the
    /// kill switch: every reading is a reading of its own, as before P2a: on
    /// its caller's thread, or on the blocking pool. `ROOMLERD_LOCK_ONE_FLIGHT`
    /// wins when set. Read LIVE: re-seeded after a local `ConfigSet` of the key.
    ///
    /// ⚠️ Device-owned, as `lock_from_session` is: never pushed, absent from
    /// `DesiredConfig`, and set over the LocalAPI only by the person at the
    /// console or the daemon's own account.
    #[serde(default)]
    pub lock_one_flight: Option<bool>,
    /// FR-108 — whether a controller's display match may switch this host's
    /// display mode: `auto` (the default: only while nobody is using this
    /// screen), `always` (whenever asked, rc.191's behaviour) or `never`. Read
    /// LIVE: every request is decided by the value at that moment.
    ///
    /// ⚠️ Device-owned: absent from `DesiredConfig`, and set over the LocalAPI
    /// only by the person at the console, whose screen it would change.
    #[serde(default)]
    pub display_match: DisplayMatchPolicy,
    /// FR-100 P1c — whether this device checks the browser that offers it a
    /// session: `audit` (the default) verifies the controller's signature over
    /// its offer, pins each browser key it sees per user, records the verdict
    /// and refuses nothing; `off` does none of it. `enforce` arrives with P3.
    /// Read LIVE: every offer is judged by the value at that moment.
    ///
    /// ⚠️ Device-owned: absent from `DesiredConfig`, and set over the LocalAPI
    /// only by the person at the console. The device signs its own answers
    /// whatever this says: that protects the browser and costs nothing.
    #[serde(default)]
    pub peer_auth: PeerAuthPolicy,
    /// FR-101 P2b — this device's own floor for the clipboard in a remote
    /// session: `on` (the default), `ask` (only on a session the person here
    /// approves, on a prompt that names it) or `off`. The stricter of this and
    /// the org's policy wins, and the agent masks the grant at every session
    /// start whatever the server sent. Read LIVE: the next session follows,
    /// and the hub is told on the next heartbeat, so a viewer can say why.
    ///
    /// ⚠️ Device-owned: structurally absent from `DesiredConfig`, so no server
    /// can switch back on what the owner switched off.
    #[serde(default)]
    pub rc_clipboard: roomler_ai_remote_control::models::FeaturePolicy,
    /// FR-101 P2b — the same floor for file transfer.
    #[serde(default)]
    pub rc_files: roomler_ai_remote_control::models::FeaturePolicy,
    /// FR-101 P2b — the same floor for this computer's audio.
    #[serde(default)]
    pub rc_audio: roomler_ai_remote_control::models::FeaturePolicy,
    /// FR-101 P1b — keep a plaintext `server_url` (and every `[[orgs]]`
    /// entry's) as written. Without it a loaded `http://` URL to a remote
    /// host is read as `https://` (`roomler_ai_remote_control::server_url`),
    /// so the control socket, the token renewal, the updater and the uploads
    /// all go over TLS. For a lab whose server serves no TLS. Loopback needs
    /// no escape: it is never promoted.
    ///
    /// ⚠️ Device-owned: structurally absent from `DesiredConfig`, and set over
    /// the LocalAPI only from the console. A server that could set it could
    /// talk a device down to plaintext.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_plaintext_server: bool,
    /// B2 — score-driven demotion of degraded-but-live direct carriers
    /// (`ROOMLERD_OVERLAY_DEMOTE`): `off` | `shadow` (compute +
    /// count, never act — the built-in default) | `on` (voluntary MBB
    /// demotions execute). Multi-state, so a string key, not a tribool.
    #[serde(default)]
    pub overlay_demote: Option<String>,
    /// B3 — mid-tier upward probing: srflx/public incumbents probe an
    /// eligible HIGHER tier every ≥120 s via the MBB machinery
    /// (`ROOMLERD_OVERLAY_UPWARD_PROBE`). Built-in default: on.
    #[serde(default)]
    pub overlay_upward_probe: Option<bool>,
    /// Multi-user P3 — concurrent remote-control sessions this agent
    /// advertises (`ROOMLERD_RC_MAX_SESSIONS`, 1–8). Built-in
    /// default: 2. With the P5 shared encoder (default on) same-profile
    /// DC viewers share one capture + encoder; distinct profiles still
    /// run their own — weak-GPU hosts may prefer 1. The server keeps
    /// concurrent INPUT to one holder regardless.
    #[serde(default)]
    pub rc_max_sessions: Option<u32>,
    /// Multi-user P5 — shared-floor encoder for concurrent DC viewers
    /// (`ROOMLERD_SHARED_ENCODER`): same-profile sessions share ONE
    /// capture + encoder with floor-merged rate/dials; `off` reverts to
    /// the rc.302 pump-per-session behaviour. Built-in default: on.
    #[serde(default)]
    pub shared_encoder: Option<bool>,
    /// P4 — ingress filtering of INBOUND overlay packets
    /// (`ROOMLERD_OVERLAY_RPF`): `off` | `warn` (count + log, still
    /// deliver — the built-in default) | `enforce` (drop). Two checks share
    /// the mode: a packet whose SOURCE the sending peer does not own
    /// (forgery), and one whose DESTINATION lies outside the subnets this
    /// node advertises (aiming past a subnet router). Multi-state, so a
    /// string key, not a tribool.
    #[serde(default)]
    pub overlay_rpf: Option<String>,

    /// Most recent version that ran for at least
    /// `CLEAN_RUN_THRESHOLD` seconds before exiting cleanly (or
    /// crashing — the threshold is what gates updates here, not exit
    /// reason). Used by [`should_rollback`] to pick a fallback
    /// target when the current version crash-loops on cold start.
    /// `None` on a fresh install (no prior version to roll back to).
    #[serde(default)]
    pub last_known_good_version: Option<String>,

    /// Consecutive cold-start crashes within `CRASH_WINDOW_SECS` of
    /// each other. Bumped at startup by [`record_crash_at`]; reset
    /// to 0 by [`record_clean_run_at`] once a run survives long
    /// enough.
    #[serde(default)]
    pub crash_count: u32,

    /// Unix timestamp (seconds) of the most recent crash. Compared
    /// against the current time to decide whether the next crash
    /// "extends" the current crash window or starts a new one.
    #[serde(default)]
    pub last_crash_unix: u64,

    /// Set by the rollback path when it fires once. Cleared on next
    /// successful clean run (i.e. when the new-old version has
    /// proven itself stable). Prevents an oscillation loop between
    /// two equally-bad versions: we roll back at most once per
    /// install cycle.
    #[serde(default)]
    pub rollback_attempted: bool,

    /// `true` when the previous run started but never reached the
    /// clean-run threshold AND didn't exit gracefully via Ctrl-C.
    /// Read at startup to decide whether the previous run counts
    /// as a crash for [`record_crash_at`]. Set true by
    /// [`mark_run_starting`] at the top of every run; flipped back
    /// to false by [`record_clean_run_at`] (after the threshold)
    /// or by the graceful-shutdown path (Ctrl-C handler).
    ///
    /// Default `false` so a brand-new install isn't treated as a
    /// crash on its first run.
    #[serde(default)]
    pub last_run_unhealthy: bool,

    /// #3289 — the boot of the OS the last run started in
    /// ([`crate::boot_id::current`]), so the next start can tell a crash from
    /// the OS restarting under the daemon ([`previous_run`]). `None` on a
    /// config an older build wrote, or where the OS cannot say.
    #[serde(default)]
    pub last_run_boot: Option<String>,

    /// Last config-schema version this file was migrated to. Used by
    /// [`migrate`] to decide which migration steps to apply at startup.
    /// `None` (or missing in TOML) on pre-rc.18 configs — those run
    /// through the rc.18 migration set and the field is then persisted.
    /// Forward-compat: future RCs key migrations off this string
    /// (e.g. `match version { Some("0.3.0-rc.18") => apply_rc18_to_rc19, … }`).
    #[serde(default)]
    pub config_schema_version: Option<String>,

    /// Tunnel agent-side allowlist (T2.6). Default is
    /// `enabled` with an empty allowlist — meaning "trust the
    /// server's tenant policy on every `ServerMsg::TcpForwardForward`".
    /// Operators on org-controlled hosts narrow further by populating
    /// `forward_acl.allowlist` in the TOML or disable forwards
    /// entirely with `forward_acl.enabled = false`. See
    /// `agents/roomlerd/src/tunnel/acl.rs` for the matching
    /// semantics.
    #[serde(default)]
    pub forward_acl: AgentForwardAcl,

    /// Remote app selection & launch on virtual-desktop hosts. Default:
    /// enabled with a seeded bash/tmux entry so a headless VD host offers
    /// "New bash session" out of the box. Operators add htop/mc/… per host
    /// in the TOML. The browser only ever sends an allowlist KEY, never a
    /// command line. See `agents/roomlerd/src/apps/`.
    #[serde(default)]
    pub virtual_desktop_apps: crate::apps_config::VirtualDesktopAppsConfig,

    /// Phase 3b: opt into the overlay L3 mesh. Default off — an
    /// `overlay-l3` build only joins the mesh when this is set.
    #[serde(default)]
    pub overlay_enabled: bool,

    /// Multi-org P2c: let SECONDARY `[[orgs]]` entries with
    /// `overlay_mode = "tun"` join their own tenant's mesh, each on its OWN
    /// adapter (`per_org_systun_factory` in roomlerd's overlay.rs; W7c
    /// deleted the shared-TUN mux this once rode). Default off: the P1 stance
    /// (secondaries never join) until the operator opts in. Requires the
    /// secondary to share the primary's `server_url` (same control plane)
    /// and to hold its own WG key; a tenant still on the shared legacy
    /// `/10` can coexist with carved-block orgs, but TWO un-migrated
    /// tenants on one host are refused at TUN registration (renumber one —
    /// `docs/multi-org.md` §4.3). Overrides the PRIMARY's netstack mode
    /// (`ROOMLERD_OVERLAY_NETSTACK_SOCKS`) with its OS TUN; a netstack
    /// secondary keeps its own stack either way (#2493).
    #[serde(default)]
    pub overlay_multi_org: bool,

    /// Loopback SOCKS5 port for THIS org's userspace netstack.
    ///
    /// Netstack mode used to be a process-wide singleton keyed off
    /// `ROOMLERD_OVERLAY_NETSTACK_SOCKS`: one stack, one port, one
    /// `roomler ping` backend, none of it org-scoped. A second org did not
    /// join twice — it replaced the first org's stack under a SOCKS front
    /// still answering on the same port, so a caller dialing for org A was
    /// silently routed by org B.
    ///
    /// Each org now gets its OWN stack and front. The primary keeps reading
    /// the env key (unchanged for every existing host); a secondary sets
    /// `netstack_socks_port` on its `[[orgs]]` entry. Two orgs asking for
    /// the same port is a genuine conflict — one TCP listener — so the
    /// second withholds loudly rather than stealing it.
    #[serde(default)]
    pub netstack_socks_port: Option<u16>,

    /// True on a config produced by [`AgentConfig::for_org`] — a SECONDARY
    /// org's view, not the process's own enrollment.
    ///
    /// `#[serde(skip)]`, so it is never written to or read from disk and a
    /// loaded config is always a primary, which is the truth. It exists
    /// because process-wide env keys belong to the primary alone: a
    /// secondary that inherited them would silently contend for the same
    /// single-instance resource (one SOCKS port, one ping backend).
    #[serde(skip)]
    pub derived_org: bool,

    /// #2493 — True on a [`AgentConfig::for_org`] config whose org runs over
    /// the userspace netstack: the overlay then opens that org's own stack
    /// and loopback SOCKS5 front, never the per-org TUN that
    /// `overlay_multi_org`, a device-wide flag, would otherwise choose. That
    /// flag stays as the primary set it, because it is also what the org's
    /// hello says about the DEVICE (`multi_org: tun`). `#[serde(skip)]`, as
    /// [`Self::derived_org`].
    #[serde(skip)]
    pub derived_netstack: bool,

    /// #3353 — this run's start could not make the SSH host key, or could not
    /// save it, so this process serves no SSH whatever [`Self::ssh_enabled`]
    /// says. Readers take [`Self::ssh_on_this_run`].
    ///
    /// `#[serde(skip)]`, as [`Self::derived_org`]: never written to or read
    /// from disk. So no save in this run turns the owner's `ssh_enabled` off
    /// in the file, and the next start, which loads `false` here, tries the
    /// mint again. A config this run reloads from the file does not hold it
    /// either: the daemon puts it back on such a config before a loop runs on
    /// it (`RemoteConfigServices::carry_run_state` in `roomlerd`).
    #[serde(skip)]
    pub ssh_off_this_run: bool,

    /// Phase 3b: this node's persisted WireGuard Curve25519 secret key
    /// (base64). Generated on the first overlay-enabled startup in `main`;
    /// the public key is what the netmap distributes. `None` until then.
    #[serde(default)]
    pub overlay_wg_secret_key: Option<String>,
    /// FR-40 — bumped on every rotation of `overlay_wg_secret_key` and sent
    /// as `key_epoch` on the overlay join. `0` = the key minted at first
    /// start (or a config that predates rotation). Persisted NEXT to the key
    /// so the two can never disagree on disk.
    #[serde(default)]
    pub overlay_wg_key_epoch: u32,

    /// Phase 1 subnet router — CIDRs this node offers to route for overlay peers
    /// (e.g. `["192.168.1.0/24"]`). Sent on join as `advertised_routes`; each is
    /// gated behind admin approval server-side before any peer uses it. Empty =
    /// this node is not a subnet router.
    #[serde(default)]
    pub overlay_advertised_routes: Vec<String>,

    /// P5 exit-node: when set, this node advertises `0.0.0.0/0` (the default
    /// route) on the L3 overlay, offering to be an **exit node** — a mesh peer
    /// can route ALL its internet egress through this host (Tailscale exit-node
    /// style). Like every advertised route it stays admin-gated server-side (a
    /// DISTINCT Admin → Subnet routes "Exit node" toggle, not a stray `/0`
    /// checkbox in the CIDR grid) and no peer routes through it until BOTH this
    /// flag AND the admin approval are set. The advertised `0.0.0.0/0` unions
    /// with `overlay_advertised_routes` — see
    /// [`AgentConfig::effective_overlay_advertised_routes`]. The egress
    /// data-plane (NAT masquerade + FORWARD ACCEPT) engages automatically via
    /// the existing subnet-router NAT once `/0` is advertised. Off by default.
    #[serde(default)]
    pub overlay_exit_node_enabled: bool,

    /// P5 exit-node CLIENT opt-in: route THIS node's default internet egress
    /// (`0.0.0.0/0`) through the named mesh peer — its [`overlay`] `NetmapPeer`
    /// name or node-id hex — Tailscale "use exit node" style. `None` (default) =
    /// normal routing (egress via the local uplink). Only takes effect when the
    /// named peer is visible in the netmap, reachable with a live carrier, AND an
    /// admin-approved exit node; the client then installs a split-default with
    /// carrier-endpoint exemptions so the coordination + mesh path survives.
    /// DISTINCT from [`overlay_exit_node_enabled`](Self::overlay_exit_node_enabled),
    /// which makes THIS node OFFER to be an exit for others.
    #[serde(default)]
    pub overlay_exit_node: Option<String>,

    /// Tunnel mesh subnet-router — CIDRs this host advertises it can route for
    /// the SOCKS mesh (e.g. `["192.168.1.0/24"]`). Sent on `rc:agent.hello` as
    /// `advertised_routes`; an admin approves a subset (Admin → Agents → Subnet
    /// routes) before the mesh uses them. Separate from
    /// `overlay_advertised_routes` (the L3 overlay's own subnet router).
    #[serde(default)]
    pub advertise_routes: Vec<String>,

    /// Auto-detect this host's directly-connected IPv4 subnets and advertise
    /// them alongside `advertise_routes` (union). Default ON: a subnet router
    /// is zero-config — the admin sees each LAN the host is on as a suggestion
    /// (Admin → Agents → Subnet routes) and approves what should be routed. Set
    /// `false` to advertise only the explicit `advertise_routes`. Detected
    /// routes are UNTRUSTED until approved, so this is safe to leave on.
    #[serde(default = "default_true")]
    pub advertise_local_subnets: bool,

    /// P6: DECLARED, daemon-supervised tunnel routes (`[[tunnel_routes]]`).
    /// Each enabled entry is reconciled into a live daemon flow on every
    /// startup (and on change) by `tunnel::route_reconciler` — the
    /// persistent counterpart of the ephemeral LocalAPI `CreateForward`
    /// flows. The struct is `roomler_localapi::RouteDescriptor`, one
    /// type for wire + disk. Managed via `roomler route add/rm/...` or the
    /// desktop Tunnels pane (the DAEMON writes this field — LocalAPI verbs
    /// persist through the daemon's config-write lock); hand-editing the
    /// TOML also works (picked up at the next daemon start).
    ///
    /// NB: a crash-rollback to a pre-P6 binary rewrites the config without
    /// this field (no unknown-field preservation) — declared routes do not
    /// survive an auto-rollback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tunnel_routes: Vec<roomler_localapi::RouteDescriptor>,

    /// Multi-org P1: SECONDARY enrollments (`[[orgs]]`). The top-level scalar
    /// identity fields (`server_url` / `agent_token` / `agent_id` /
    /// `tenant_id`) REMAIN the PRIMARY org — deliberately, so a rollback to a
    /// pre-multi-org binary keeps running the primary unchanged and simply
    /// never reads this table. Each enabled entry gets its own supervised
    /// signaling WS loop in `run_cmd`; `machine_id` / `machine_name` are
    /// machine-scoped and shared by every org (the server dedupes per tenant
    /// via the `agents.{tenant_id, machine_id}` unique index).
    ///
    /// Managed by `roomlerd enroll` (appends when the enrollment
    /// resolves to a NEW (server, tenant) pair) and the `roomlerd org`
    /// verbs. Deliberately NOT on the S2 config surface — same policy as
    /// `[[tunnel_routes]]`: identity + secrets live behind dedicated verbs.
    ///
    /// NB: same rollback caveat as `tunnel_routes` — a crash-rollback to a
    /// pre-multi-org binary rewrites the config without this field, so
    /// secondary enrollments do not survive an auto-rollback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orgs: Vec<OrgEntry>,
}

/// Multi-org P1 — one SECONDARY enrollment (see [`AgentConfig::orgs`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrgEntry {
    /// Operator-facing slug, unique among entries and never
    /// [`PRIMARY_ORG_LABEL`]. Used by the `org` CLI verbs, log/tracing
    /// fields, the per-org watchdog pump name, and `[[tunnel_routes]].org`.
    pub label: String,
    /// Base URL of this org's Roomler API. May differ from the primary's
    /// (self-hosted servers); overlay `tun` mode is reserved for orgs sharing
    /// the primary's control plane (enforced in P2 — P1 forces `off`).
    pub server_url: String,
    /// Derived WSS URL; recomputed from `server_url` if absent.
    #[serde(default)]
    pub ws_url: Option<String>,
    /// This org's long-lived agent JWT.
    pub agent_token: String,
    /// This org's server-assigned agent id (hex ObjectId).
    pub agent_id: String,
    /// This org's tenant id (hex ObjectId).
    pub tenant_id: String,
    /// Soft-disable: a disabled org keeps its enrollment but gets no
    /// supervised WS loop until re-enabled (applied at the next daemon
    /// start, like every config key).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// How this org joins the L3 overlay. P1 supervisors force `Off`
    /// regardless of this value; P2 honours `netstack`/`tun` (with `tun`
    /// restricted to same-control-plane orgs + tenant-block addressing).
    #[serde(default)]
    pub overlay_mode: OrgOverlayMode,
    /// This org's OWN WireGuard secret (base64). NEVER copied from the
    /// primary or another org — a shared public key would let two orgs
    /// correlate the same physical device. Minted at enroll-append time
    /// (or on this org's first overlay-enabled start, P2).
    #[serde(default)]
    pub overlay_wg_secret_key: Option<String>,
    /// FR-40 — this org's key epoch (see `AgentConfig::overlay_wg_key_epoch`).
    #[serde(default)]
    pub overlay_wg_key_epoch: u32,
    /// Org-scoped twin of `overlay_advertised_routes` (P2).
    #[serde(default)]
    pub overlay_advertised_routes: Vec<String>,
    /// Org-scoped twin of `overlay_exit_node_enabled` (P2; exit offering is
    /// single-owner across orgs — arbitrated at bring-up).
    #[serde(default)]
    pub overlay_exit_node_enabled: bool,
    /// Org-scoped twin of `advertise_routes` (tunnel/SOCKS mesh subnet
    /// advertisements are per-tenant admin-approved).
    #[serde(default)]
    pub advertise_routes: Vec<String>,
    /// This org's OWN loopback SOCKS5 port for `overlay_mode = "netstack"`.
    ///
    /// Required for a secondary in netstack mode: the port is a real TCP
    /// listener, so orgs cannot share one. Unset (or equal to another org's)
    /// means this org withholds its overlay rather than taking a front that
    /// answers for someone else — see [`AgentConfig::netstack_socks_port`].
    #[serde(default)]
    pub netstack_socks_port: Option<u16>,
}

impl OrgEntry {
    pub fn ws_url(&self) -> String {
        if let Some(url) = &self.ws_url {
            return url.clone();
        }
        derive_ws_url(&self.server_url)
    }
}

/// Multi-org P1 — per-org overlay participation. Multi-state, so an enum
/// (never a tribool): `off` (P1 default for secondaries) | `netstack`
/// (userspace stack — no TUN/OS routes; P2) | `tun` (full OS-TUN presence;
/// P2, same-control-plane orgs only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OrgOverlayMode {
    #[default]
    Off,
    Netstack,
    Tun,
}

impl OrgOverlayMode {
    /// FR-49 — the ONE spelling, shared by the TOML (`#[serde(rename_all =
    /// "lowercase")]`), `roomlerd org ls`, `roomler status` and the LocalAPI
    /// `OrgStatus.overlay_mode`. The match is exhaustive, so a new variant
    /// cannot reach an operator surface without someone naming it.
    pub fn wire(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Netstack => "netstack",
            Self::Tun => "tun",
        }
    }

    /// Parse an operator-supplied mode. Deliberately strict and with NO
    /// fallback: `roomlerd org overlay <label> tunn` must fail loudly rather
    /// than quietly leaving a device off the mesh — which is the entire defect
    /// FR-49 exists to close.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "netstack" => Some(Self::Netstack),
            "tun" => Some(Self::Tun),
            _ => None,
        }
    }
}

/// The reserved label naming the config's scalar (primary) identity.
pub const PRIMARY_ORG_LABEL: &str = "primary";

impl AgentConfig {
    /// Enabled secondary enrollments, in config order.
    pub fn enabled_secondary_orgs(&self) -> impl Iterator<Item = &OrgEntry> {
        self.orgs.iter().filter(|o| o.enabled)
    }

    /// FR-49 — the PRIMARY identity's overlay participation, expressed in the
    /// same vocabulary as a secondary's `overlay_mode`, so one column can hold
    /// both.
    ///
    /// The primary predates `OrgOverlayMode` and stores this as
    /// `overlay_enabled` plus the presence of a `netstack_socks_port`, which is
    /// why the mapping lives here rather than being read off a field: there is
    /// no field to read, and every caller that reconstructed it by hand would
    /// be a place for the two to drift.
    pub fn primary_overlay_mode(&self) -> OrgOverlayMode {
        if !self.overlay_enabled {
            OrgOverlayMode::Off
        } else if self.netstack_socks_port.is_some() {
            OrgOverlayMode::Netstack
        } else {
            OrgOverlayMode::Tun
        }
    }

    /// Find a secondary org by label (case-sensitive).
    pub fn find_org(&self, label: &str) -> Option<&OrgEntry> {
        self.orgs.iter().find(|o| o.label == label)
    }

    /// Find a secondary org by its enrollment identity — the (server, tenant)
    /// pair that `enroll` resolves against.
    pub fn find_org_by_identity_mut(
        &mut self,
        server_url: &str,
        tenant_id: &str,
    ) -> Option<&mut OrgEntry> {
        self.orgs
            .iter_mut()
            .find(|o| o.server_url == server_url && o.tenant_id == tenant_id)
    }

    /// Does the (server, tenant) pair name the PRIMARY enrollment?
    pub fn is_primary_identity(&self, server_url: &str, tenant_id: &str) -> bool {
        self.server_url == server_url && self.tenant_id == tenant_id
    }

    /// The AgentConfig an org supervisor runs with: machine identity +
    /// operator knobs from `self`, enrollment identity + org-scoped fields
    /// from the entry.
    ///
    /// Overlay participation for a secondary, by its `overlay_mode`, and
    /// always with the org's OWN WG key (minted at enroll-append; NEVER the
    /// primary's):
    /// - `tun`: `overlay_multi_org` (the operator opt-in) and the SAME
    ///   `server_url` as the primary. Its adapter's routes share the host's
    ///   table with every other org's, so its blocks must come from the one
    ///   registry that carved theirs.
    /// - `netstack` (#2493): the org's own `netstack_socks_port`, and nothing
    ///   else. It opens no adapter and installs no route, so it needs neither
    ///   the opt-in nor the primary's control plane. Until #2493 this mode was
    ///   accepted everywhere and joined nothing, while every surface said
    ///   `overlay netstack`.
    /// - `off`: nothing.
    ///
    /// Exit-node roles stay primary-only (split-defaults are host-global).
    /// Declared tunnel routes are reconciled only by the primary-side
    /// reconciler.
    pub fn for_org(&self, org: &OrgEntry) -> AgentConfig {
        let mut c = self.clone();
        c.server_url = org.server_url.clone();
        c.ws_url = org.ws_url.clone();
        c.agent_token = org.agent_token.clone();
        c.agent_id = org.agent_id.clone();
        c.tenant_id = org.tenant_id.clone();
        let tun = self.overlay_multi_org
            && org.overlay_mode == OrgOverlayMode::Tun
            && org.server_url == self.server_url;
        let netstack =
            org.overlay_mode == OrgOverlayMode::Netstack && org.netstack_socks_port.is_some();
        c.overlay_enabled = (tun || netstack) && org.overlay_wg_secret_key.is_some();
        c.derived_netstack = netstack;
        c.overlay_wg_secret_key = org.overlay_wg_secret_key.clone();
        c.overlay_wg_key_epoch = org.overlay_wg_key_epoch;
        c.overlay_advertised_routes = org.overlay_advertised_routes.clone();
        c.overlay_exit_node_enabled = false;
        c.overlay_exit_node = None;
        c.advertise_routes = org.advertise_routes.clone();
        // Explicitly the ORG's port, never inherited: the primary's value
        // comes from the process-wide env key, and silently reusing it would
        // put two orgs on one listener.
        c.netstack_socks_port = org.netstack_socks_port;
        c.derived_org = true;
        c.tunnel_routes = Vec::new();
        c.orgs = Vec::new();
        c
    }

    /// FR-43 P3a — the config a GUI worker with no enrollment runs on: this
    /// file with every enrollment and every host-global role taken out, and
    /// its signalling loop pointed at the stand-in control plane
    /// (`roomlerd::unenrolled`). The person's session knobs stay: they are why
    /// the worker reads the file at all.
    ///
    /// ⚠️ A VIEW, and never written back. An unmigrated person's enrollment is
    /// still in the file, which is what makes `macos_one_row = false` a real
    /// off: [`StartupWrites::read_only`] keeps the daemon's startup saves off
    /// it, and every later writer reloads the file first.
    ///
    /// The root holds what this takes out, so a worker running any of it would
    /// be a second one on the machine. Crash bookkeeping goes too: a worker
    /// cannot install a package, so it has no rollback to count towards, and the
    /// supervisor records its crashes on the root's enrollment.
    pub fn for_unenrolled_worker(&self, server_url: &str, ws_url: &str, secret: &str) -> Self {
        let mut c = self.clone();
        c.server_url = server_url.to_string();
        c.ws_url = Some(ws_url.to_string());
        c.agent_token = secret.to_string();
        c.agent_id = String::new();
        c.tenant_id = String::new();
        c.ephemeral = false;
        c.orgs = Vec::new();
        c.tunnel_routes = Vec::new();
        c.overlay_enabled = false;
        c.overlay_multi_org = false;
        c.netstack_socks_port = None;
        c.overlay_wg_secret_key = None;
        c.overlay_exit_node_enabled = false;
        c.overlay_exit_node = None;
        c.overlay_advertised_routes = Vec::new();
        c.advertise_routes = Vec::new();
        c.advertise_local_subnets = false;
        c.relay_server_enabled = None;
        c.ssh_enabled = false;
        c.ssh_host_key = None;
        c.ssh_authorized_keys = Vec::new();
        c.exec_enabled = false;
        c.remote_config_enabled = false;
        c.external_access_enabled = false;
        c.auto_update = Some(false);
        c.crash_count = 0;
        c.last_crash_unix = 0;
        c.last_run_unhealthy = false;
        c.rollback_attempted = false;
        c
    }

    /// FR-43 P3a — the file a worker with no enrollment writes when the person
    /// has none: blank identity fields, and every default. `caps`, `record` and
    /// `config set` load this file, and a person's own settings land in it.
    pub fn for_person_with_no_enrollment(machine_name: &str) -> Result<Self> {
        let mut cfg: Self = toml::from_str(
            "server_url = \"\"\nagent_token = \"\"\nagent_id = \"\"\ntenant_id = \"\"\n\
             machine_id = \"\"\nmachine_name = \"\"\n",
        )
        .context("the defaults of an empty config")?;
        cfg.machine_name = machine_name.to_string();
        Ok(cfg)
    }

    /// Does this file hold a primary enrollment? A person's file on a one-row
    /// Mac does not (FR-43 P3): [`Self::for_person_with_no_enrollment`], or an
    /// enrolled file the migration blanked.
    pub fn has_primary_enrollment(&self) -> bool {
        !self.agent_token.trim().is_empty() && !self.agent_id.trim().is_empty()
    }

    /// Per-entry runnability partition for the daemon supervisor: each
    /// `[[orgs]]` entry paired with `None` (runnable) or `Some(reason)` (a
    /// validation problem — the supervisor skips it and surfaces the reason
    /// in the LocalAPI `OrgStatus.terminal_error`). Never fatal: a bad
    /// hand-edited entry must not take down the healthy orgs.
    pub fn partition_runnable_orgs(&self) -> Vec<(OrgEntry, Option<String>)> {
        let mut out = Vec::with_capacity(self.orgs.len());
        let mut seen_labels = std::collections::HashSet::new();
        let mut seen_identities = std::collections::HashSet::new();
        for o in &self.orgs {
            let problem = if sanitize_org_label(&o.label).as_deref() != Some(o.label.as_str()) {
                Some(format!("invalid org label {:?}", o.label))
            } else if !seen_labels.insert(o.label.clone()) {
                Some(format!("duplicate org label {:?}", o.label))
            } else if self.is_primary_identity(&o.server_url, &o.tenant_id) {
                Some("duplicates the primary enrollment".to_string())
            } else if !seen_identities.insert((o.server_url.clone(), o.tenant_id.clone())) {
                Some("duplicates another entry's (server, tenant) pair".to_string())
            } else {
                None
            };
            out.push((o.clone(), problem));
        }
        out
    }

    /// Validate the `[[orgs]]` table. Returns human-readable problems; the
    /// caller logs them and SKIPS the offending entries (never fatal — a bad
    /// hand-edited entry must not take down the healthy orgs).
    pub fn validate_orgs(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut seen_labels = std::collections::HashSet::new();
        let mut seen_identities = std::collections::HashSet::new();
        for o in &self.orgs {
            if sanitize_org_label(&o.label).as_deref() != Some(o.label.as_str()) {
                problems.push(format!(
                    "org label {:?} is invalid (lowercase alphanumeric + dashes, \
                     not {PRIMARY_ORG_LABEL:?})",
                    o.label
                ));
            }
            if !seen_labels.insert(o.label.clone()) {
                problems.push(format!("duplicate org label {:?}", o.label));
            }
            let identity = (o.server_url.clone(), o.tenant_id.clone());
            if self.is_primary_identity(&o.server_url, &o.tenant_id) {
                problems.push(format!(
                    "org {:?} duplicates the primary enrollment ({} / tenant {})",
                    o.label, o.server_url, o.tenant_id
                ));
            } else if !seen_identities.insert(identity) {
                problems.push(format!(
                    "org {:?} duplicates another entry's (server, tenant) pair",
                    o.label
                ));
            }
        }
        problems
    }
}

/// What [`promote_org_to_primary`] did to each enrollment's place on the
/// mesh, so the CLI can say it rather than leave an operator to find out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Promotion {
    /// The label the demoted primary now has in `[[orgs]]`.
    pub demoted_label: String,
    /// The new primary is on the mesh (its own OS TUN): it was a `tun` entry.
    pub primary_on: bool,
    /// The promoted entry was on the mesh through the userspace netstack. A
    /// primary cannot take that from config (its netstack is the env key
    /// `ROOMLERD_OVERLAY_NETSTACK_SOCKS`, which `overlay_multi_org`
    /// overrides), so it starts off.
    pub primary_was_netstack: bool,
    /// The demoted entry's overlay mode.
    pub demoted_mode: OrgOverlayMode,
    /// The old primary was on the mesh and could not stay on it as a
    /// secondary: a per-org TUN needs `overlay_multi_org`, and a `tun` org
    /// the primary's control plane.
    pub demoted_lost_mesh: bool,
}

/// Multi-org — swap a secondary enrollment into the PRIMARY (scalar) slot;
/// the demoted primary takes the promoted org's `[[orgs]]` position, under
/// `demoted_label` when given (sanitized, refused on a collision), else
/// under the promoted org's old label. Machine identity and operator knobs
/// stay put; the org-scoped fields (WG key, advertised routes, exit offer)
/// travel with their enrollments.
///
/// #2540 — mesh participation travels too, where it maps exactly. Multi-org
/// P1 parked both at off "until P2's per-org overlay lands"; P2 (FR-49)
/// landed, and a swap run to fix updates then took a two-org host off both
/// meshes (measured on the operator's Asahi box, 2026-10-19).
/// - The new primary is on iff its entry was `tun`: that org already ran an
///   OS TUN on this host. `netstack` cannot become a netstack primary
///   through config, so it starts off, and [`Promotion`] says so.
/// - The demoted entry is `tun` iff the old primary was on the mesh with
///   `overlay_multi_org` on (so it ran its own OS TUN) and both orgs share a
///   control plane, as `tun` requires. Otherwise off, as before.
///
/// The exit node a primary USES (`overlay_exit_node`) is org-specific and is
/// cleared; an exit node it OFFERS travels with its enrollment.
///
/// #4370 — refused while the primary enrollment is
/// [`ephemeral`](AgentConfig::ephemeral): checked FIRST, whatever the labels,
/// and `cfg` is left as it was. An organization beside the primary is never
/// ephemeral (#4352), and an `[[orgs]]` entry has no `ephemeral`, so the swap
/// would move the row where this device no longer knows it is ephemeral (and
/// the restart that applies it, an OS stop of the run that started as that row,
/// would remove it on the server while the file still lists it), and mark the
/// promoted org's permanent row ephemeral. Not seen, so not refused: an
/// `[[orgs]]` entry whose row the server holds as ephemeral (joined before
/// #4352), since an entry carries no flag.
pub fn promote_org_to_primary(
    cfg: &mut AgentConfig,
    label: &str,
    demoted_label: Option<&str>,
) -> Result<Promotion> {
    if cfg.ephemeral {
        anyhow::bail!(
            "the primary enrollment (row {}, tenant {} on {}) is ephemeral, and an ephemeral \
             enrollment never sits beside another organization: `org set-primary` would move it \
             into [[orgs]], where this device would no longer know it is ephemeral. Remove that \
             row on the Devices page (an ephemeral row never turns permanent), then enroll this \
             machine in that organization again with a standard enrollment token: the config \
             keeps its settings and its other organizations. Then run `org set-primary` again. \
             Nothing has changed",
            cfg.agent_id,
            cfg.tenant_id,
            cfg.server_url
        );
    }
    let Some(idx) = cfg.orgs.iter().position(|o| o.label == label) else {
        anyhow::bail!("no org labelled {label:?} — see `roomlerd org ls`");
    };
    let demoted_label = match demoted_label {
        None => cfg.orgs[idx].label.clone(),
        Some(raw) => {
            let Some(clean) = sanitize_org_label(raw) else {
                anyhow::bail!(
                    "{raw:?} is not a usable org label (letters, digits and dashes; not \"primary\")"
                );
            };
            if cfg
                .orgs
                .iter()
                .enumerate()
                .any(|(i, o)| i != idx && o.label == clean)
            {
                anyhow::bail!("another org is already labelled {clean:?} — see `roomlerd org ls`");
            }
            clean
        }
    };
    let entry = cfg.orgs.remove(idx);
    let same_plane = entry.server_url == cfg.server_url;
    let primary_on = entry.overlay_mode == OrgOverlayMode::Tun;
    let primary_was_netstack = entry.overlay_mode == OrgOverlayMode::Netstack;
    let old_primary_on = cfg.overlay_enabled;
    let demoted_mode = if old_primary_on && cfg.overlay_multi_org && same_plane {
        OrgOverlayMode::Tun
    } else {
        OrgOverlayMode::Off
    };
    let demoted = OrgEntry {
        label: demoted_label.clone(),
        server_url: cfg.server_url.clone(),
        ws_url: cfg.ws_url.clone(),
        agent_token: cfg.agent_token.clone(),
        agent_id: cfg.agent_id.clone(),
        tenant_id: cfg.tenant_id.clone(),
        enabled: true,
        overlay_mode: demoted_mode,
        overlay_wg_secret_key: cfg.overlay_wg_secret_key.clone(),
        overlay_wg_key_epoch: cfg.overlay_wg_key_epoch,
        overlay_advertised_routes: cfg.overlay_advertised_routes.clone(),
        overlay_exit_node_enabled: cfg.overlay_exit_node_enabled,
        advertise_routes: cfg.advertise_routes.clone(),
        netstack_socks_port: entry.netstack_socks_port,
    };
    cfg.server_url = entry.server_url;
    cfg.ws_url = entry.ws_url;
    cfg.agent_token = entry.agent_token;
    cfg.agent_id = entry.agent_id;
    cfg.tenant_id = entry.tenant_id;
    cfg.overlay_wg_secret_key = entry.overlay_wg_secret_key;
    cfg.overlay_wg_key_epoch = entry.overlay_wg_key_epoch;
    cfg.overlay_advertised_routes = entry.overlay_advertised_routes;
    cfg.overlay_exit_node_enabled = entry.overlay_exit_node_enabled;
    cfg.overlay_exit_node = None;
    cfg.advertise_routes = entry.advertise_routes;
    cfg.overlay_enabled = primary_on;
    cfg.orgs.insert(idx, demoted);
    Ok(Promotion {
        demoted_label,
        primary_on,
        primary_was_netstack,
        demoted_mode,
        demoted_lost_mesh: old_primary_on && demoted_mode == OrgOverlayMode::Off,
    })
}

/// Normalize an operator-supplied org label: lowercase, spaces/`_` → `-`,
/// strip everything outside `[a-z0-9-]`, trim dashes, cap at 32 chars.
/// Returns `None` when nothing valid remains or the result would collide
/// with the reserved [`PRIMARY_ORG_LABEL`].
pub fn sanitize_org_label(raw: &str) -> Option<String> {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        let ch = ch.to_ascii_lowercase();
        match ch {
            'a'..='z' | '0'..='9' => out.push(ch),
            ' ' | '_' | '-' | '.' if !out.ends_with('-') && !out.is_empty() => out.push('-'),
            _ => {}
        }
        if out.len() >= 32 {
            break;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() || out == PRIMARY_ORG_LABEL {
        None
    } else {
        Some(out)
    }
}

impl AgentConfig {
    /// P5 — the effective set of CIDRs advertised on the L3 overlay: the
    /// configured [`overlay_advertised_routes`](Self::overlay_advertised_routes)
    /// unioned with the default route `0.0.0.0/0` when this node is an exit node
    /// ([`overlay_exit_node_enabled`](Self::overlay_exit_node_enabled)). This is
    /// what feeds the overlay runtime's `with_advertised_routes` — so the
    /// server sees `0.0.0.0/0` in `advertised_routes` and the admin UI offers
    /// the exit-node toggle. Order-preserving; `/0` is appended last and only if
    /// not already present (an operator may also list it explicitly).
    pub fn effective_overlay_advertised_routes(&self) -> Vec<String> {
        let mut routes = self.overlay_advertised_routes.clone();
        if self.overlay_exit_node_enabled {
            let default_route = "0.0.0.0/0".to_string();
            if !routes.contains(&default_route) {
                routes.push(default_route);
            }
        }
        routes
    }

    /// The TCP port the in-process SSH server intercepts on the overlay
    /// address: [`ssh_port`](Self::ssh_port), or the built-in default when
    /// unset. A configured `0` is treated as unset — port 0 means "any" to a
    /// binding API and nothing at all to an intercept rule, so honouring it
    /// would silently disable the feature.
    pub fn effective_ssh_port(&self) -> u16 {
        match self.ssh_port {
            Some(0) | None => DEFAULT_SSH_PORT,
            Some(p) => p,
        }
    }

    /// #3353 — whether this process serves SSH: [`Self::ssh_enabled`], unless
    /// this run's start could not make or save the host key
    /// ([`Self::ssh_off_this_run`]). Every reader of the SSH gate in the daemon
    /// reads this, never `ssh_enabled` alone: the interception, the `ssh-system`
    /// word, the grant gates and what remote configuration reports as running.
    pub fn ssh_on_this_run(&self) -> bool {
        self.ssh_enabled && !self.ssh_off_this_run
    }
}

/// Built-in intercepted SSH port. See [`AgentConfig::ssh_port`] for why this is
/// 2222 rather than 22.
pub const DEFAULT_SSH_PORT: u16 = 2222;

/// serde default for `advertise_local_subnets` — auto-detect is ON by default.
fn default_true() -> bool {
    true
}

/// Current schema version. Bumped whenever [`migrate`] gains a new
/// step. Persisted into the config file by the migration so subsequent
/// runs short-circuit the migration check.
///
/// `0.3.0-rc.300` — multi-org P1: `[[orgs]]` secondary enrollments. No
/// structural rewrite is needed (the scalar identity fields REMAIN the
/// primary org, and `orgs` serde-defaults to empty), so the step is a
/// stamp-only pass that rewrites the file with the current in-memory
/// shape.
pub const CURRENT_SCHEMA_VERSION: &str = "0.3.0-rc.300";

/// Apply schema migrations to `cfg` in place. Returns `true` when the
/// caller should persist the mutated config via [`save`]. Safe to call
/// on a freshly-loaded config of any age — same-version configs return
/// `false` after a no-op pass.
///
/// Migrations applied (rc.18 set):
/// 1. Trim trailing slash on `server_url` (older enrollment flows
///    occasionally left one in; harmless until something concatenates
///    a path).
/// 2. If `last_known_good_version` is a pre-rc.18 string (any 0.1.x or
///    0.2.x), reset `crash_count = 0` so the historical counter
///    doesn't trip the rc.18 rollback path.
/// 3. Stamp `config_schema_version = Some(CURRENT_SCHEMA_VERSION)` if
///    not already current.
///
/// Note: defaults for new fields (`enable_remote_browse`,
/// `auto_grant_session`, etc.) are applied at deserialize time by
/// `#[serde(default = "fn")]`. The migration's job is to ensure the
/// on-disk file matches the in-memory shape — so a future operator
/// reading `config.toml` sees ALL fields the running agent actually
/// uses, not just the ones they explicitly set when first enrolling.
pub fn migrate(cfg: &mut AgentConfig) -> bool {
    if cfg
        .config_schema_version
        .as_deref()
        .is_some_and(|v| v == CURRENT_SCHEMA_VERSION)
    {
        // Already on this schema; no-op.
        return false;
    }

    let mut changed = false;

    // 1. Trim trailing slash on server_url.
    let trimmed = cfg.server_url.trim_end_matches('/').to_string();
    if trimmed != cfg.server_url {
        cfg.server_url = trimmed;
        changed = true;
    }

    // 2. Reset crash_count when last_known_good_version is from a
    //    pre-rc.18 branch. The rollback heuristic is keyed off this
    //    counter; carrying it across branches could trip rollback
    //    against a healthy rc.18 install.
    if let Some(ref v) = cfg.last_known_good_version
        && (v.starts_with("0.1.") || v.starts_with("0.2."))
        && cfg.crash_count > 0
    {
        cfg.crash_count = 0;
        cfg.last_crash_unix = 0;
        changed = true;
    }

    // 3. Stamp the new schema version. ALWAYS persist after any
    //    migration ran, even if no other field changed — that's how
    //    we mark the file as having been processed.
    if cfg.config_schema_version.as_deref() != Some(CURRENT_SCHEMA_VERSION) {
        cfg.config_schema_version = Some(CURRENT_SCHEMA_VERSION.to_string());
        changed = true;
    }

    changed
}

/// How long a fresh run must survive before we promote its version
/// to `last_known_good_version` and reset the crash counter. Five
/// minutes is enough to rule out "agent crashed in startup init"
/// while still catching "agent ran fine then deadlocked at session
/// 0" reasonably fast.
pub const CLEAN_RUN_THRESHOLD_SECS: u64 = 5 * 60;

/// How recent a prior crash has to be for the next crash to count
/// against the same window. Ten minutes — chosen so an agent that
/// dies on cold start, gets relaunched in 60 s, and dies again
/// within those ten minutes is recognised as a crash loop and
/// triggers rollback after a few iterations.
pub const CRASH_WINDOW_SECS: u64 = 10 * 60;

/// How many crashes inside `CRASH_WINDOW_SECS` trip the rollback
/// path. Three is the sweet spot — fewer would fire on a single
/// hardware glitch (driver crash, transient OOM); more leaves a
/// genuinely-broken release running longer than necessary.
pub const ROLLBACK_THRESHOLD_CRASHES: u32 = 3;

impl AgentConfig {
    pub fn ws_url(&self) -> String {
        if let Some(url) = &self.ws_url {
            return url.clone();
        }
        derive_ws_url(&self.server_url)
    }

    /// FR-101 P1b — read every URL to a server over TLS: this enrollment's
    /// `server_url` and `ws_url`, and each `[[orgs]]` entry's. A plaintext URL
    /// to a remote host becomes its TLS twin (`roomler_ai_remote_control::
    /// server_url::secure`); loopback stays, and so does everything when the
    /// owner set [`Self::allow_plaintext_server`]. Applied by [`try_load`], the
    /// one parse every reader of the config goes through, so no consumer can
    /// dial the URL as written. Returns what changed, as (field, was) pairs.
    pub fn secure_server_urls(&mut self) -> Vec<(String, String)> {
        use roomler_ai_remote_control::server_url::secure;
        let allow = self.allow_plaintext_server;
        let mut changed = Vec::new();
        let mut one = |field: String, url: &mut String| {
            let s = secure(url, allow);
            if s.promoted {
                changed.push((field, std::mem::replace(url, s.url)));
            }
        };
        one("server_url".into(), &mut self.server_url);
        if let Some(ws) = self.ws_url.as_mut() {
            one("ws_url".into(), ws);
        }
        for (i, org) in self.orgs.iter_mut().enumerate() {
            one(format!("orgs[{i}].server_url"), &mut org.server_url);
            if let Some(ws) = org.ws_url.as_mut() {
                one(format!("orgs[{i}].ws_url"), ws);
            }
        }
        changed
    }
}

/// Mark the start of a fresh run. Sets `last_run_unhealthy=true`
/// optimistically — flipped back to false by either
/// [`record_clean_run_at`] (after the clean-run threshold) or by
/// [`mark_clean_shutdown`] (Ctrl-C handler). Caller saves config.
pub fn mark_run_starting(cfg: &mut AgentConfig) {
    cfg.last_run_unhealthy = true;
}

/// Record that the current run survived long enough to be
/// considered healthy. Resets the crash counter, promotes the
/// running version to `last_known_good_version`, clears the
/// rollback-attempted flag (so future genuine crash loops can
/// trigger another rollback), and clears the unhealthy flag.
pub fn record_clean_run_at(cfg: &mut AgentConfig, current_version: &str) {
    cfg.crash_count = 0;
    cfg.last_crash_unix = 0;
    cfg.rollback_attempted = false;
    cfg.last_run_unhealthy = false;
    cfg.last_known_good_version = Some(current_version.to_string());
}

/// Mark a graceful shutdown. Equivalent to "the run was healthy
/// from the rollback-detector's POV" — clears the unhealthy flag
/// without resetting the crash counter (a brief healthy run after
/// 2 prior crashes shouldn't wipe history that hasn't yet hit the
/// rollback threshold).
pub fn mark_clean_shutdown(cfg: &mut AgentConfig) {
    cfg.last_run_unhealthy = false;
}

/// #3289 — how the run before this one ended, as far as this start can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousRun {
    /// It marked itself clean or reached the clean-run threshold, or there was
    /// no run before this one.
    Clean,
    /// It went away unannounced while the OS stayed up. The one case that counts
    /// against this version ([`record_crash_at`]).
    Crashed,
    /// The OS restarted during it: a restart, a power cut, a kernel fault.
    EndedWithTheOs,
    /// Its service host watched it end, and that was not the daemon failing: the
    /// session it ran in went away, or the host replaced it.
    EndedByItsHost,
}

/// #3289 — a crash is the daemon dying on its own while the OS was up and nobody
/// had asked it to go. `last_run_unhealthy` alone says only that nothing marked
/// the last run clean, and Windows can end a worker before its service host hears
/// of a restart: three ordinary restarts within five minutes of a self-update read
/// as a crash loop, and a healthy device tried to roll itself back.
///
/// `boot_now` is [`crate::boot_id::current`]. Either boot unknown reads as the same
/// boot, and `host_saw_no_crash` is true only when a service host says so: when in
/// doubt this counts, because a real crash loop must still reach the rollback.
pub fn previous_run(
    cfg: &AgentConfig,
    boot_now: Option<&str>,
    host_saw_no_crash: bool,
) -> PreviousRun {
    if !cfg.last_run_unhealthy {
        return PreviousRun::Clean;
    }
    if host_saw_no_crash {
        return PreviousRun::EndedByItsHost;
    }
    match (cfg.last_run_boot.as_deref(), boot_now) {
        (Some(then), Some(now)) if then != now => PreviousRun::EndedWithTheOs,
        _ => PreviousRun::Crashed,
    }
}

/// Record a crash at the given unix timestamp. Increments the
/// counter when the prior crash was within `CRASH_WINDOW_SECS` of
/// `now_unix`; otherwise starts a fresh crash window at 1.
pub fn record_crash_at(cfg: &mut AgentConfig, now_unix: u64) {
    let prior = cfg.last_crash_unix;
    let in_window = prior > 0 && now_unix.saturating_sub(prior) <= CRASH_WINDOW_SECS;
    cfg.crash_count = if in_window {
        cfg.crash_count.saturating_add(1)
    } else {
        1
    };
    cfg.last_crash_unix = now_unix;
}

/// Whether the current state recommends rolling back to
/// `last_known_good_version`. Caller is responsible for actually
/// invoking the rollback (we keep the predicate pure for testing).
pub fn should_rollback(cfg: &AgentConfig, current_version: &str, now_unix: u64) -> bool {
    if cfg.rollback_attempted {
        return false;
    }
    let Some(target) = cfg.last_known_good_version.as_deref() else {
        return false;
    };
    if target == current_version {
        return false;
    }
    if cfg.crash_count < ROLLBACK_THRESHOLD_CRASHES {
        return false;
    }
    cfg.last_crash_unix > 0 && now_unix.saturating_sub(cfg.last_crash_unix) <= CRASH_WINDOW_SECS
}

/// Mark that we just spawned a rollback installer. Sets
/// `rollback_attempted=true` so a same-cycle re-trigger is
/// suppressed.
pub fn mark_rollback_attempted(cfg: &mut AgentConfig) {
    cfg.rollback_attempted = true;
}

/// #4097 — the top-level keys of a config that the agent's own run
/// bookkeeping writes: [`AgentConfig::last_known_good_version`],
/// [`AgentConfig::crash_count`], [`AgentConfig::last_crash_unix`],
/// [`AgentConfig::rollback_attempted`], [`AgentConfig::last_run_unhealthy`]
/// and [`AgentConfig::last_run_boot`]. [`mark_run_starting`],
/// [`record_clean_run_at`], [`mark_clean_shutdown`], [`record_crash_at`] and
/// [`mark_rollback_attempted`] move no other key, and a field that joins them
/// joins this list. `sudo roomlerd one-row` converts a person's config from
/// what their agent saved as it stopped when that save moved only these
/// ([`run_state_moved`]).
pub const RUN_STATE_KEYS: [&str; 6] = [
    "last_known_good_version",
    "crash_count",
    "last_crash_unix",
    "rollback_attempted",
    "last_run_unhealthy",
    "last_run_boot",
];

/// #4097 — `Some` when the config texts `before` and `after` differ in
/// nothing but [`RUN_STATE_KEYS`]: those of them whose values differ, in that
/// list's order, and none when only the way the file is written differs.
/// Each text is read as a raw TOML table, so a key this build does not know
/// counts as any other key, and the six are taken off the top level of both
/// before the rest is compared. `None` when anything else differs, or when
/// either text does not parse.
pub fn run_state_moved(before: &str, after: &str) -> Option<Vec<&'static str>> {
    let mut before: toml::Table = toml::from_str(before).ok()?;
    let mut after: toml::Table = toml::from_str(after).ok()?;
    let mut moved = Vec::new();
    for key in RUN_STATE_KEYS {
        if before.remove(key) != after.remove(key) {
            moved.push(key);
        }
    }
    (before == after).then_some(moved)
}

/// #3332 — the crash ladder's four keys, the first four of
/// [`RUN_STATE_KEYS`], as a reader that only SHOWS them takes them from the
/// file ([`read_crash_ladder`]): the caps' crash word (`roomlerd`'s
/// `health_words`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct CrashLadder {
    /// [`AgentConfig::last_known_good_version`], as stored: the bare package
    /// version [`record_clean_run_at`] promoted.
    #[serde(default)]
    pub last_known_good_version: Option<String>,
    /// [`AgentConfig::crash_count`].
    #[serde(default)]
    pub crash_count: u32,
    /// [`AgentConfig::last_crash_unix`].
    #[serde(default)]
    pub last_crash_unix: u64,
    /// [`AgentConfig::rollback_attempted`].
    #[serde(default)]
    pub rollback_attempted: bool,
}

impl CrashLadder {
    /// The ladder as `cfg` holds it.
    pub fn of(cfg: &AgentConfig) -> Self {
        Self {
            last_known_good_version: cfg.last_known_good_version.clone(),
            crash_count: cfg.crash_count,
            last_crash_unix: cfg.last_crash_unix,
            rollback_attempted: cfg.rollback_attempted,
        }
    }
}

/// #3332 — the crash ladder of the config at `path`, read from the file as it
/// is now. It runs every half minute for a word the daemon only shows, so it is
/// quiet where [`load`] speaks: only the four keys are parsed (nothing else the
/// file holds is read into a value, and a key this build does not know cannot
/// fail it), no line is logged (a [`load`] says each plaintext URL it promoted
/// and each unknown key), no `.prev` is read or repaired and nothing is
/// written. An empty file or one of NUL bytes is an error, never a ladder of
/// defaults: an unclean shutdown leaves those, and the ladder is then unknown,
/// not clean. The error names no value the file holds ([`parse_failure`]).
pub fn read_crash_ladder(path: &std::path::Path) -> Result<CrashLadder> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading config at {}", path.display()))?;
    if raw.trim().is_empty() || raw.bytes().all(|b| b == 0) {
        anyhow::bail!(
            "config at {} is {} bytes and holds nothing",
            path.display(),
            raw.len()
        );
    }
    toml::from_str(&raw).map_err(|e| {
        anyhow::anyhow!(
            "parsing config at {}: {}",
            path.display(),
            parse_failure(&raw, &e)
        )
    })
}

/// TOML-friendly mirror of `encode::EncoderPreference`. Kept separate so
/// the `encode` module stays CLI-independent and the config file survives
/// feature gating without needing the `mf-encoder` feature enabled to
/// parse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncoderPreferenceChoice {
    #[default]
    Auto,
    Hardware,
    Software,
}

/// FR-108 — when a remote controller's display match may switch this host's
/// display mode to fit their window.
///
/// ⚠️ A value this build does not know reads as [`Self::Never`], never as an
/// error: it must not fail the whole config file, and the strictest reading
/// of a setting about someone's screen is to leave the screen alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayMatchPolicy {
    /// Only while nobody is using this screen (the default).
    #[default]
    Auto,
    /// Whenever a controller asks (rc.191's behaviour), for a machine its
    /// owner never sits at.
    Always,
    /// Never.
    Never,
}

impl<'de> Deserialize<'de> for DisplayMatchPolicy {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Other(serde::de::IgnoredAny),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::Text(s) if s == "auto" => Self::Auto,
            Raw::Text(s) if s == "always" => Self::Always,
            // "never", anything a newer build may write, and anything that is
            // not a string at all.
            _ => Self::Never,
        })
    }
}

impl DisplayMatchPolicy {
    /// FR-97 P2d-2b — the word the config file writes for this policy.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    /// FR-97 P2d-2b — a word read as the config file reads it: one this build
    /// does not know is [`Self::Never`].
    pub fn from_word(word: &str) -> Self {
        match word.trim() {
            "auto" => Self::Auto,
            "always" => Self::Always,
            _ => Self::Never,
        }
    }

    /// FR-97 P2d-2b — the stricter of two policies: `never`, then `auto`, then
    /// `always`. A supervised Mac's worker takes the stricter of its own and
    /// the root's, so neither half can loosen the other's.
    pub fn strictest(self, other: Self) -> Self {
        let rank = |p: Self| match p {
            Self::Always => 0,
            Self::Auto => 1,
            Self::Never => 2,
        };
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }
}

/// FR-100 P1c — whether this device checks the browser that offers it a
/// session (see `AgentConfig::peer_auth`).
///
/// ⚠️ A value this build does not know reads as [`Self::Audit`], never as an
/// error: it must not fail the whole config file. A newer build's `enforce`,
/// read by this one, keeps checking and recording without refusing anything
/// this build cannot enforce.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PeerAuthPolicy {
    /// Neither check, nor pin, nor record. The device still signs its answers.
    Off,
    /// Check every offer, pin each new browser key per user, record the
    /// verdict, refuse nothing (the default).
    #[default]
    Audit,
}

impl<'de> Deserialize<'de> for PeerAuthPolicy {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Other(serde::de::IgnoredAny),
        }
        Ok(match Raw::deserialize(d)? {
            Raw::Text(s) if s == "off" => Self::Off,
            // "audit", a newer build's word, and anything that is not a string.
            _ => Self::Audit,
        })
    }
}

/// Resolve the default config path. Can be overridden by `--config` on the CLI.
/// Default for `enable_remote_browse` — `true` so a 0.3.0 install
/// preserves self-controlled-host auto-grant semantics. Operators on
/// org-controlled fleets explicitly set `enable_remote_browse = false`
/// in `config.toml`. Hard-coded helper instead of a `bool::default()`
/// because that defaults to `false`.
fn default_enable_remote_browse() -> bool {
    true
}

/// Default for `auto_grant_session`: `true`, so the server's consent
/// directive alone decides. See [`AgentConfig::auto_grant_session`] for
/// what `false` adds.
fn default_auto_grant_session() -> bool {
    true
}

/// Daemon-wide config-WRITE lock (P6). The daemon has several runtime
/// writers of `config.toml` — the clean-run promotion task, the graceful
/// shutdown path, and the route reconciler's LocalAPI verbs. Each does a
/// reload-modify-save; interleaved unlocked, one writer's full-struct save
/// silently drops another's just-written field. Every daemon-side runtime
/// writer must hold this lock across its load→mutate→save. (Cross-PROCESS
/// writers — tray, CLI, wizard — remain last-writer-wins on the file;
/// [`save`]'s atomic rename keeps a torn file impossible either way.)
pub type WriteLock = std::sync::Arc<tokio::sync::Mutex<()>>;

/// A fully-populated config for unit tests in other modules (the route
/// reconciler persists through real [`save`]/[`load`] round-trips).
///
/// `#[cfg(test)]` alone stopped working when this module moved to its own
/// crate (P3e lever E): a DOWNSTREAM crate's test build compiles THIS crate
/// in normal mode, so the fixture vanished for `roomlerd`'s tests. The
/// `test-fixtures` feature is the standard escape — roomlerd enables it
/// from `[dev-dependencies]` only, so no production build ever carries it.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn test_fixture() -> AgentConfig {
    AgentConfig {
        server_url: "https://example.invalid".into(),
        ws_url: None,
        agent_token: "tok".into(),
        agent_id: "aid".into(),
        tenant_id: "tid".into(),
        machine_id: "mid".into(),
        machine_name: "host".into(),
        ephemeral: false,
        encoder_preference: EncoderPreferenceChoice::Auto,
        update_check_interval_h: None,
        localapi_pipe_pool: None,
        enable_remote_browse: true,
        files_dir: None,
        auto_grant_session: true,
        exec_enabled: false,
        macos_supervise_gui_worker: false,
        macos_one_row: false,
        power_policy: String::new(),
        companion_autostart: true,
        remote_config_enabled: false,
        local_restart_enabled: true,
        external_access_enabled: false,
        external_access_setup: None,
        external_access_verifier: None,
        external_consent_mode: None,
        external_max_permissions: None,
        ssh_enabled: false,
        ssh_port: None,
        ssh_authorized_keys: Vec::new(),
        ssh_host_key: None,
        ssh_account_mode: None,
        ssh_max_privilege: None,
        ssh_activity_log: false,
        ssh_exec_streaming: true,
        overlay_quic: None,
        overlay_direct: None,
        overlay_derp: None,
        overlay_server_relay_strategy: None,
        overlay_derp_floor: None,
        overlay_org_relay: None,
        overlay_netcheck: None,
        relay_server_enabled: None,
        relay_server_port: None,
        tunnel_derp_fallback: None,
        tunnel_reupgrade: None,
        tunnel_peers_survive_reattach: None,
        tunnel_sessions_survive_reattach: None,
        overlay_mbb: None,
        overlay_lan_iface_filter: None,
        overlay_wsl_mirrored_guard: None,
        overlay_init_auth_first: None,
        overlay_srflx_seek: None,
        ws_replaced_exit: None,
        ws_flat_redial: None,
        ws_path_wake: None,
        rc_sessions_survive_reattach: None,
        control_ws_handover: None,
        overlay_warm_relay: None,
        overlay_quic_async: None,
        overlay_vpn_vantage: None,
        overlay_netd: None,
        overlay_pathmon: None,
        overlay_route_events: None,
        overlay_route_tick_secs: None,
        overlay_netmon: None,
        overlay_netmon_debounce_ms: None,
        overlay_netchange_poke_quiet_secs: None,
        overlay_relay_tls: None,
        overlay_shared_carrier: None,
        overlay_roam: None,
        overlay_plane_watchdog: None,
        overlay_session_trace: None,
        overlay_data_probe: None,
        overlay_disco_respond: None,
        overlay_disco_probe: None,
        overlay_answer_while_followed: None,
        overlay_tun_stable_guid: None,
        overlay_route_evict: None,
        overlay_route_reclaim: None,
        overlay_route_evict_winners_only: None,
        overlay_lan_route_repair: None,
        overlay_tun_persist: None,
        overlay_route_metric0: None,
        overlay_route_win: None,
        overlay_direct_port: None,
        overlay_iface_metric: None,
        local_turn: None,
        dns_aaaa: None,
        magicdns_hosts: None,
        auto_update: None,
        logs_upload_disabled: None,
        rate_factor_h264: None,
        rate_factor_hevc: None,
        rate_factor_vp9: None,
        rate_factor_av1: None,
        rate_factor_h264_444: None,
        rate_factor_hevc_444: None,
        rate_factor_vp9_444: None,
        lanczos_min_pct: None,
        nvenc_spatial_aq: None,
        scale_cq_boost: None,
        idle_refine: None,
        idle_refine_balanced: None,
        gpu_scale: None,
        overlay_lan_capture_probe: None,
        relay_ceiling_learn: None,
        drm_capture: None,
        uinput: None,
        portal_capture: None,
        portal_input: None,
        mutter_capture: None,
        window_capture: None,
        wayland_aware: None,
        wayland_auto: None,
        wayland_auto_system: None,
        x11_auto_system: None,
        mutter_input: None,
        x11_damage: None,
        overlay_key_rotation: None,
        idle_refine_max_edge: None,
        relay_max_hi_kbps: None,
        idle_refine_min_frame_kb: None,
        idle_refine_major_area_permille: None,
        idle_refine_settle_ms: None,
        idle_refine_settle_constrained_ms: None,
        constrained_cq_relief: None,
        constrained_queue_ms: None,
        constrained_hrd_pct: None,
        direct_queue_ms: None,
        direct_hrd_pct: None,
        area_min_bitrate: None,
        measured_ceiling: None,
        encoder_inplace_rate: None,
        ice_relay_tcp: None,
        rc_carrier_rank: None,
        path_model: None,
        inflight_budget: None,
        video_deadline: None,
        path_probe: None,
        relay_max_kbps: None,
        rate_slow_start: None,
        media_thread: None,
        pump_stall_watch: None,
        pump_stall_warn_ms: None,
        bg_rebuild_constrained: None,
        slow_link_floor: None,
        slow_link_min_bitrate: None,
        constrained_queue_measured: None,
        seed_contradiction: None,
        viewer_rate_clamp: None,
        queue_drain: None,
        measured_evidence: None,
        slow_link_profile: None,
        slow_link_profile_bps: None,
        bg_rebuild: None,
        par_convert: None,
        fps_pace: None,
        relay_idr_thrift: None,
        relay_age_feedback: None,
        send_stall_ms: None,
        priority_res_cap: None,
        smoother_rate_pct: None,
        balanced_rate_pct: None,
        scale_threads: None,
        ice_follow_renomination: None,
        ice_warm_standby: None,
        ice_overlay_host_deprioritize: None,
        overlay_tier_detect: None,
        overlay_rtt_q: None,
        relay_probe: None,
        text_mod_neutralize: None,
        caps_cache: None,
        caps_learn_deny: None,
        caps_probe_retry: None,
        fps_high: None,
        encoder_cells_deny: None,
        fps_deny: None,
        zero_copy: None,
        color_description: None,
        zero_copy_deny: None,
        rc_media_legacy: None,
        rc_media_canary: None,
        nvenc_split: None,
        qsv_rate_mode: None,
        vaapi_device: None,
        d3d12_adapter: None,
        vulkan_device: None,
        record_dir: None,
        record_remote_enabled: false,
        record_remote_audio: false,
        keep_busy_enabled: true,
        privacy_mode_allowed: false,
        lock_on_end: Default::default(),
        lock_from_session: None,
        lock_one_flight: None,
        display_match: Default::default(),
        peer_auth: Default::default(),
        rc_clipboard: Default::default(),
        rc_files: Default::default(),
        rc_audio: Default::default(),
        allow_plaintext_server: false,
        overlay_demote: None,
        overlay_upward_probe: None,
        rc_max_sessions: None,
        shared_encoder: None,
        overlay_rpf: None,
        last_known_good_version: None,
        crash_count: 0,
        last_crash_unix: 0,
        rollback_attempted: false,
        last_run_unhealthy: false,
        last_run_boot: None,
        config_schema_version: None,
        forward_acl: AgentForwardAcl::default(),
        virtual_desktop_apps: crate::apps_config::VirtualDesktopAppsConfig::default(),
        overlay_enabled: false,
        overlay_multi_org: false,
        netstack_socks_port: None,
        derived_org: false,
        derived_netstack: false,
        ssh_off_this_run: false,
        overlay_wg_secret_key: None,
        overlay_wg_key_epoch: 0,
        overlay_advertised_routes: Vec::new(),
        overlay_exit_node_enabled: false,
        overlay_exit_node: None,
        advertise_routes: Vec::new(),
        advertise_local_subnets: true,
        tunnel_routes: Vec::new(),
        orgs: Vec::new(),
    }
}

/// rc.280 — the operator-grade bool knobs bridged config→env (the S2
/// fallback map), ONE source: `main.rs` feeds
/// `tunnel_core::env::register_config_fallbacks` from this, and the
/// config-surface parity test (`env_bridge_pairs_have_surface_parity`) walks
/// it against the editable key list. Before this the list was a literal in
/// `main.rs` — a key added to the surface but missed there silently didn't
/// bridge (`roomler config set` wrote TOML the daemon then ignored).
/// Suffixes are the `ROOMLERD_…` env suffixes (uppercase surface key).
/// Sibling-safe derived default for `overlay_direct_port` — constants
/// mirror tunnel-core's `direct.rs` layout (locked by an agent-crate test;
/// agent-core's tunnel-core dependency is optional, so no direct import):
/// 32 slots of stride 8 span bases `43648..=43896` (each slot's 8-port
/// bind-walk band stays disjoint from its neighbours'), and the
/// public-dial twin at base+256 lands every public band in
/// `43904..44159`, disjoint from all direct bands. A locally swallowed
/// band falls back to the SECOND derived region at base+512 before
/// giving up to ephemeral (see tunnel-core `SECOND_BAND_OFFSET`).
pub const DERIVED_PORT_BASE: u32 = 43648;
pub const DERIVED_PORT_SLOTS: u32 = 32;
pub const DERIVED_PORT_STRIDE: u32 = 8;

/// The machine's derived stable direct port: `base + (fnv1a-64(machine_id)
/// % slots) × stride`. FNV-1a is hand-rolled so the value can NEVER move
/// between releases (a moved port churns every grandfathered corp-firewall
/// flow once) — no hasher-crate upgrade may change it, and the test below
/// pins concrete outputs. Applied by the env bridge ONLY when the operator
/// left `overlay_direct_port` unset; an explicit value or a real env var
/// always wins.
pub fn derived_default_direct_port(machine_id: &str) -> u32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in machine_id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    DERIVED_PORT_BASE + (h % u64::from(DERIVED_PORT_SLOTS)) as u32 * DERIVED_PORT_STRIDE
}

#[cfg(test)]
mod derived_port_tests {
    use super::*;

    /// The derived port is a RELEASE-STABLE function of the machine id:
    /// concrete outputs are pinned so no refactor (hasher swap, slot
    /// arithmetic change) can silently move the fleet's stable ports and
    /// churn every grandfathered corp-firewall flow at once.
    #[test]
    fn derived_port_is_stable_in_range_and_spreads_siblings() {
        for id in ["", "a", "machine-1", "5C-80-B6-AA-BB-CC", "winhost-a-mid"] {
            let p = derived_default_direct_port(id);
            assert_eq!(p, derived_default_direct_port(id), "stable per id");
            assert!(
                (DERIVED_PORT_BASE
                    ..=DERIVED_PORT_BASE + (DERIVED_PORT_SLOTS - 1) * DERIVED_PORT_STRIDE)
                    .contains(&p),
                "in band: {p}"
            );
            assert_eq!(
                (p - DERIVED_PORT_BASE) % DERIVED_PORT_STRIDE,
                0,
                "on a slot: {p}"
            );
        }
        // Pinned concrete outputs (FNV-1a 64, offset basis 0xcbf29ce484222325,
        // prime 0x100000001b3): a change here IS the fleet-port migration.
        assert_eq!(derived_default_direct_port(""), 43688);
        assert_eq!(
            derived_default_direct_port("machine-1"),
            derived_default_direct_port("machine-1")
        );
        // Distinct ids usually land on distinct slots — the sibling case.
        let a = derived_default_direct_port("laptop-A");
        let b = derived_default_direct_port("laptop-B");
        assert_ne!(a, b, "the sample sibling pair must de-conflict");
    }
}

pub fn env_bridge_bools(cfg: &AgentConfig) -> [(&'static str, Option<bool>); 99] {
    [
        ("SHARED_ENCODER", cfg.shared_encoder),
        ("AREA_MIN_BITRATE", cfg.area_min_bitrate),
        ("MEASURED_CEILING", cfg.measured_ceiling),
        ("ENCODER_INPLACE_RATE", cfg.encoder_inplace_rate),
        ("ICE_RELAY_TCP", cfg.ice_relay_tcp),
        ("RATE_SLOW_START", cfg.rate_slow_start),
        ("MEDIA_THREAD", cfg.media_thread),
        ("PUMP_STALL_WATCH", cfg.pump_stall_watch),
        ("BG_REBUILD_CONSTRAINED", cfg.bg_rebuild_constrained),
        ("SLOW_LINK_FLOOR", cfg.slow_link_floor),
        ("CONSTRAINED_QUEUE_MEASURED", cfg.constrained_queue_measured),
        ("SEED_CONTRADICTION", cfg.seed_contradiction),
        ("VIEWER_RATE_CLAMP", cfg.viewer_rate_clamp),
        ("QUEUE_DRAIN", cfg.queue_drain),
        ("MEASURED_EVIDENCE", cfg.measured_evidence),
        ("SLOW_LINK_PROFILE", cfg.slow_link_profile),
        ("BG_REBUILD", cfg.bg_rebuild),
        ("PAR_CONVERT", cfg.par_convert),
        ("FPS_PACE", cfg.fps_pace),
        ("RELAY_IDR_THRIFT", cfg.relay_idr_thrift),
        ("RELAY_AGE_FEEDBACK", cfg.relay_age_feedback),
        ("PRIORITY_RES_CAP", cfg.priority_res_cap),
        ("NVENC_SPATIAL_AQ", cfg.nvenc_spatial_aq),
        ("IDLE_REFINE", cfg.idle_refine),
        ("IDLE_REFINE_BALANCED", cfg.idle_refine_balanced),
        ("GPU_SCALE", cfg.gpu_scale),
        ("OVERLAY_LAN_CAPTURE_PROBE", cfg.overlay_lan_capture_probe),
        ("RELAY_CEILING_LEARN", cfg.relay_ceiling_learn),
        ("DRM_CAPTURE", cfg.drm_capture),
        ("UINPUT", cfg.uinput),
        ("PORTAL_CAPTURE", cfg.portal_capture),
        ("PORTAL_INPUT", cfg.portal_input),
        ("MUTTER_CAPTURE", cfg.mutter_capture),
        ("WINDOW_CAPTURE", cfg.window_capture),
        ("WAYLAND_AWARE", cfg.wayland_aware),
        ("WAYLAND_AUTO", cfg.wayland_auto),
        ("WAYLAND_AUTO_SYSTEM", cfg.wayland_auto_system),
        ("X11_AUTO_SYSTEM", cfg.x11_auto_system),
        ("MUTTER_INPUT", cfg.mutter_input),
        ("X11_DAMAGE", cfg.x11_damage),
        ("OVERLAY_KEY_ROTATION", cfg.overlay_key_rotation),
        ("OVERLAY_QUIC", cfg.overlay_quic),
        ("OVERLAY_DIRECT", cfg.overlay_direct),
        ("OVERLAY_DERP", cfg.overlay_derp),
        (
            "OVERLAY_SERVER_RELAY_STRATEGY",
            cfg.overlay_server_relay_strategy,
        ),
        ("OVERLAY_DERP_FLOOR", cfg.overlay_derp_floor),
        ("OVERLAY_ORG_RELAY", cfg.overlay_org_relay),
        ("OVERLAY_NETCHECK", cfg.overlay_netcheck),
        ("RELAY_SERVER_ENABLED", cfg.relay_server_enabled),
        ("TUNNEL_DERP_FALLBACK", cfg.tunnel_derp_fallback),
        ("TUNNEL_REUPGRADE", cfg.tunnel_reupgrade),
        (
            "TUNNEL_PEERS_SURVIVE_REATTACH",
            cfg.tunnel_peers_survive_reattach,
        ),
        (
            "TUNNEL_SESSIONS_SURVIVE_REATTACH",
            cfg.tunnel_sessions_survive_reattach,
        ),
        ("OVERLAY_MBB", cfg.overlay_mbb),
        ("OVERLAY_LAN_IFACE_FILTER", cfg.overlay_lan_iface_filter),
        ("OVERLAY_WSL_MIRRORED_GUARD", cfg.overlay_wsl_mirrored_guard),
        ("OVERLAY_INIT_AUTH_FIRST", cfg.overlay_init_auth_first),
        ("OVERLAY_SRFLX_SEEK", cfg.overlay_srflx_seek),
        ("WS_REPLACED_EXIT", cfg.ws_replaced_exit),
        ("WS_FLAT_REDIAL", cfg.ws_flat_redial),
        ("WS_PATH_WAKE", cfg.ws_path_wake),
        (
            "RC_SESSIONS_SURVIVE_REATTACH",
            cfg.rc_sessions_survive_reattach,
        ),
        ("OVERLAY_WARM_RELAY", cfg.overlay_warm_relay),
        ("OVERLAY_QUIC_ASYNC", cfg.overlay_quic_async),
        ("OVERLAY_VPN_VANTAGE", cfg.overlay_vpn_vantage),
        ("OVERLAY_ROUTE_EVENTS", cfg.overlay_route_events),
        ("OVERLAY_NETMON", cfg.overlay_netmon),
        ("OVERLAY_RELAY_TLS", cfg.overlay_relay_tls),
        ("OVERLAY_SHARED_CARRIER", cfg.overlay_shared_carrier),
        ("OVERLAY_ROAM", cfg.overlay_roam),
        ("OVERLAY_PLANE_WATCHDOG", cfg.overlay_plane_watchdog),
        ("OVERLAY_SESSION_TRACE", cfg.overlay_session_trace),
        ("OVERLAY_DISCO_RESPOND", cfg.overlay_disco_respond),
        ("OVERLAY_DISCO_PROBE", cfg.overlay_disco_probe),
        (
            "OVERLAY_ANSWER_WHILE_FOLLOWED",
            cfg.overlay_answer_while_followed,
        ),
        ("OVERLAY_TUN_STABLE_GUID", cfg.overlay_tun_stable_guid),
        ("OVERLAY_ROUTE_EVICT", cfg.overlay_route_evict),
        ("OVERLAY_ROUTE_RECLAIM", cfg.overlay_route_reclaim),
        (
            "OVERLAY_ROUTE_EVICT_WINNERS_ONLY",
            cfg.overlay_route_evict_winners_only,
        ),
        ("OVERLAY_LAN_ROUTE_REPAIR", cfg.overlay_lan_route_repair),
        ("OVERLAY_TUN_PERSIST", cfg.overlay_tun_persist),
        ("OVERLAY_ROUTE_METRIC0", cfg.overlay_route_metric0),
        ("OVERLAY_ROUTE_WIN", cfg.overlay_route_win),
        ("LOCAL_TURN", cfg.local_turn),
        ("DNS_AAAA", cfg.dns_aaaa),
        ("MAGICDNS_HOSTS", cfg.magicdns_hosts),
        ("AUTO_UPDATE", cfg.auto_update),
        ("LOGS_UPLOAD_DISABLED", cfg.logs_upload_disabled),
        ("OVERLAY_TIER_DETECT", cfg.overlay_tier_detect),
        ("OVERLAY_RTT_Q", cfg.overlay_rtt_q),
        ("OVERLAY_UPWARD_PROBE", cfg.overlay_upward_probe),
        ("RELAY_PROBE", cfg.relay_probe),
        ("TEXT_MOD_NEUTRALIZE", cfg.text_mod_neutralize),
        ("CAPS_CACHE", cfg.caps_cache),
        ("CAPS_LEARN_DENY", cfg.caps_learn_deny),
        ("CAPS_PROBE_RETRY", cfg.caps_probe_retry),
        ("FPS_HIGH", cfg.fps_high),
        ("ZERO_COPY", cfg.zero_copy),
        ("COLOR_DESCRIPTION", cfg.color_description),
    ]
}

/// rc.280 — numeric twin of [`env_bridge_bools`] (decimal strings on the
/// same fallback map).
pub fn env_bridge_numerics(cfg: &AgentConfig) -> [(&'static str, Option<u32>); 33] {
    [
        ("OVERLAY_IFACE_METRIC", cfg.overlay_iface_metric),
        ("RATE_FACTOR_H264", cfg.rate_factor_h264),
        ("RATE_FACTOR_HEVC", cfg.rate_factor_hevc),
        ("RATE_FACTOR_VP9", cfg.rate_factor_vp9),
        ("RATE_FACTOR_AV1", cfg.rate_factor_av1),
        ("RATE_FACTOR_H264_444", cfg.rate_factor_h264_444),
        ("RATE_FACTOR_HEVC_444", cfg.rate_factor_hevc_444),
        ("RATE_FACTOR_VP9_444", cfg.rate_factor_vp9_444),
        ("LANCZOS_MIN_PCT", cfg.lanczos_min_pct),
        ("SCALE_CQ_BOOST", cfg.scale_cq_boost),
        ("IDLE_REFINE_MAX_EDGE", cfg.idle_refine_max_edge),
        ("RELAY_MAX_HI_KBPS", cfg.relay_max_hi_kbps),
        ("IDLE_REFINE_MIN_FRAME_KB", cfg.idle_refine_min_frame_kb),
        (
            "IDLE_REFINE_MAJOR_AREA_PERMILLE",
            cfg.idle_refine_major_area_permille,
        ),
        ("IDLE_REFINE_SETTLE_MS", cfg.idle_refine_settle_ms),
        (
            "IDLE_REFINE_SETTLE_CONSTRAINED_MS",
            cfg.idle_refine_settle_constrained_ms,
        ),
        ("CONSTRAINED_CQ_RELIEF", cfg.constrained_cq_relief),
        ("CONSTRAINED_QUEUE_MS", cfg.constrained_queue_ms),
        ("SLOW_LINK_MIN_BITRATE", cfg.slow_link_min_bitrate),
        ("RELAY_MAX_KBPS", cfg.relay_max_kbps),
        ("PUMP_STALL_WARN_MS", cfg.pump_stall_warn_ms),
        ("SLOW_LINK_PROFILE_BPS", cfg.slow_link_profile_bps),
        ("CONSTRAINED_HRD_PCT", cfg.constrained_hrd_pct),
        ("DIRECT_QUEUE_MS", cfg.direct_queue_ms),
        ("DIRECT_HRD_PCT", cfg.direct_hrd_pct),
        ("SEND_STALL_MS", cfg.send_stall_ms),
        ("SMOOTHER_RATE_PCT", cfg.smoother_rate_pct),
        ("BALANCED_RATE_PCT", cfg.balanced_rate_pct),
        ("SCALE_THREADS", cfg.scale_threads),
        ("RC_MAX_SESSIONS", cfg.rc_max_sessions),
        ("OVERLAY_DIRECT_PORT", cfg.overlay_direct_port),
        (
            "OVERLAY_NETCHANGE_POKE_QUIET_SECS",
            cfg.overlay_netchange_poke_quiet_secs,
        ),
        ("RELAY_SERVER_PORT", cfg.relay_server_port),
    ]
}

/// S2 — the whole config→env fallback map (`tunnel_core::env`'s
/// `register_config_fallbacks`), built in ONE place. The daemon publishes it
/// at start, before anything reads a knob; FR-93 P1 has `capture-smoke` and
/// `input-smoke` publish the same map, so a key set with `roomler config set`
/// is honoured by the smoke test that is meant to prove it. Before that they
/// read env and built-in defaults only, and answered about a cascade the
/// daemon was not running.
///
/// Precedence at every read site: env (either prefix) > these fallbacks >
/// built-in default. Bools map to the "1"/"0" strings every read-site parser
/// already accepts.
pub fn env_fallbacks(cfg: &AgentConfig) -> std::collections::HashMap<String, String> {
    let mut fallbacks = std::collections::HashMap::new();
    // rc.280 — the pair lists live in `env_bridge_*` (one source,
    // parity-tested against the editable surface) instead of literals here.
    for (suffix, value) in env_bridge_bools(cfg) {
        if let Some(v) = value {
            fallbacks.insert(suffix.to_string(), if v { "1" } else { "0" }.to_string());
        }
    }
    // Numeric knobs ride the same map as their decimal strings.
    for (suffix, value) in env_bridge_numerics(cfg) {
        if let Some(v) = value {
            fallbacks.insert(suffix.to_string(), v.to_string());
        }
    }
    // Sibling-safe stable-port default (2026-08-15: both household
    // laptops pinned the fleet-wide 43648 behind ONE Fritz!Box — the
    // loser's srflx went per-destination and every inbound punch hit
    // the sibling ⇒ relay-locked pairs). Applied ONLY when the
    // operator left the key unset; like every bridge entry this is a
    // FALLBACK — an explicit config value or a real env var wins.
    if cfg.overlay_direct_port.is_none() {
        fallbacks.insert(
            "OVERLAY_DIRECT_PORT".to_string(),
            derived_default_direct_port(&cfg.machine_id).to_string(),
        );
    }
    // PR-D — overlay_pathmon is multi-state (on|shadow|off), so it rides
    // the fallback map as a string, not the bool pairs above.
    if let Some(mode) = &cfg.overlay_pathmon {
        fallbacks.insert("OVERLAY_PATHMON".to_string(), mode.clone());
    }
    // B2 — overlay_demote (off|shadow|on), same string ride.
    if let Some(mode) = &cfg.overlay_demote {
        fallbacks.insert("OVERLAY_DEMOTE".to_string(), mode.clone());
    }
    // P4 — overlay_rpf (off|warn|enforce), same string ride.
    if let Some(mode) = &cfg.overlay_rpf {
        fallbacks.insert("OVERLAY_RPF".to_string(), mode.clone());
    }
    // P4 demotion — numeric heartbeat override, same string ride.
    if let Some(secs) = cfg.overlay_route_tick_secs {
        fallbacks.insert("OVERLAY_ROUTE_TICK_SECS".to_string(), secs.to_string());
    }
    // netstate — numeric debounce override, same string ride.
    if let Some(ms) = cfg.overlay_netmon_debounce_ms {
        fallbacks.insert("OVERLAY_NETMON_DEBOUNCE_MS".to_string(), ms.to_string());
    }
    // FR-77 — the cell denylist is a string key: it reaches the probe
    // child through `config_fallbacks_for_child` like every other knob.
    if let Some(v) = &cfg.encoder_cells_deny {
        fallbacks.insert("ENCODER_CELLS_DENY".to_string(), v.clone());
    }
    // FR-97 P2d-2b — the display-match policy, as a string too, and only when
    // it is not the default: a supervised Mac's root hands it to its worker
    // (FR-43's forward), which takes the stricter of it and its own.
    if cfg.display_match != DisplayMatchPolicy::Auto {
        fallbacks.insert(
            "DISPLAY_MATCH".to_string(),
            cfg.display_match.as_str().to_string(),
        );
    }
    // FR-97 P2c — Remote Apps switched off, as `0`, and only then: the env
    // twin can only switch them off (`roomlerd::apps::APPS_ENV`), so a
    // supervised Mac's root hands its `false` to the worker that serves
    // `rc:apps.*`, and its `true` imposes nothing on the person's own config.
    if !cfg.virtual_desktop_apps.enabled {
        fallbacks.insert("APPS".to_string(), "0".to_string());
    }
    // FR-119 P2b — the frame-rate denylist, read by the pump once per session.
    if let Some(v) = &cfg.fps_deny {
        fallbacks.insert("FPS_DENY".to_string(), v.clone());
    }
    // FR-118 — the GPU-input denylist, read by the probe child and at every
    // encoder open (the bool switch rides `env_bridge_bools`).
    if let Some(v) = &cfg.zero_copy_deny {
        fallbacks.insert("ZERO_COPY_DENY".to_string(), v.clone());
    }
    // FR-119 P2b-10 — NVENC's split-frame encoding above 60 fps, read at
    // every encoder open.
    if let Some(v) = &cfg.nvenc_split {
        fallbacks.insert("NVENC_SPLIT".to_string(), v.clone());
    }
    // FR-148 P2 — QSV's rate control, read at every encoder open, the probe
    // child's included.
    if let Some(v) = &cfg.qsv_rate_mode {
        fallbacks.insert("QSV_RATE_MODE".to_string(), v.clone());
    }
    // FR-148 P4 — the carrier rank, read once per session.
    if let Some(v) = &cfg.rc_carrier_rank {
        fallbacks.insert("RC_CARRIER_RANK".to_string(), v.clone());
    }
    // FR-148 P1 — the path model's switch, read once per session.
    if let Some(v) = &cfg.path_model {
        fallbacks.insert("PATH_MODEL".to_string(), v.clone());
    }
    // FR-148 D46 — the in-flight budget's switch, read once per session.
    if let Some(v) = &cfg.inflight_budget {
        fallbacks.insert("INFLIGHT_BUDGET".to_string(), v.clone());
    }
    // FR-148 P4b-3 — the deadline channel's switch, read once per pump.
    if let Some(v) = &cfg.video_deadline {
        fallbacks.insert("VIDEO_DEADLINE".to_string(), v.clone());
    }
    // FR-148 P0 step 4b — the open-time train's switch, read once per pump
    // and at each entry point.
    if let Some(v) = &cfg.path_probe {
        fallbacks.insert("PATH_PROBE".to_string(), v.clone());
    }
    // FR-77 P4 / FR-78 P1 — the pinned hardware-frame devices reach the
    // probe child too.
    if let Some(v) = &cfg.vaapi_device {
        fallbacks.insert("VAAPI_DEVICE".to_string(), v.clone());
    }
    if let Some(v) = &cfg.d3d12_adapter {
        fallbacks.insert("D3D12_ADAPTER".to_string(), v.clone());
    }
    if let Some(v) = &cfg.vulkan_device {
        fallbacks.insert("VULKAN_DEVICE".to_string(), v.clone());
    }
    fallbacks
}

pub fn default_config_path() -> Result<PathBuf> {
    let dirs =
        crate::appdirs::project_dirs().context("could not resolve a platform config directory")?;
    let profile = dirs.config_dir().join("config.toml");

    // Linux SYSTEM installs resolve to `/etc/roomler/config.toml`, which is
    // what the packaged `roomlerd.service` passes as `--config`. Keeping the
    // two in agreement is the whole point: when they disagreed, a host could
    // run happily for weeks on an orphan `roomlerd run` (profile path) and
    // then die `no config found` the first time systemd started it.
    //
    // The legacy profile path still wins while it is the ONLY one present, so
    // a host whose migration has not run yet — or could not (see
    // `migrate_system_config`) — keeps working instead of losing its identity.
    #[cfg(target_os = "linux")]
    if crate::appdirs::running_as_root() {
        let system = crate::appdirs::system_config_path();
        if system.exists() {
            return Ok(system);
        }
        if profile.exists() {
            return Ok(profile);
        }
        // Neither exists: a fresh system install. `enroll` writes here, so the
        // unit finds it without a drop-in.
        return Ok(system);
    }

    Ok(profile)
}

// RETIRED-NAME-ANCHOR(2): names the PRE-RENAME appdirs segment a host installed before
// P4b still has; appdirs::machine_global_dir resolves it, so it is an input.
/// rc.52: machine-global config path —
/// `%PROGRAMDATA%\roomler\roomler\config.toml` (a pre-rename host keeps
/// its `\roomler\roomler-agent\` tree — see `appdirs::machine_global_dir`).
///
/// `default_config_path()` resolves to a per-USER profile
/// (`%APPDATA%` via `ProjectDirs`). A SystemContext worker runs as
/// LocalSystem and, crucially, must be able to load its config
/// BEFORE any interactive user logs in (the whole point of M3 A1
/// pre-logon control). A user-profile path is unreachable pre-logon;
/// `%PROGRAMDATA%` is machine-global and LocalSystem-readable with no
/// logged-in user. The perMachine + SystemContext installer writes
/// the enrolled config here; the worker's resolution ladder consults
/// it ahead of the (never-populated) SYSTEM-profile default.
///
/// Windows-only. The folder is rooted in the machine's `ProgramData`
/// as the system names it ([`crate::appdirs::machine_program_data`]),
/// never in a variable, so every account's process names the same file.
///
/// #3609 — the folder, this file, its `.prev` and its keys are kept to SYSTEM
/// and Administrators by [`crate::machine_tree`]: every save repairs the chain
/// first, in-process (it replaced W4(c)'s four `icacls` steps, #3073, #3291),
/// and SYSTEM runs the file only while the chain passes its check.
#[cfg(target_os = "windows")]
pub fn machine_global_config_path() -> PathBuf {
    crate::appdirs::machine_global_dir().join("config.toml")
}

/// Sibling copy of the last config that both saved AND parsed, kept so an
/// unreadable live file can be recovered without re-enrolling the host.
/// Public for a writer that keeps a copy itself under the name [`load`]
/// recovers from (`roomlerd one-row-home convert`, which keeps the new one).
pub fn prev_path(path: &std::path::Path) -> PathBuf {
    path.with_extension("toml.prev")
}

pub fn load(path: &PathBuf) -> Result<AgentConfig> {
    let err = match try_load(path) {
        Ok(cfg) => {
            // Here, not in `try_load`: that also serves the optional probe and
            // `save`'s rotation check, which have nothing to tell an owner.
            note_unknown_keys(path);
            return Ok(cfg);
        }
        Err(e) => e,
    };
    load_from_the_copy(path, err)
}

/// [`load`]'s recovery of the config at `path`, whose read or parse failed
/// with `err`: its last good copy, put back in its place.
fn load_from_the_copy(path: &PathBuf, err: anyhow::Error) -> Result<AgentConfig> {
    // SELF-HEAL (2026-08-12): the live file is unreadable — on devbox an
    // unclean shutdown left it the right length and entirely NUL, and the
    // worker then exit-1'd every 60 s for hours because a bricked config
    // has no recovery path but re-enrollment. If the `.prev` rotation
    // parses, promote it: a slightly stale config still holds the same
    // `agent_token`/`machine_id`, so the host rejoins on its own and the
    // server reconciles the rest. Loud, because silently running on an
    // older config must never look like a normal boot.
    //
    // #4058 — a live file that is not there at all takes the same recovery,
    // and its line says what happened: missing, not truncated. That is read
    // off the read's own error ([`not_found`]), never off an `exists()` that
    // could race the read. A file that is there and may not be read, or does
    // not parse, is "unreadable", as before. Both lines are ERROR: either way
    // the host now runs on an older config.
    let prev = prev_path(path);
    match load_copy(path, &prev, &err) {
        Ok((mut cfg, checked)) => {
            #[cfg(all(windows, test))]
            if let Some(f) = AFTER_THE_COPY_IS_READ.with(|it| it.borrow_mut().take()) {
                f();
            }
            if not_found(&err) {
                tracing::error!(
                    path = %path.display(),
                    recovered_from = %prev.display(),
                    error = %format!("{err:#}"),
                    "config missing — RESTORED from the previous good copy; \
                     the live file was not there"
                );
            } else {
                tracing::error!(
                    path = %path.display(),
                    recovered_from = %prev.display(),
                    error = %format!("{err:#}"),
                    "config unreadable — RECOVERED from the previous good copy; \
                     the live file was likely truncated by an unclean shutdown"
                );
            }
            // #4157 — the copy's run marks are those of a run that went on after it was
            // kept, so they say nothing of how that run ended: the next start must not
            // count them as a crash ([`previous_run`]). A run on the restored copy marks itself.
            clear_run_marks(&mut cfg);
            // Reinstate it as the live file so the next save has a base. The
            // keys this build does not know are the copy's to keep (#2078):
            // the live file, which a save reads them from, parses as nothing.
            // #4176 — a restore of the missing machine config keeps them from
            // the copy's text the checks judged, and puts its file in place
            // only where none is: a config written since that read is loaded.
            let base = match &checked {
                Some(text) => Base::Checked(text),
                None => Base::File(&prev),
            };
            if let Err(e) = save_with_base(path, base, &cfg, Kept::Keep) {
                #[cfg(windows)]
                if checked.is_some() && path.exists() {
                    return load_written_since(path);
                }
                tracing::warn!(error = %format!("{e:#}"), "could not reinstate recovered config");
            }
            note_unknown_keys(path);
            Ok(cfg)
        }
        Err(prev_err) => {
            // #4102 — and with no copy to run on, the line names the live
            // file's case the same way. Both stay ERROR with their advice:
            // this is the config the process runs on (FR-66). A missing
            // file's words also fit a device that was never enrolled.
            if not_found(&err) {
                tracing::error!(
                    path = %path.display(),
                    error = %format!("{err:#}"),
                    prev = %prev_path(path).display(),
                    prev_error = %format!("{prev_err:#}"),
                    "config missing and no usable previous copy — the host must be enrolled (again)"
                );
            } else {
                tracing::error!(
                    path = %path.display(),
                    error = %format!("{err:#}"),
                    prev = %prev_path(path).display(),
                    prev_error = %format!("{prev_err:#}"),
                    "config unreadable and no usable previous copy — the host must be re-enrolled"
                );
            }
            Err(err)
        }
    }
}

/// Read a config that is EXPECTED to be absent — a probe, not a load.
///
/// FR-66. [`load`] is deliberately **not** a neutral reader: with no usable
/// previous copy it logs at ERROR that the host must be (re-)enrolled.
/// That is correct for the config a process RUNS ON — it is the 2026-08-12
/// all-NUL self-heal, where the worker really was exit-1'ing every 60 s and
/// re-enrollment really was the remedy — and wrong for a caller merely asking
/// whether an optional file happens to exist.
///
/// The distinction is not academic: `netd_enabled()` probed the machine-global
/// path through `load` for one optional boolean, so every healthy user-context
/// install (worker in session 1, config under `%APPDATA%`) was told to
/// re-enroll on **every service start**, about a host with both enrollments
/// connected. The prescribed remedy is destructive — removal is final and a
/// re-enrolled device never gets its old overlay address back — and the noise
/// also buried the genuine all-NUL case, which emits the identical line.
///
/// Absent, unreadable and unparseable all collapse to `None`: a probe has no
/// recovery path and no opinion about which it hit. Details go to `debug!`.
///
/// ⚠️ Never use this for the config the process runs on. Silently returning
/// `None` there is precisely the "running on an older config must never look
/// like a normal boot" failure that [`load`]'s ERROR exists to prevent.
pub fn read_if_present(path: &PathBuf) -> Option<AgentConfig> {
    match try_load(path) {
        Ok(cfg) => Some(cfg),
        Err(e) => {
            tracing::debug!(
                path = %path.display(),
                error = %format!("{e:#}"),
                "optional config not readable — treating as absent"
            );
            None
        }
    }
}

/// FR-129 B1 — what is at a config path that an enrollment is about to be
/// folded into, or written over ([`read_merge_base`]).
#[derive(Debug)]
pub enum MergeBase {
    /// Nothing at the path: a first install.
    Absent,
    /// The config loads: the enrollment folds into it.
    Loaded(AgentConfig),
    /// Something is at the path and does not load. `recovered` is its last
    /// good copy (`.prev`) when that one loads — what [`load`] itself would
    /// run on at the daemon's next start — else `None`, and the merge writes
    /// a fresh config.
    Unreadable {
        /// Why, on one line, for the person.
        reason: String,
        recovered: Option<AgentConfig>,
    },
    /// #3116 — this process may not read the path at all: a setup wizard
    /// that is not elevated, against the machine-global config only SYSTEM
    /// and Administrators may open (#3073). Neither absent nor damaged — the
    /// file may be perfectly good — so nothing may be decided about it, and a
    /// merge must stop before it spends an enrollment token on a config it
    /// could not write either ([`describe_denied`]).
    Denied {
        /// Why, on one line, for the person.
        reason: String,
    },
    /// #3609 — Windows, the machine-global config: it is there, and after the
    /// machine tree's repair it is still not private to the computer's
    /// administrators. It is never folded into an enrollment: whoever else
    /// could change it may have chosen what it holds. The caller writes a
    /// fresh config in its place and says so ([`describe_not_private`]).
    /// A file that could not be judged as the machine's, a link, a folder, or
    /// a path in a folder below the machine folder reads so too.
    NotPrivate {
        /// Why, on one line: the entry and the reason.
        reason: String,
    },
    /// Windows, the machine-global config: the machine folder holds a file
    /// that was not the machine's as found, and the elevated writer could not
    /// keep it aside (`machine_tree::keep_aside_what_was_not_the_machines`).
    /// Nothing is decided about the config, and the writer stops before it
    /// spends an enrollment token.
    Stopped {
        /// Which file, why, and what to do, on one line.
        reason: String,
    },
}

impl MergeBase {
    /// The config to fold the enrollment into, if there is one. `Denied` and
    /// `Stopped` have none to give; a caller stops on them before it gets
    /// here.
    pub fn into_config(self) -> Option<AgentConfig> {
        match self {
            MergeBase::Absent
            | MergeBase::Denied { .. }
            | MergeBase::NotPrivate { .. }
            | MergeBase::Stopped { .. } => None,
            MergeBase::Loaded(cfg) => Some(cfg),
            MergeBase::Unreadable { recovered, .. } => recovered,
        }
    }
}

/// FR-129 B1 (#2338) — read a config that an enrollment is about to be folded
/// into, or written over.
///
/// [`read_if_present`] is a probe: absent, unreadable and unparseable all
/// collapse to `None`, which is right for a caller asking whether an optional
/// file happens to exist and wrong for one about to WRITE the path. A merge
/// that read a damaged config as absent would write a fresh one over it — the
/// device's private network, routes and lock policy gone and nobody told,
/// #2338 by another road — and [`save`] would not even keep the damaged file:
/// its `.prev` rotation runs only for a file that still parses, so that a
/// broken file never overwrites the last good copy. This tells the three apart
/// and, for a file that does not load, recovers from `.prev` exactly as
/// [`load`] does, without [`load`]'s side effects (it rewrites the live file
/// and logs "must be re-enrolled" at ERROR): the caller is about to write the
/// path itself, and says what it found ([`describe_unreadable`]).
///
/// #3116 — and a file this process may not read is told apart from both: it
/// is [`MergeBase::Denied`], never `Unreadable`, whose wording ("a fresh
/// config is written, and this device's earlier settings do not carry over")
/// would be false about a file that is only closed to the reader.
///
/// #3609 — at the machine-global location on Windows the merge base is the
/// config SYSTEM runs, and only an elevated writer reads it (Setup's machine
/// write, `roomlerd enroll --machine-global`, `roomlerd adopt-enrollment`). The
/// machine tree is repaired first, as the save that follows will, and a config
/// that then fails its check is [`MergeBase::NotPrivate`], never folded into;
/// a config that does not load is recovered only from a `.prev` that passes.
///
/// At the machine-global location, an elevated save folds an enrollment only
/// into the config file it judged, read through the same open file. A file
/// that could not be judged as the machine's, a link, a folder, or a path in a
/// folder below the machine folder is never folded into either.
pub fn read_merge_base(path: &PathBuf) -> MergeBase {
    #[cfg(windows)]
    if let Some(tree) = machine_tree_of(path) {
        return machine_merge_base(path, &tree, crate::machine_tree::Switches::from_env());
    }
    merge_base(path, || Ok(()), try_load)
}

/// #3609 — [`read_merge_base`] at the machine-global location: the config
/// opened once (`machine_tree::open_config`), the repair and the judgments of
/// that open file before anything is folded (`machine_tree::may_fold`), what
/// is folded read through the same handle, and the `.prev` only where a start
/// would take it ([`copy_beside_the_config`]). A config that does not open for
/// another reason is still judged, by its path and by the same rule
/// (`machine_tree::may_recover`): a refusal is [`MergeBase::NotPrivate`], and
/// otherwise it is [`MergeBase::Unreadable`].
///
/// Whatever the config's state, what the machine folder holds that was not
/// the machine's as found is kept aside, the config too when it is refused
/// (`machine_tree::keep_aside_what_was_not_the_machines`). When something
/// cannot be kept aside, the answer is [`MergeBase::Stopped`].
#[cfg(windows)]
fn machine_merge_base(
    path: &std::path::Path,
    tree: &crate::machine_tree::MachineTree,
    switches: crate::machine_tree::Switches,
) -> MergeBase {
    use crate::machine_tree::{ConfigOpen, Outgoing};
    // #4453 — a `.prev` beside a config that does not load is taken or
    // refused as a start takes or refuses it, by what it inherits as found
    // (`machine_tree::copy_inherits_as_found`).
    let copy = copy_beside_the_config(tree);
    let config = match crate::machine_tree::open_config(tree, path) {
        ConfigOpen::Absent => {
            return after_keeping_aside(tree, Outgoing::Kept, switches, MergeBase::Absent);
        }
        ConfigOpen::Denied(why) => {
            let denied = MergeBase::Denied {
                reason: one_line(&why),
            };
            return after_keeping_aside(tree, Outgoing::Kept, switches, denied);
        }
        ConfigOpen::Failed(why) => {
            if let Err(not) = crate::machine_tree::may_recover(tree, path, switches) {
                return not_folded(not);
            }
            return MergeBase::Unreadable {
                reason: one_line(&why),
                recovered: copy(&prev_path(path)).ok(),
            };
        }
        ConfigOpen::NotAFile(why) => {
            // A link or a folder at a name in the machine folder itself is
            // kept aside as itself; the folder, or a path below it, never.
            let outgoing = if path.parent() == Some(tree.folder()) {
                Outgoing::Refused(path, &why)
            } else {
                Outgoing::Kept
            };
            let refused = MergeBase::NotPrivate {
                reason: one_line(&why),
            };
            return after_keeping_aside(tree, outgoing, switches, refused);
        }
        ConfigOpen::File(config) => config,
    };
    if let Err(not) = crate::machine_tree::may_fold(tree, &config, switches) {
        return not_folded(not);
    }
    let loaded = match config.read_bytes(u64::MAX) {
        Ok(Some(bytes)) => parse_bytes(bytes, path),
        Ok(None) => Err(anyhow::anyhow!("{} is too large", path.display())),
        Err(why) => Err(anyhow::anyhow!("{why}")),
    };
    match loaded {
        Ok(cfg) => MergeBase::Loaded(cfg),
        Err(e) => MergeBase::Unreadable {
            reason: one_line(&format!("{e:#}")),
            recovered: copy(&prev_path(path)).ok(),
        },
    }
}

/// What [`machine_merge_base`] answers once what the machine folder holds that
/// was not the machine's as found is kept aside, `outgoing` saying what it
/// makes of the file at the writer's path
/// (`machine_tree::keep_aside_what_was_not_the_machines`): `answer`, or
/// [`MergeBase::Stopped`] when something could not be kept aside.
#[cfg(windows)]
fn after_keeping_aside(
    tree: &crate::machine_tree::MachineTree,
    outgoing: crate::machine_tree::Outgoing<'_>,
    switches: crate::machine_tree::Switches,
    answer: MergeBase,
) -> MergeBase {
    match crate::machine_tree::keep_aside_what_was_not_the_machines(tree, outgoing, switches) {
        Ok(()) => answer,
        Err(why) => MergeBase::Stopped { reason: why },
    }
}

/// [`machine_merge_base`]'s answer for a config `machine_tree::may_fold` or
/// `machine_tree::may_recover` does not let the writer fold into.
#[cfg(windows)]
fn not_folded(not: crate::machine_tree::NotFolded) -> MergeBase {
    use crate::machine_tree::NotFolded;
    match not {
        NotFolded::Refused(why) => MergeBase::NotPrivate {
            reason: one_line(&why),
        },
        NotFolded::Stopped(why) => MergeBase::Stopped { reason: why },
    }
}

/// The merge base at `path`. `private` says, once the file is known to be
/// there and open to this process, whether it may be folded into at all;
/// `prev` reads the last good copy that a config which does not load is
/// recovered from.
fn merge_base(
    path: &PathBuf,
    private: impl FnOnce() -> Result<(), String>,
    prev: impl FnOnce(&PathBuf) -> Result<AgentConfig>,
) -> MergeBase {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return MergeBase::Absent,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return MergeBase::Denied {
                reason: one_line(&e.to_string()),
            };
        }
        _ => {}
    }
    let loaded = try_load(path);
    if let Err(e) = &loaded
        && permission_denied(e)
    {
        return MergeBase::Denied {
            reason: one_line(&format!("{e:#}")),
        };
    }
    if let Err(reason) = private() {
        return MergeBase::NotPrivate {
            reason: one_line(&reason),
        };
    }
    match loaded {
        Ok(cfg) => MergeBase::Loaded(cfg),
        Err(e) => MergeBase::Unreadable {
            reason: one_line(&format!("{e:#}")),
            recovered: prev(&prev_path(path)).ok(),
        },
    }
}

/// #3116 — does an error chain hold an I/O "permission denied"? Windows'
/// `ERROR_ACCESS_DENIED` (5) maps to it too.
fn permission_denied(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
    })
}

/// #4058 — does an error chain hold an I/O "not found", a file that is not
/// there? Windows' `ERROR_FILE_NOT_FOUND` (2) and `ERROR_PATH_NOT_FOUND` (3)
/// map to it too. Of [`try_load`]'s errors only its read carries an I/O
/// error, so a file that is there and does not parse never answers yes.
fn not_found(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

/// #3116 — what to tell the person about a config this process may not read
/// ([`MergeBase::Denied`]). The caller adds what to do about it, which is
/// per platform (run the wizard elevated; fix a file's owner).
pub fn describe_denied(path: &std::path::Path, reason: &str) -> String {
    format!(
        "{} is there, but this process may not read it ({reason}). It is not damaged, and \
         nothing was written over it.",
        path.display()
    )
}

/// #3609 — what to tell the person about a machine-global config that is not
/// private to the computer's administrators ([`MergeBase::NotPrivate`]): it is
/// not carried over, and the enrollment is written fresh in its place.
pub fn describe_not_private(path: &std::path::Path, reason: &str) -> String {
    format!(
        "{} is not carried over, because {reason}: a config that is not private to this \
         computer's administrators never is. A fresh config is written in its place, and this \
         device's earlier settings (its private network, routes, lock policy …) do not carry over.",
        path.display()
    )
}

/// #3116 — can a [`save`] at `path` create its file? Creates the parent
/// directory, as a save would, then creates and removes the same sibling temp
/// file a save writes first. For a caller that is about to spend something it
/// cannot get back, such as a single-use enrollment token, on a write that
/// would fail: the setup wizard ran unelevated against the machine-global
/// directory, enrolled, and only then failed on "creating parent dir".
///
/// FR-145 P3b — at the machine-global location on Windows, through the folder
/// a save holds (`probe_held`).
pub fn probe_writable(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    if let Some(tree) = machine_tree_of(path)
        && crate::machine_tree::held_switch_on("config")
    {
        return probe_held(&tree, path);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
    std::fs::File::create(&tmp)?;
    std::fs::remove_file(&tmp)
}

/// FR-145 P3b — [`probe_writable`] at the machine-global location: the folder
/// `path` is in, held as a save holds it ([`hold_for_a_save`]: never through a
/// link, a folder that is not there made sealed), and the save's temp file
/// made below that handle and deleted through its own. A parent or machine
/// folder owned by an account that is not an administrator is left as found
/// and answers `Ok`, as a probe by path did, with one INFO line that names it
/// and its owner: Setup's take, which follows on the background-service role,
/// takes it for Administrators. What is at the parent and the machine folder
/// once its takes and its seal have run, Setup looks at before the token
/// ([`check_machine_folder_before_the_token`]), and it stops there where such
/// an account still owns either. FR-145 P3b-3 — the same, with one INFO
/// line, where the system refuses this process the parent or the machine
/// folder (`ERROR_ACCESS_DENIED`): Setup's take may still open it to take it,
/// with the right to restore files and directories, and the look stops where
/// it may still not be opened. Any other refusal is an `Err` that names the
/// entry and why, before anything is spent.
#[cfg(windows)]
fn probe_held(
    tree: &crate::machine_tree::MachineTree,
    path: &std::path::Path,
) -> std::io::Result<()> {
    use crate::machine_tree::{HeldPath, Seal, Why, held::Refusal};
    const ERROR_ACCESS_DENIED: i32 = 5;
    let refused = |r: Refusal| match r.why {
        Why::Io(_) => std::io::Error::from(r),
        _ => std::io::Error::other(r.to_string()),
    };
    let folder = path
        .parent()
        .ok_or_else(|| std::io::Error::other(format!("{} has no folder", path.display())))?;
    let held = match HeldPath::machine_owned(tree.program_data(), folder, Seal::Private) {
        Ok(held) => held,
        Err(Refusal {
            at,
            why: Why::Foreign { owner },
        }) => {
            tracing::info!(
                path = %at.display(), %owner,
                "config: owned by an account that is not an administrator, so the probe goes no \
                 further; Setup takes it for Administrators before the save, and the save's own \
                 hold refuses it otherwise"
            );
            return Ok(());
        }
        // FR-145 P3b-3 — the parent or the machine folder, whose DACL keeps
        // this process out: Setup's take, which follows, may open it with the
        // right to restore files and directories, and the look before the
        // token stops where it still may not.
        Err(Refusal {
            at,
            why: Why::Io(e),
        }) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED)
            && (at == tree.parent() || at == tree.folder()) =>
        {
            tracing::info!(
                path = %at.display(), %e,
                "config: this process may not open it, so the probe goes no further; Setup takes \
                 it for Administrators before the save, and its look before the enroll stops \
                 where it still may not"
            );
            return Ok(());
        }
        Err(r) => return Err(refused(r)),
    };
    let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
    let name = name_of(&tmp).map_err(|e| std::io::Error::other(format!("{e:#}")))?;
    held.write_temp(&name, b"", Seal::Private)
        .map(drop)
        .map_err(refused)
}

/// Where [`keep_unreadable`] keeps a config that did not load:
/// `config.toml.unreadable` beside it. Never `.prev`, which holds the last
/// copy that DID load and is what a recovery reads.
pub fn unreadable_copy_path(path: &std::path::Path) -> PathBuf {
    path.with_extension("toml.unreadable")
}

/// Copy a config that does not load aside ([`unreadable_copy_path`]) before it
/// is written over, so whatever the person can still read out of it by hand
/// is not lost. 0600 on Unix: a damaged config can still hold a bearer token.
///
/// #3609 — into a new file of its own (`machine_tree::create_fresh`): a file
/// left under that name would keep its owner and DACL through a copy into it.
/// At the machine-global location on Windows it gets SYSTEM and Administrators
/// alone through its handle, as the config does. FR-145 P3a — there it is
/// written below the machine folder's handle ([`hold_for_a_save`]): made with
/// SYSTEM and Administrators alone, flushed, and renamed onto its name
/// relative to that handle; a refused hold writes nothing.
pub fn keep_unreadable(path: &std::path::Path) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    let dest = unreadable_copy_path(path);
    let bytes = std::fs::read(path)?;
    #[cfg(windows)]
    if let Some(held) =
        hold_for_a_save(path).map_err(|e| std::io::Error::other(format!("{e:#}")))?
    {
        let name = name_of(&dest).map_err(|e| std::io::Error::other(format!("{e:#}")))?;
        held.write_file(&name, &bytes, crate::machine_tree::Seal::Private)?;
        return Ok(dest);
    }
    let mut copy = crate::machine_tree::create_fresh(&dest)?;
    copy.write_all(&bytes)?;
    copy.sync_all()?;
    #[cfg(windows)]
    if machine_tree_of(path).is_some()
        && let Err(e) = crate::machine_tree::seal_new_file(&copy)
    {
        tracing::warn!(
            path = %dest.display(), %e,
            "config: could not give the kept copy its own owner and DACL; \
             it keeps what its folder hands down"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(dest)
}

/// What to tell the person about a config that did not load, once it has been
/// (or could not be) kept aside: the path, the reason, whether its last good
/// copy carries the device's settings over, and where the damaged file went.
/// One wording for every caller (the setup wizard, `roomlerd
/// adopt-enrollment`).
pub fn describe_unreadable(
    path: &std::path::Path,
    reason: &str,
    recovered: bool,
    kept: &Result<PathBuf, String>,
) -> String {
    let what = if recovered {
        format!(
            "{} could not be read ({reason}). Its last good copy, {}, is used instead, so this \
             device's settings carry over.",
            path.display(),
            prev_path(path).display()
        )
    } else {
        format!(
            "{} could not be read ({reason}) and has no usable previous copy: a fresh config is \
             written, and this device's earlier settings (its private network, routes, lock \
             policy …) do not carry over.",
            path.display()
        )
    };
    match kept {
        Ok(copy) => format!("{what} The unreadable file is kept as {}.", copy.display()),
        Err(e) => format!("{what} The unreadable file could not be kept ({e})."),
    }
}

/// An error chain on one line, bounded, which is what a progress row or a
/// terminal line can show.
fn one_line(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() > 300 {
        let cut: String = joined.chars().take(300).collect();
        format!("{cut}…")
    } else {
        joined
    }
}

/// #3086 — what may be said about a config that does not parse: where it stopped,
/// and a key the schema wanted. Nothing of the file. A `toml` error quotes the
/// line it stopped at in its `Display` and its `Debug`, and its message can quote
/// a value (`invalid type: string "…"`), and this file holds the agent token and
/// the overlay keys. A daemon's log goes to the server, and a wizard's page and a
/// terminal show the same words.
///
/// So the parser's error ends here: what leaves is a string with no source, and
/// nothing built on it can reach those words, however it is printed. The file is
/// there to open at that line.
fn parse_failure(raw: &str, e: &toml::de::Error) -> String {
    let mut said = String::from("TOML parse error");
    if let Some(before) = e.span().and_then(|span| raw.get(..span.start)) {
        let line = before.matches('\n').count() + 1;
        let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
        said.push_str(&format!(" at line {line}, column {column}"));
    }
    // The schema's word for a key it wanted, which no file can put there. It is
    // the one message kept: a lost key otherwise reads as something near line 1.
    // A key name read off the file never is, because a broken line can turn a
    // value into one.
    if let Some(field) = e
        .message()
        .strip_prefix("missing field `")
        .and_then(|rest| rest.strip_suffix('`'))
        && field
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        said.push_str(&format!(": missing field `{field}`"));
    }
    said
}

fn try_load(path: &PathBuf) -> Result<AgentConfig> {
    #[cfg(all(windows, test))]
    crate::machine_tree::test_support::count_open(path, false);
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading config at {}", path.display()))?;
    parse_raw(&raw, &path.display().to_string())
}

/// FR-147 — a config's text, parsed by [`try_load`]'s rules, for a reader
/// that holds the bytes and not the file: `sudo roomlerd one-row` parses what
/// a person's own process read in that person's home. `origin` names the
/// text in errors and log lines in place of a path. The keys this build does
/// not know are noted from the text itself. No `.prev` repair: that rewrite
/// ([`load`]'s) belongs to the file's own agent.
pub fn parse_text(raw: &str, origin: &str) -> Result<AgentConfig> {
    let cfg = parse_raw(raw, origin)?;
    if let Some(keys) = unknown_keys_said(raw) {
        tracing::warn!(
            origin = %origin,
            keys = %keys,
            "config keys this build does not know: ignored here, and kept in the file through every save"
        );
    }
    Ok(cfg)
}

/// What [`try_load`] does with the text it read, `origin` standing for its
/// path: every reader parses through here.
fn parse_raw(raw: &str, origin: &str) -> Result<AgentConfig> {
    let (cfg, promoted) = parse_quietly(raw, origin)?;
    say_promoted(origin, &promoted);
    Ok(cfg)
}

/// [`parse_raw`] without its lines: the config, and each plaintext server URL
/// the parse read as TLS (the field, and what it held), for the caller to say
/// ([`say_promoted`]). #4176 — the copy a waiting host asks about at every tick
/// is parsed here, and said once, by the restore ([`load_machine_copy`]).
fn parse_quietly(raw: &str, origin: &str) -> Result<(AgentConfig, Vec<(String, String)>)> {
    // An all-NUL file of the correct length is the signature of a power loss
    // between `rename` and the data reaching disk. `toml` reports it as a
    // parse error at line 1, which reads like a hand-edit typo; name it.
    if !raw.is_empty() && raw.bytes().all(|b| b == 0) {
        anyhow::bail!(
            "config at {} is {} bytes of NUL (truncated by an unclean shutdown)",
            origin,
            raw.len()
        );
    }
    let mut cfg: AgentConfig = toml::from_str(raw)
        .map_err(|e| anyhow::anyhow!("parsing config at {}: {}", origin, parse_failure(raw, &e)))?;
    // FR-101 P1b — TLS to the server whatever the file says, unless its owner
    // kept plaintext (`allow_plaintext_server`). Here, because every reader
    // parses through this function: the daemon, the probe, the recovery.
    let promoted = cfg.secure_server_urls();
    Ok((cfg, promoted))
}

/// FR-101 P1b — say each plaintext server URL a parse read as TLS
/// ([`parse_quietly`]).
fn say_promoted(origin: &str, promoted: &[(String, String)]) {
    for (field, was) in promoted {
        tracing::warn!(
            path = %origin,
            field = %field,
            was = %was,
            "a plaintext server URL in the config is read as TLS; set \
             allow_plaintext_server = true to keep plaintext (a lab without TLS)"
        );
    }
}

/// One step to a key in the config document, as `serde_ignored` reports where
/// a key it skipped sits: a table key, or an entry of an array of tables
/// (`[[orgs]]`, `[[tunnel_routes]]`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeyStep {
    Key(String),
    Index(usize),
}

/// #2078 — the keys in `raw` that this build's [`AgentConfig`] does not model,
/// each as the steps to it: a key a newer build added, set ahead of the update
/// that knows it or left behind by a rollback. Paths only, never values: the
/// file holds the agent token and the overlay keys.
///
/// `None` when `raw` does not parse as a config at all. Not the parser's error,
/// which quotes the file (#3086): no caller wants it, so none can print it.
fn unknown_keys(raw: &str) -> Option<Vec<Vec<KeyStep>>> {
    let mut found = Vec::new();
    let de = toml::de::Deserializer::parse(raw).ok()?;
    let _: AgentConfig =
        serde_ignored::deserialize(de, |path| found.push(key_steps(&path))).ok()?;
    Some(found)
}

fn key_steps(path: &serde_ignored::Path<'_>) -> Vec<KeyStep> {
    use serde_ignored::Path;
    match path {
        Path::Root => Vec::new(),
        Path::Seq { parent, index } => {
            let mut steps = key_steps(parent);
            steps.push(KeyStep::Index(*index));
            steps
        }
        Path::Map { parent, key } => {
            let mut steps = key_steps(parent);
            steps.push(KeyStep::Key(key.clone()));
            steps
        }
        Path::Some { parent }
        | Path::NewtypeStruct { parent }
        | Path::NewtypeVariant { parent } => key_steps(parent),
    }
}

/// `orgs.0.future_key`, for the log.
fn dotted(steps: &[KeyStep]) -> String {
    steps
        .iter()
        .map(|s| match s {
            KeyStep::Key(k) => k.clone(),
            KeyStep::Index(i) => i.to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// The key that names an entry of the array of tables `array`: an org's
/// `tenant_id`, a route's `id`. THIS build's, per array — never a key read off
/// the entry on disk, which a newer build wrote: an `id` it added to an org's
/// entry looks like an identity and no org this build writes carries one, so
/// keying on it finds nothing, and every key on the entry is lost — the old
/// behaviour, in exactly the array the merge exists for. `tenant_id` and not
/// `label` for an org: `promote_org_to_primary` puts the demoted primary under
/// the promoted org's label. A route's `id` may be empty (`#[serde(default)]`),
/// and an empty one is no identity: [`same_entry`] finds nothing by it.
/// An array not named here (`forward_acl.allowlist`) has no identity, and a
/// key inside one of its entries is dropped, with the WARN. A test holds every
/// array of tables this build writes to naming its identity, or its lack of one.
fn entry_identity(array: &str) -> Option<&'static str> {
    match array {
        "orgs" => Some("tenant_id"),
        "tunnel_routes" => Some("id"),
        _ => None,
    }
}

/// Where `entry`, from the file being replaced, sits in `out` now — the array
/// `array` as the save writes it: found by its identity, never by its
/// position. A save that adds or removes an org moves the entries, and
/// promoting one puts the demoted primary at the promoted org's index
/// (`promote_org_to_primary`), so the same index can hold another org with the
/// array's length unchanged. A key copied onto another org would be worse than
/// a key lost. `None` when the array has no identity, the entry's is absent
/// or empty, or not exactly one entry in `out` carries the same.
fn same_entry(array: &str, entry: &toml::Table, out: &[toml::Value]) -> Option<usize> {
    let key = entry_identity(array)?;
    let want = entry
        .get(key)
        .and_then(toml::Value::as_str)
        .filter(|s| !s.is_empty())?;
    let mut hits = out
        .iter()
        .enumerate()
        .filter(|(_, v)| v.get(key).and_then(toml::Value::as_str) == Some(want));
    let (i, _) = hits.next()?;
    hits.next().is_none().then_some(i)
}

/// Copies the key at `steps` from `disk` into `out`, which must already hold
/// every table on the way; an entry of an array of tables is found by
/// [`same_entry`]. `false` = not kept.
fn copy_key(disk: &toml::Table, out: &mut toml::Table, steps: &[KeyStep]) -> bool {
    match steps {
        [KeyStep::Key(k)] => match disk.get(k) {
            Some(value) => {
                if !out.contains_key(k) {
                    out.insert(k.clone(), value.clone());
                }
                true
            }
            None => false,
        },
        [KeyStep::Key(k), KeyStep::Index(n), rest @ ..] => {
            let (Some(toml::Value::Array(d)), Some(toml::Value::Array(o))) =
                (disk.get(k), out.get_mut(k))
            else {
                return false;
            };
            let Some(toml::Value::Table(entry)) = d.get(*n) else {
                return false;
            };
            let Some(i) = same_entry(k, entry, o) else {
                return false;
            };
            match o.get_mut(i) {
                Some(toml::Value::Table(o)) => copy_key(entry, o, rest),
                _ => false,
            }
        }
        [KeyStep::Key(k), rest @ ..] => match (disk.get(k), out.get_mut(k)) {
            (Some(toml::Value::Table(d)), Some(toml::Value::Table(o))) => copy_key(d, o, rest),
            _ => false,
        },
        _ => false,
    }
}

/// #2078 — `plain` (the struct's own serialisation) plus every key of `raw`
/// (the file being replaced) at `unknown`, each where it was. Read back, the
/// result must serialise to exactly `plain`: the merge may only ADD what this
/// build ignores and never change a key it knows, so a key it cleared stays
/// cleared. Returns the text and the keys it could not keep.
///
/// The errors are fixed strings on purpose: a TOML error quotes the line it
/// stopped at, and these lines hold the agent token and the overlay keys.
fn merge_unknown_keys(
    raw: &str,
    plain: &str,
    unknown: &[Vec<KeyStep>],
) -> std::result::Result<(String, Vec<String>), &'static str> {
    let disk: toml::Table =
        toml::from_str(raw).map_err(|_| "the file being replaced did not parse as a table")?;
    let mut out: toml::Table =
        toml::from_str(plain).map_err(|_| "the config being saved did not parse as a table")?;
    let mut lost = Vec::new();
    for steps in unknown {
        if !copy_key(&disk, &mut out, steps) {
            lost.push(dotted(steps));
        }
    }
    let merged = toml::to_string_pretty(&out).map_err(|_| "the merged table did not serialise")?;
    let back: AgentConfig =
        toml::from_str(&merged).map_err(|_| "the merged text did not read back as a config")?;
    let again = toml::to_string_pretty(&back).map_err(|_| "the merged config did not serialise")?;
    if again != plain {
        return Err("the merged text changed a key this build knows");
    }
    Ok((merged, lost))
}

/// #3609 — `file`'s text, when it is a plain file that SYSTEM and
/// Administrators alone may change (`machine_tree::read_checked`, through the
/// handle it was checked on); `None` otherwise, or when it is not there.
fn private_text(file: &std::path::Path) -> Option<String> {
    #[cfg(windows)]
    {
        let bytes = crate::machine_tree::read_checked(file, 1 << 20).ok()??;
        String::from_utf8(bytes).ok()
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        None
    }
}

/// #2078 — the text [`save`] writes over `path`: `cfg`, plus every key `base`
/// holds that this build does not model. `base` is the file being replaced:
/// `path` itself, or on [`load`]'s recovery the `.prev` copy it loaded, since
/// that live file may not even be there. Before this, every save erased them:
/// a key set ahead of the update that knows it was gone by the old daemon's
/// stop, and a rollback erased every newer key for good.
///
/// #3087 — a `base` that is there and does not read as a config holds no keys
/// this can see, and its last good copy does. That is the config a recovery has
/// just loaded, and [`read_merge_base`]'s callers name no base when they save it.
///
/// A base with no such key is written exactly as before, byte for byte, and
/// any failure to keep them saves `cfg` alone and says so: the worst case is
/// the old behaviour. Comments are still lost; that needs an in-place editor.
///
/// #3609 — at the machine location (`machine`) a key is kept only from a file
/// that SYSTEM and Administrators alone may change (`machine_tree::read_checked`,
/// after the save's own repair): what any other account could have put in a
/// file there never reaches the machine config, as the fold refuses such a
/// config ([`read_merge_base`]).
///
/// This half chooses the base and reads it; [`keep_unknown_keys`] makes the
/// text from what it read, as it does for [`serialise_over`], which is handed
/// the outgoing bytes and reads no file.
fn serialise_for(
    path: &std::path::Path,
    base: &std::path::Path,
    cfg: &AgentConfig,
    machine: bool,
) -> Result<String> {
    let plain = toml::to_string_pretty(cfg).context("serialising config")?;
    let read = |file: &std::path::Path| {
        let raw = if machine {
            private_text(file)?
        } else {
            std::fs::read_to_string(file).ok()?
        };
        let unknown = unknown_keys(&raw)?;
        Some((raw, unknown))
    };
    // No file yet: a first save, nothing to keep.
    if matches!(base.try_exists(), Ok(false)) {
        return Ok(plain);
    }
    let copy = prev_path(path);
    let (raw, base, unknown) = if let Some((raw, unknown)) = read(base) {
        (raw, base, unknown)
    } else if let Some((raw, unknown)) = read(&copy) {
        (raw, copy.as_path(), unknown)
    } else {
        // Said with a fixed string: a parse error quotes the line it stopped
        // at, and the file holds the agent token and the overlay keys.
        tracing::warn!(
            path = %path.display(),
            base = %base.display(),
            "the config being replaced does not read as a config (at the machine location: or \
             is not private to the computer's administrators), and neither does its last good \
             copy: keys this build does not know in them, if any, are NOT kept through this save"
        );
        return Ok(plain);
    };
    Ok(keep_unknown_keys(path, base, &raw, plain, &unknown).0)
}

/// #2078 — `plain`, the text of the config being saved, with every key of
/// `unknown` copied in from `raw`, the text of `base` it replaces at `path`;
/// and the dotted names of those keys it could not keep. `plain` alone when
/// `unknown` is empty, and when the merge fails (every key is then one it did
/// not keep). A key not kept is said, with a fixed string.
fn keep_unknown_keys(
    path: &std::path::Path,
    base: &std::path::Path,
    raw: &str,
    plain: String,
    unknown: &[Vec<KeyStep>],
) -> (String, Vec<String>) {
    if unknown.is_empty() {
        return (plain, Vec::new());
    }
    match merge_unknown_keys(raw, &plain, unknown) {
        Ok((merged, lost)) => {
            if !lost.is_empty() {
                tracing::warn!(
                    path = %path.display(),
                    base = %base.display(),
                    keys = %lost.join(", "),
                    "config keys this build does not know were NOT kept through this save: \
                     the org, route or table that held them is not in it"
                );
            }
            (merged, lost)
        }
        Err(why) => {
            let keys: Vec<String> = unknown.iter().map(|s| dotted(s)).collect();
            tracing::warn!(
                path = %path.display(),
                base = %base.display(),
                keys = %keys.join(", "),
                why,
                "config keys this build does not know were NOT kept through this save"
            );
            (plain, keys)
        }
    }
}

/// FR-147 — the text [`save`] writes over a config file that holds
/// `outgoing`, made from those bytes alone: it reads no file. For a caller
/// that has read the live file once and checked it, and must write over the
/// bytes it checked and nothing read later (`roomlerd one-row-home convert`).
/// Also returns the dotted names of the keys this build does not know that it
/// could not keep; `origin` names the file where that is said. An `outgoing`
/// that does not read as a config holds no key this can see: the text is
/// `cfg` alone, as [`save`] writes when neither the file nor its last good
/// copy reads.
pub fn serialise_over(
    cfg: &AgentConfig,
    outgoing: &str,
    origin: &std::path::Path,
) -> Result<(String, Vec<String>)> {
    let plain = toml::to_string_pretty(cfg).context("serialising config")?;
    let Some(unknown) = unknown_keys(outgoing) else {
        return Ok((plain, Vec::new()));
    };
    Ok(keep_unknown_keys(origin, origin, outgoing, plain, &unknown))
}

/// #2078 — names the keys this build ignores in the config it runs on, once per
/// process and file: after a rollback, or a key set ahead of the update that
/// knows it, "my setting did nothing" has its answer in the log. Key paths
/// only; the file holds secrets.
/// FR-137 S-B7 (decision D11) — FR-90's 23 config keys, retired with Hive.
/// Every recent agent wrote them, Hive host or not (`false` and `[]` included),
/// so nearly every `config.toml` in the fleet carries them. They stay through
/// every save (the unknown-key merge, S-B6: never add `deny_unknown_fields`),
/// and a build from a revert reads them again. What they are not is news: the
/// once-per-start WARN below leaves them out, or every host would log the same
/// twenty-odd keys at every start.
pub(crate) const RETIRED_KEYS: [&str; 23] = [
    "hive_enabled",
    "hive_accounts",
    "hive_roots",
    "hive_max_sessions",
    "hive_harness",
    "hive_api_key_helper",
    "hive_api_workspace_id",
    "hive_update_wait_secs",
    "hive_core_memory",
    "hive_adopt",
    "hive_allow_passwordless_sudo",
    "hive_replica",
    "hive_archive",
    "hive_store_quota_mib",
    "vault_enabled",
    "vault_activity_log",
    "hive_net",
    "hive_ssh",
    "hive_egress",
    "hive_worker",
    "knowhow_scan_roots",
    "knowhow_scan_listeners",
    "knowhow_probe_reach",
];

/// Is this dotted path one of [`RETIRED_KEYS`], or inside one (the
/// `hive_accounts` table)?
fn is_retired_key(dotted: &str) -> bool {
    RETIRED_KEYS.contains(&dotted.split('.').next().unwrap_or(dotted))
}

fn note_unknown_keys(path: &PathBuf) {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return;
    };
    note_unknown_keys_in(path, &raw);
}

/// [`note_unknown_keys`] for `raw`, the text of the config at `path` that was
/// read already: once a path and a set of keys.
fn note_unknown_keys_in(path: &PathBuf, raw: &str) {
    static NOTED: std::sync::Mutex<Vec<(PathBuf, String)>> = std::sync::Mutex::new(Vec::new());
    let Some(keys) = unknown_keys_said(raw) else {
        return;
    };
    {
        let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        if noted.iter().any(|(p, k)| p == path && *k == keys) {
            return;
        }
        noted.push((path.clone(), keys.clone()));
    }
    tracing::warn!(
        path = %path.display(),
        keys = %keys,
        "config keys this build does not know: ignored here, and kept in the file through every save"
    );
}

/// The keys in `raw` this build does not know, the retired ones left out,
/// joined for one log line. `None` when there are none, or `raw` does not
/// parse as a config.
fn unknown_keys_said(raw: &str) -> Option<String> {
    let keys = unknown_keys(raw)?
        .iter()
        .map(|s| dotted(s))
        .filter(|k| !is_retired_key(k))
        .collect::<Vec<_>>();
    (!keys.is_empty()).then(|| keys.join(", "))
}

/// Write `cfg` at `path` ([`save_with_base`], the file at `path` its base).
///
/// The machine-global config on Windows (`%ProgramData%\roomler\roomler`,
/// [`crate::machine_tree`]) is saved by handle (FR-145 P3a): the machine
/// folder is held first, at the end of a walk from `%ProgramData%` that
/// refuses a link and a parent or machine folder owned by an account other
/// than an administrator; the temp file, the `.prev` rotation, the rename
/// onto `config.toml` and the copy of a config that does not load
/// ([`keep_unreadable`]) all go below that handle, under the names a save by
/// path uses. `ROOMLERD_MACHINE_TREE_HELD=0` saves by path, with one WARN.
pub fn save(path: &PathBuf, cfg: &AgentConfig) -> Result<()> {
    save_with_base(path, Base::File(path), cfg, Kept::Keep)
}

/// #3666 — [`save`] for an elevated writer that folded nothing into what was
/// at `path` (`roomlerd enroll`, `roomlerd adopt-enrollment` and Setup's
/// machine write, whose merge base was absent, damaged past recovery, or not
/// the machine's as found). At the machine-global location on Windows it keeps
/// nothing the folder held: the old `.prev` is removed once the save's repair
/// has sealed the folder, the outgoing config is not kept as `.prev`, and no
/// key this build does not know is carried over. Otherwise a planted `.prev`
/// would be sealed by the repair and recovered from after any damage, and a
/// planted key would ride into the new config. Anywhere else it is [`save`].
pub fn save_fresh(path: &PathBuf, cfg: &AgentConfig) -> Result<()> {
    save_with_base(path, Base::File(path), cfg, Kept::Drop)
}

/// #3666 — what a save keeps of the files it replaces: the outgoing config as
/// `.prev`, and the keys this build does not know ([`Kept::Keep`]), or, at the
/// machine-global location on Windows, nothing ([`Kept::Drop`],
/// [`save_fresh`]). Decided by the writer from its merge base and carried to
/// the save, never read again there: between the two, the writer takes the
/// machine folder and seals its parent, and after that a tree that was not the
/// machine's reads as if it were.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    Keep,
    Drop,
}

/// #3116 — the saves a daemon makes while it starts. They write the copy it
/// LOADED (a migration stamp, a minted WireGuard or SSH key, the crash
/// bookkeeping), where every later writer reloads the file under the
/// daemon-wide write lock first (the clean-run promotion, the LocalAPI, remote
/// configuration, `org join`). So these are the only writes that can put an
/// older copy back over a newer one, and on Windows one did: the MSI restarts
/// the service before the setup wizard writes the enrollment it folded, the
/// worker loads the file from before the reinstall, and its first save, a
/// second after the wizard's, wrote that copy back. The reinstall's new
/// enrollment never took.
///
/// A startup save therefore replaces the file only while it is still the one
/// this daemon loaded or last wrote itself. Once another process has written
/// it, the save is refused: this run keeps its in-memory copy, and the next
/// start runs on the newer file. The writer restarts the daemon onto it, as
/// the setup wizard and `install.sh` do.
pub struct StartupWrites {
    path: PathBuf,
    /// The file as this daemon last knew it: read right after the load, then
    /// after each of its own saves. `None` when it could not be read, which
    /// leaves the saves unguarded, as they all were before.
    seen: Option<Vec<u8>>,
    /// FR-43 P3a — this daemon runs on a view of the file, so its copy is
    /// never the file's to write ([`Self::read_only`]).
    read_only: bool,
}

impl StartupWrites {
    /// Call right after [`load`] has returned the config this daemon runs on.
    /// The file is read again here, so a write landing between the load's read
    /// and this one, microseconds apart, would pass for the daemon's own copy.
    /// The setup wizard never writes there: it waits for the daemon's LocalAPI,
    /// which comes up after every startup save.
    pub fn after_load(path: &std::path::Path) -> Self {
        Self {
            path: path.to_path_buf(),
            seen: std::fs::read(path).ok(),
            read_only: false,
        }
    }

    /// FR-43 P3a — for a process running on
    /// [`AgentConfig::for_unenrolled_worker`]'s view: every save succeeds and
    /// writes nothing, so a view never lands on the person's file.
    pub fn read_only(path: &std::path::Path) -> Self {
        Self {
            path: path.to_path_buf(),
            seen: None,
            read_only: true,
        }
    }

    /// [`save`] `cfg`, unless another process has written the file since this
    /// daemon loaded it or last wrote it. A file that is gone, or cannot be
    /// read back, is not written either: an uninstall or an unenroll removed
    /// it, and a startup save must not bring the enrollment back.
    pub fn save(&mut self, cfg: &AgentConfig) -> Result<()> {
        if self.read_only {
            return Ok(());
        }
        if let Some(seen) = &self.seen {
            let now = std::fs::read(&self.path).with_context(|| {
                format!(
                    "{} could not be read back before a startup save, so it is not written",
                    self.path.display()
                )
            })?;
            if &now != seen {
                anyhow::bail!(
                    "{} changed on disk after this daemon loaded it: another process wrote it \
                     (a re-enrollment, an installer). This run's copy is not written over it, \
                     and the next start runs on the newer file",
                    self.path.display()
                );
            }
        }
        save(&self.path, cfg)?;
        self.seen = std::fs::read(&self.path).ok();
        Ok(())
    }
}

/// What [`save_with_base`] keeps the keys this build does not know from
/// (#2078), and how it puts its file in place.
#[derive(Clone, Copy)]
enum Base<'a> {
    /// The file at this path, read by the save: the config being replaced, or
    /// the `.prev` a recovery loaded. The new file replaces the config.
    File(&'a std::path::Path),
    /// #4176 — the text of the copy a restore of the missing machine config
    /// read through the machine's checks ([`load_machine_copy`]): the keys
    /// come from these bytes, never from a second read. No outgoing config is
    /// kept as `.prev`, and the new file takes the config's name only where no
    /// file has it ([`move_where_none_is`]).
    Checked(&'a str),
}

/// [`save`], keeping the keys this build does not know of `base` rather than
/// of the file at `path` (#2078): [`load`]'s recovery reinstates the `.prev`
/// copy it loaded over a live file that does not parse, and the keys to keep
/// are the copy's. `kept`: [`Kept`].
fn save_with_base(path: &PathBuf, base: Base<'_>, cfg: &AgentConfig, kept: Kept) -> Result<()> {
    // FR-145 P3a — at the machine-global location on Windows, the machine
    // folder is held first, by its own handle at the end of a walk from
    // `%ProgramData%` ([`hold_for_a_save`]). A link on the way, or a parent or
    // machine folder that an account other than an administrator owns, stops
    // the save here with nothing changed; every write below goes through that
    // handle ([`place_held`]).
    #[cfg(windows)]
    let held = hold_for_a_save(path)?;
    #[cfg(windows)]
    let by_path = held.is_none();
    #[cfg(not(windows))]
    let by_path = true;
    if by_path && let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating parent dir {}", parent.display()))?;
    }
    // #3609 — at the machine-global location on Windows, the chain is
    // repaired before anything is written into it, so the temp file below is
    // made in a folder only SYSTEM and Administrators may change. The repair
    // replaced W4(c)'s four `icacls` steps (#3073, #3291): it runs in-process,
    // and on a chain already as it should be it changes nothing.
    #[cfg(windows)]
    let machine = machine_tree_for_a_save(path, kept == Kept::Drop)
        .map_err(anyhow::Error::msg)?
        .map(|(tree, closed)| {
            if crate::machine_tree::Switches::from_env().repair {
                crate::machine_tree::log_repairs(&crate::machine_tree::repair_under(
                    &tree, true, &closed,
                ));
            }
            // Each folder held for the save that the repair did not set is
            // written back here, as it was found.
            drop(closed);
            tree
        });
    // #3666 — a fresh machine save keeps nothing the folder held. The old
    // `.prev` goes now, in a folder the repair has just sealed, so no other
    // account can put one back before the new config takes its name.
    #[cfg(windows)]
    let fresh = machine.is_some() && kept == Kept::Drop;
    #[cfg(not(windows))]
    let fresh = {
        let _ = kept;
        false
    };
    if fresh {
        let prev = prev_path(path);
        #[cfg(windows)]
        let removed = match &held {
            Some(held) => held
                .remove_file(&name_of(&prev)?)
                .map(drop)
                .map_err(std::io::Error::from),
            None => std::fs::remove_file(&prev),
        };
        #[cfg(not(windows))]
        let removed = std::fs::remove_file(&prev);
        match removed {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                path = %prev.display(), %e,
                "config: the old machine .prev was not removed; a load recovers from it \
                 only while it passes the machine tree's check"
            ),
        }
    }
    #[cfg(windows)]
    let at_machine = machine.is_some();
    #[cfg(not(windows))]
    let at_machine = false;
    let restore = matches!(base, Base::Checked(_));
    let serialised = match base {
        _ if fresh => toml::to_string_pretty(cfg).context("serialising config")?,
        Base::File(base) => serialise_for(path, base, cfg, at_machine)?,
        Base::Checked(text) => serialise_over(cfg, text, &prev_path(path))?.0,
    };
    #[cfg(windows)]
    if let Some(held) = &held {
        return place_held(held, path, &serialised, fresh, restore);
    }

    // ATOMIC (P6 hardening): write a sibling temp file, then rename over
    // the target. The file holds `agent_token` — a torn `fs::write`
    // (power loss / crash mid-write) used to brick enrollment. `rename`
    // within one directory is atomic on Unix and uses
    // MOVEFILE_REPLACE_EXISTING semantics on Windows. The temp name is
    // pid-suffixed so two PROCESSES (daemon + tray/CLI) can't collide on
    // the temp file itself; last-writer-wins on the rename is the
    // documented cross-process limitation.
    //
    // DURABILITY (2026-08-12): rename-atomicity alone does NOT survive
    // power loss — it only orders the *metadata*. NTFS journals metadata
    // but not file data, so a rename can land while the temp file's bytes
    // are still in the page cache; the post-crash file then has the right
    // name and the right LENGTH but is entirely NUL. That is not a
    // hypothetical: devbox lost power mid-save and came back with a
    // 2995-byte all-NUL config.toml, which crash-looped the worker
    // (exit 1 immediately after "resolved load path") until re-enrolled.
    // `sync_all()` before the rename is what makes the guarantee real:
    // the bytes are on disk first, so the crash window can only ever
    // yield the OLD file or the NEW file.
    //
    // #3609 — and the temp file is one this save made: a file left under its
    // name is removed first and `create_new` refuses one that appears, because
    // a write into it would keep that file's owner and DACL, and the rename
    // would hand them to the config. At the machine location it is given its
    // own owner and DACL through its handle before it takes the name.
    let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
    {
        use std::io::Write as _;
        let mut f = crate::machine_tree::create_fresh(&tmp)
            .with_context(|| format!("creating config temp file {}", tmp.display()))?;
        f.write_all(serialised.as_bytes())
            .with_context(|| format!("writing config temp file {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("fsync config temp file {}", tmp.display()))?;
        #[cfg(windows)]
        if machine.is_some()
            && let Err(e) = crate::machine_tree::seal_new_file(&f)
        {
            tracing::warn!(
                path = %tmp.display(), %e,
                "config: could not give the new machine config its own owner and DACL; \
                 it keeps what its folder hands down until the next repair"
            );
        }
    }

    // Tighten permissions on Unix BEFORE the rename — the file holds a
    // bearer token, and the temp file must never be world-readable even
    // for an instant at the final path.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&tmp)?.permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&tmp, perms)?;
    }

    // Rotate the outgoing file to `.prev` so `load` has something to recover
    // from. Gated on it still parsing: a corrupt live file must never be
    // allowed to overwrite the last known-good rotation. Best-effort — a
    // failed rotation costs recoverability, not correctness. #3609 — through a
    // new file of its own, as the config's own temp, and at the machine
    // location only from a config that passes the machine tree's check.
    // #3666 — and never on a fresh machine save: the outgoing config was not
    // the machine's, and the repair has just made it pass that check. #4176 —
    // nor on a restore, which replaces nothing.
    if !fresh && !restore && try_load(path).is_ok() {
        #[cfg(windows)]
        let rotated = rotate_prev(path, machine.is_some());
        #[cfg(not(windows))]
        let rotated = rotate_prev(path, false);
        if let Err(e) = rotated {
            tracing::warn!(
                path = %path.display(), error = %format!("{e:#}"),
                "config: the outgoing config was not kept as .prev"
            );
        }
    }

    #[cfg(windows)]
    if restore {
        return move_where_none_is(&tmp, path);
    }
    std::fs::rename(&tmp, path).with_context(|| {
        // Best-effort cleanup so failed saves don't accrete temp files.
        let _ = std::fs::remove_file(&tmp);
        format!("renaming config into place at {}", path.display())
    })?;

    // Make the rename itself durable. Best-effort: a failure here means the
    // save is still correct in the page cache, so it must not fail the call.
    // Unix only — std cannot open a directory as a File on Windows, and the
    // temp-file `sync_all()` above is the load-bearing half regardless.
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(dir) = std::fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// #3609 — the machine tree `path` is the config of, when it is the
/// machine-global one: what [`save_with_base`] repairs before it writes.
#[cfg(windows)]
fn machine_tree_of(path: &std::path::Path) -> Option<crate::machine_tree::MachineTree> {
    #[cfg(test)]
    if let Some(tree) = STAND_IN.with(|tree| tree.borrow().clone()) {
        return path.starts_with(tree.folder()).then_some(tree);
    }
    let tree = crate::machine_tree::MachineTree::here();
    path.starts_with(tree.folder()).then_some(tree)
}

/// FR-145 P3a — what a write at `path` goes through: at the machine-global
/// location on Windows, the folder `path` is in, held by its own handle at the
/// end of a walk from the tree's `%ProgramData%`
/// (`machine_tree::HeldPath::machine_owned`). No link on the way; a folder
/// that is not there is made sealed; the parent and the machine folder must
/// each be owned by an administrator of this computer. A refusal is an `Err`
/// that names the folder and why, with nothing changed. `None` anywhere else,
/// and with `ROOMLERD_MACHINE_TREE_HELD=0` (one WARN), where the write goes by
/// path.
#[cfg(windows)]
fn hold_for_a_save(path: &std::path::Path) -> Result<Option<crate::machine_tree::HeldPath>> {
    let Some(tree) = machine_tree_of(path) else {
        return Ok(None);
    };
    if !crate::machine_tree::held_switch_on("config") {
        return Ok(None);
    }
    let folder = path
        .parent()
        .with_context(|| format!("{} has no folder", path.display()))?;
    crate::machine_tree::HeldPath::machine_owned(
        tree.program_data(),
        folder,
        crate::machine_tree::Seal::Private,
    )
    .map(Some)
    .with_context(|| {
        format!(
            "{} is not written, and nothing on its way is changed",
            path.display()
        )
    })
}

/// `path`'s own name, for a write below the folder that holds it.
#[cfg(windows)]
fn name_of(path: &std::path::Path) -> Result<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .with_context(|| format!("{} has no file name", path.display()))
}

/// FR-145 P3a — the writes of [`save_with_base`] at the machine-global
/// location, through `held`, the machine folder's handle, under the names a
/// save by path uses. `serialised` goes into `config.toml.tmp.<pid>`, a new
/// file made below that handle with SYSTEM and Administrators alone and
/// flushed; a save that cannot write it stops here. Then the outgoing config
/// is kept as `.prev` ([`rotate_prev_held`]), and the temp file is renamed
/// onto the config's name relative to the handle. A restore takes the name
/// only where no entry has it, and leaves one there as it is.
#[cfg(windows)]
fn place_held(
    held: &crate::machine_tree::HeldPath,
    path: &PathBuf,
    serialised: &str,
    fresh: bool,
    restore: bool,
) -> Result<()> {
    let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
    let name = name_of(path)?;
    let temp = held
        .write_temp(
            &name_of(&tmp)?,
            serialised.as_bytes(),
            crate::machine_tree::Seal::Private,
        )
        .with_context(|| format!("writing config temp file {}", tmp.display()))?;
    if !fresh
        && !restore
        && try_load(path).is_ok()
        && let Err(e) = rotate_prev_held(held, path)
    {
        tracing::warn!(
            path = %path.display(), error = %format!("{e:#}"),
            "config: the outgoing config was not kept as .prev"
        );
    }
    if restore {
        return temp.place(&name, false).with_context(|| {
            format!("putting the restored config in place at {}", path.display())
        });
    }
    temp.place(&name, true)
        .with_context(|| format!("renaming config into place at {}", path.display()))
}

/// FR-145 P3a — [`rotate_prev`] through `held`: the outgoing config's bytes,
/// read only from a config that passes the machine tree's check
/// ([`outgoing_bytes`]), written to `config.toml.prev.tmp.<pid>`, a new file
/// made below the handle with SYSTEM and Administrators alone, and renamed
/// onto `.prev` relative to it.
#[cfg(windows)]
fn rotate_prev_held(held: &crate::machine_tree::HeldPath, path: &std::path::Path) -> Result<()> {
    let prev = prev_path(path);
    let Some(bytes) = outgoing_bytes(path, true)? else {
        return Ok(());
    };
    let tmp = prev.with_extension(format!("prev.tmp.{}", std::process::id()));
    held.write_file_through(
        &name_of(&tmp)?,
        &name_of(&prev)?,
        &bytes,
        crate::machine_tree::Seal::Private,
        true,
    )
    .with_context(|| format!("placing {}", prev.display()))
}

#[cfg(all(windows, test))]
thread_local! {
    /// Tests only: the tree this thread's test stands in for the computer's
    /// own machine tree, which [`machine_tree_of`] then never answers.
    static STAND_IN: std::cell::RefCell<Option<crate::machine_tree::MachineTree>> =
        const { std::cell::RefCell::new(None) };
    /// Tests only: what runs once on this thread, after [`load`] has read the
    /// copy it recovers from and before it writes anything: a stand-in for a
    /// writer at that moment ([`after_the_copy_is_read`]).
    static AFTER_THE_COPY_IS_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Tests only: run `f` once on this thread, between [`load`]'s read of the copy
/// it recovers from and its first write.
#[cfg(all(windows, test))]
fn after_the_copy_is_read(f: impl FnOnce() + 'static) {
    AFTER_THE_COPY_IS_READ.with(|it| *it.borrow_mut() = Some(Box::new(f)));
}

/// What the `roomlerd org` verbs that change the config load before they
/// write it back: [`load`], except at the machine-global location on Windows,
/// where they load only the config file they judged as the machine's, read
/// through the same open file ([`machine_load_as_found`]). With no config
/// there, they load the copy a start would restore it from, and put it back in
/// the config's place ([`machine_copy_loaded`]).
pub fn load_as_found(path: &PathBuf) -> Result<AgentConfig> {
    load_judged(path, true)
}

/// [`load_as_found`] for `roomlerd org ls`, which writes nothing:
/// [`load_without_writing`] wherever [`load_as_found`] is [`load`], and the
/// copy is not put back.
pub fn load_as_found_without_writing(path: &PathBuf) -> Result<AgentConfig> {
    load_judged(path, false)
}

/// What [`read_machine_config`] found of the machine config under a tree.
#[cfg(windows)]
#[derive(Debug)]
pub enum MachineConfig {
    /// Nothing is there. A copy beside it is not read.
    Absent,
    /// This process may not open it to read. The reason names it.
    Denied(String),
    /// It did not open for another reason, which names it.
    Failed(String),
    /// It was not the machine's as found, or it is not a plain file of the
    /// machine folder. The reason says which.
    NotTheMachines(String),
    /// The machine's as found, as the open that was judged holds it: the
    /// config, or why it does not load.
    TheMachines(std::result::Result<Box<AgentConfig>, String>),
}

/// The machine config under `tree`, for a reader that runs on no config and
/// writes none: the desktop companion. One open of it
/// (`machine_tree::open_config`) is both what the as-found rule judges
/// (`machine_tree::may_load`, with `switches`) and what is read, as in
/// [`machine_load_as_found`]. Nothing is repaired, no copy is read, and
/// nothing is written: a config that does not load is
/// [`MachineConfig::TheMachines`] with the reason.
#[cfg(windows)]
pub fn read_machine_config(
    tree: &crate::machine_tree::MachineTree,
    switches: crate::machine_tree::Switches,
) -> MachineConfig {
    use crate::machine_tree::ConfigOpen;
    let path = tree.config();
    let config = match crate::machine_tree::open_config(tree, &path) {
        ConfigOpen::Absent => return MachineConfig::Absent,
        ConfigOpen::Denied(why) => return MachineConfig::Denied(one_line(&why)),
        ConfigOpen::Failed(why) => return MachineConfig::Failed(one_line(&why)),
        ConfigOpen::NotAFile(why) => return MachineConfig::NotTheMachines(one_line(&why)),
        ConfigOpen::File(config) => config,
    };
    if let Err(why) = crate::machine_tree::may_load(tree, &config, switches) {
        return MachineConfig::NotTheMachines(one_line(&why));
    }
    let read = match config.read_bytes(u64::MAX) {
        Ok(Some(bytes)) => String::from_utf8(bytes)
            .map_err(|e| format!("reading config at {}: {e}", path.display())),
        Ok(None) => Err(format!("{} is too large", path.display())),
        Err(why) => Err(why),
    };
    MachineConfig::TheMachines(read.and_then(|raw| {
        let cfg = parse_raw(&raw, &path.display().to_string()).map_err(|e| format!("{e:#}"))?;
        note_unknown_keys_in(&path, &raw);
        Ok(Box::new(cfg))
    }))
}

/// What `roomlerd re-enroll` loads: [`load_as_found`]'s config, except that
/// with no config at the machine-global location on Windows it loads nothing
/// (`None`), not even the copy.
pub fn load_existing_as_found(path: &PathBuf) -> Result<Option<AgentConfig>> {
    #[cfg(windows)]
    if let Some(tree) = machine_tree_of(path) {
        return machine_load_as_found(path, &tree, crate::machine_tree::Switches::from_env(), true);
    }
    load(path).map(Some)
}

/// [`load_as_found`] (`writes`) or [`load_as_found_without_writing`].
fn load_judged(path: &PathBuf, writes: bool) -> Result<AgentConfig> {
    #[cfg(windows)]
    if let Some(tree) = machine_tree_of(path) {
        let switches = crate::machine_tree::Switches::from_env();
        return match machine_load_as_found(path, &tree, switches, writes)? {
            Some(cfg) => Ok(cfg),
            None => machine_copy_loaded(path, writes),
        };
    }
    if writes {
        load(path)
    } else {
        load_without_writing(path)
    }
}

/// #3666 — [`load_judged`] at the machine-global location on Windows: the
/// config at `path`, opened once (`machine_tree::open_config`), judged as the
/// machine's as found through that open file (`machine_tree::may_load`), and
/// read through it, so what is loaded is the file that was judged. `None` when
/// no config is there. A config that was not the machine's as found is
/// refused; with `ROOMLERD_MACHINE_TREE_CHECK=0` that is logged, and it is
/// loaded. A link, a folder, a file this process may not read, and one that
/// does not open for another reason are refused, whatever the switch says. A
/// file that opens and does not load is recovered from its last good copy, as
/// [`load`] (`writes`) or [`load_without_writing`] recover one.
#[cfg(windows)]
fn machine_load_as_found(
    path: &PathBuf,
    tree: &crate::machine_tree::MachineTree,
    switches: crate::machine_tree::Switches,
    writes: bool,
) -> Result<Option<AgentConfig>> {
    use crate::machine_tree::ConfigOpen;
    let config = match crate::machine_tree::open_config(tree, path) {
        ConfigOpen::Absent => None,
        ConfigOpen::Denied(why) => anyhow::bail!(
            "the machine config at {} is not loaded, and nothing was sent: this process may \
             not read it ({}). Run this from an elevated prompt",
            path.display(),
            one_line(&why)
        ),
        ConfigOpen::Failed(why) => anyhow::bail!(
            "the machine config at {} is not loaded, and nothing was sent: it could not be \
             opened ({}). Run this again",
            path.display(),
            one_line(&why)
        ),
        ConfigOpen::NotAFile(why) => return Err(not_the_machines(path, &why)),
        ConfigOpen::File(config) => {
            crate::machine_tree::may_load(tree, &config, switches)
                .map_err(|why| not_the_machines(path, &why))?;
            Some(config)
        }
    };
    #[cfg(any(test, feature = "test-fixtures"))]
    crate::machine_tree::test_support::run_between();
    let Some(config) = config else {
        return Ok(None);
    };
    let read = match config.read_bytes(u64::MAX) {
        Ok(Some(bytes)) => String::from_utf8(bytes)
            .map_err(|e| anyhow::anyhow!("reading config at {}: {e}", path.display())),
        Ok(None) => Err(anyhow::anyhow!("{} is too large", path.display())),
        Err(why) => Err(anyhow::anyhow!("{why}")),
    };
    // Closed before a recovery writes in the config's place.
    drop(config);
    let err = match read {
        Ok(raw) => match parse_raw(&raw, &path.display().to_string()) {
            Ok(cfg) => {
                note_unknown_keys_in(path, &raw);
                return Ok(Some(cfg));
            }
            Err(e) => e,
        },
        Err(e) => e,
    };
    if writes {
        load_from_the_copy(path, err).map(Some)
    } else {
        read_from_the_copy(path, err).map(Some)
    }
}

/// #3666 — the refusal of the machine config at `path`, which was not the
/// machine's as found, or is not a plain file of the machine folder: `why`.
#[cfg(windows)]
fn not_the_machines(path: &std::path::Path, why: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "the machine config at {} is not loaded, and nothing was sent: {why}. \
         Whoever could do that may have chosen what it holds, the server an \
         enrollment goes to included. Run Setup, or `roomlerd enroll \
         --machine-global` from an elevated prompt, to write a fresh one",
        path.display()
    )
}

/// #4176 — [`load_judged`] at the machine-global location when no config was
/// there at the open: the copy a start would restore it from
/// ([`load_machine_copy`]), with its run marks cleared, and never a file read
/// by the config's name. With `writes`, the copy is put back in the config's
/// place, only where no file is ([`Base::Checked`]); when it cannot be, nothing
/// is loaded. Without, nothing is written, and the next save puts the file
/// back.
#[cfg(windows)]
fn machine_copy_loaded(path: &PathBuf, writes: bool) -> Result<AgentConfig> {
    let prev = prev_path(path);
    let copy = match machine_config_tree(path) {
        Some(tree) => load_machine_copy(&tree),
        None => Err(not_there(&prev)),
    };
    let (mut cfg, text) = match copy {
        Ok(copy) => copy,
        Err(prev_err) => {
            tracing::error!(
                path = %path.display(),
                prev = %prev.display(),
                prev_error = %format!("{prev_err:#}"),
                "config missing and no usable previous copy — the host must be enrolled (again)"
            );
            return Err(not_there(path));
        }
    };
    // #4157 — the copy's run marks say nothing of how its run ended.
    clear_run_marks(&mut cfg);
    if !writes {
        tracing::warn!(
            path = %path.display(),
            read_from = %prev.display(),
            "config missing: read from the previous good copy, and nothing written; the next \
             save puts the file back"
        );
        return Ok(cfg);
    }
    save_with_base(path, Base::Checked(&text), &cfg, Kept::Keep).map_err(|e| {
        anyhow::anyhow!(
            "the machine config at {} was not there, and its copy {} was not put back in its \
             place: {e:#}. Run this again",
            path.display(),
            prev.display()
        )
    })?;
    tracing::error!(
        path = %path.display(),
        recovered_from = %prev.display(),
        "config missing — RESTORED from the previous good copy; the live file was not there"
    );
    note_unknown_keys_in(path, &text);
    Ok(cfg)
}

/// #3609 — what an elevated save of the machine config (Setup's machine write,
/// `roomlerd enroll --machine-global`) runs right before it [`save`]s at
/// `path`: the machine folder is made if it is not there yet, as the save
/// would make it, and it and its parent, `%ProgramData%\roomler`, are taken for
/// Administrators (`machine_tree::adopt_machine_parent`, `::adopt_machine_folder`),
/// so that the save's own repair seals the folder and the check takes the
/// parent. A person's daemon may have made both to stage a received file before
/// the service ever ran. Never the daemon's: its saves and repairs take nothing
/// over. `Ok(true)` when either was taken; `Ok(false)` at any other path, when
/// there was nothing to take, or with `ROOMLERD_MACHINE_TREE_REPAIR=0`.
///
/// FR-145 P3b — the parent is taken first, and the machine folder is made
/// after it, by handle (`make_machine_folder`), never in a parent another
/// account owns. With `ROOMLERD_MACHINE_TREE_HELD=0`, the order before P3b:
/// the machine folder made by path first (`create_dir_all`), and nothing
/// taken when that fails.
///
/// FR-145 P3b-3 — a take from an account that is not an administrator of this
/// computer is a transition of trust: the entry's own DACL keeps only the
/// allows for SYSTEM and Administrators, each with full control
/// ([`crate::machine_tree::taken_dacl`]), so the account that made it keeps no
/// entry of its own there.
#[cfg(windows)]
pub fn take_machine_folder(path: &std::path::Path) -> std::result::Result<bool, String> {
    let Some((tree, closed)) = machine_tree_for_a_take(path)? else {
        return Ok(false);
    };
    if !crate::machine_tree::Switches::from_env().repair {
        return Ok(false);
    }
    let held = crate::machine_tree::held_switch_on("config");
    if !held {
        std::fs::create_dir_all(tree.folder())
            .map_err(|e| format!("creating {}: {e}", tree.folder().display()))?;
    }
    // FR-145 P3b — the parent is taken first, so the machine folder is never
    // made in a parent another account owns.
    let parent =
        crate::machine_tree::adopt_machine_parent_under(&tree, &closed).map_err(|e| e.to_string());
    let made = if held {
        make_machine_folder(&tree)
    } else {
        Ok(())
    };
    let folder =
        made.and_then(|()| crate::machine_tree::adopt_machine_folder_under(&tree, &closed));
    match (parent, folder) {
        (Ok(parent), Ok(folder)) => Ok(parent || folder),
        (Err(e), Ok(_)) | (Ok(_), Err(e)) => Err(e),
        (Err(parent), Err(folder)) => Err(format!("{parent}; {folder}")),
    }
}

/// FR-145 P3b — [`take_machine_folder`]'s make: the machine folder made, if it
/// is not there, below its parent held by a walk from the tree's
/// `%ProgramData%` (`machine_tree::HeldPath::machine_owned`): never through a
/// link, never in a parent owned by an account that is not an administrator,
/// and made sealed. One that is there is opened as it is, for the take that
/// follows. A link, an entry that is not a folder, or one that ends elsewhere
/// makes nothing and answers `Err`, in words that say what was found there:
/// the save's own hold refuses each of them too. With
/// `ROOMLERD_MACHINE_TREE_HELD=0` the take makes the folder by path instead.
#[cfg(windows)]
fn make_machine_folder(tree: &crate::machine_tree::MachineTree) -> std::result::Result<(), String> {
    use crate::machine_tree::{HeldPath, Seal, Why};
    let folder = tree.folder();
    let not_made = |e: &dyn std::fmt::Display| format!("creating {}: {e}", folder.display());
    let Some(name) = folder.file_name().and_then(|name| name.to_str()) else {
        return Err(not_made(&"it has no name"));
    };
    match HeldPath::machine_owned(tree.program_data(), tree.parent(), Seal::Private)
        .and_then(|parent| parent.open_or_make_dir(name, Seal::Private))
    {
        Ok(_) => Ok(()),
        Err(r) if matches!(r.why, Why::Link | Why::NotFolder | Why::Elsewhere { .. }) => {
            Err(format!("{r}: no machine folder is made or taken there"))
        }
        Err(r) => Err(not_made(&r)),
    }
}

/// FR-145 P3b — [`seal_machine_parent`]'s make: `parent`,
/// `%ProgramData%\roomler`, made if it is not there, below the folder above it
/// opened as itself (`machine_tree::HeldPath::base`): never through a link,
/// and made sealed. One that is there is opened as it is, for the seal that
/// follows. A link, or a folder above it reached through one, makes nothing and
/// answers `Ok`: the seal refuses it in its own words. With
/// `ROOMLERD_MACHINE_TREE_HELD=0`, `create_dir_all`, as before.
#[cfg(windows)]
fn make_machine_parent(parent: &std::path::Path) -> std::result::Result<(), String> {
    use crate::machine_tree::{HeldPath, Seal, Why};
    let not_made = |e: &dyn std::fmt::Display| format!("create {}: {e}", parent.display());
    if !crate::machine_tree::held_switch_on("config") {
        return std::fs::create_dir_all(parent).map_err(|e| not_made(&e));
    }
    let (Some(above), Some(name)) = (
        parent.parent(),
        parent.file_name().and_then(|name| name.to_str()),
    ) else {
        return Err(not_made(&"it has no folder above it"));
    };
    match HeldPath::base(above).and_then(|above| above.open_or_make_dir(name, Seal::Private)) {
        Ok(_) => Ok(()),
        Err(r) if matches!(r.why, Why::Link | Why::Elsewhere { .. }) => Ok(()),
        Err(r) => Err(not_made(&r)),
    }
}

/// #3609 — the parent alone, `%ProgramData%\roomler`, for the machine config at
/// `path` (`machine_tree::adopt_machine_parent`): what Setup's machine write runs
/// before it seals the parent ([`seal_machine_parent`]): a person's daemon may
/// have made it. An `Err` for a parent that is
/// not a plain folder. `Ok(false)` at any other path, when there was nothing to
/// take, or with `ROOMLERD_MACHINE_TREE_REPAIR=0`.
///
/// FR-145 P3b-3 — a take that wrote the parent's owner but not its DACL,
/// whoever owned the parent, where the parent as the take leaves it is
/// refused, or cannot be read (`machine_tree::NotTaken::OwnerOnly`), is
/// [`Untaken::Stopped`] ([`untaken_before_the_token`]): the machine tree's
/// check at a start would refuse it, as an account other than SYSTEM or
/// Administrators may still rename or replace what it holds, or the look
/// before the token would be refused its open of it. Nothing before the
/// token takes an inherited entry away (no seal follows a take that failed).
/// Any other failure of the take is [`Untaken::Failed`].
#[cfg(windows)]
pub fn take_machine_parent(path: &std::path::Path) -> std::result::Result<bool, Untaken> {
    let Some((tree, closed)) = machine_tree_for_a_take(path).map_err(Untaken::Stopped)? else {
        return Ok(false);
    };
    if !crate::machine_tree::Switches::from_env().repair {
        return Ok(false);
    }
    crate::machine_tree::adopt_machine_parent_under(&tree, &closed)
        .map_err(|e| untaken_before_the_token(e, tree.parent()))
}

/// FR-145 P3b-3 — Setup's answer for a take before the token of the entry at
/// `at`, the parent or the machine folder, that did not finish. Where its
/// DACL write failed after its owner write and the entry as left is refused
/// (`machine_tree::NotTaken::OwnerOnly`), [`Untaken::Stopped`], in words that
/// say what refuses it, that the install stops, and what to do: reset its
/// permissions, which derives what it inherits for Administrators, then run
/// Setup again. Otherwise [`Untaken::Failed`], a warning.
#[cfg(windows)]
fn untaken_before_the_token(e: crate::machine_tree::NotTaken, at: &std::path::Path) -> Untaken {
    use crate::machine_tree::NotTaken;
    match e {
        NotTaken::OwnerOnly(why) => Untaken::Stopped(format!(
            "{why}, so the install stops. From an elevated prompt, reset its permissions ({}), \
             then run Setup again.",
            stop_command(RESET_COMMAND, at)
        )),
        NotTaken::Other(why) => Untaken::Failed(why),
    }
}

/// rc.52, #4488 — Setup's seal of `%ProgramData%\roomler`, the folder two
/// levels above the machine config at `path`, after the take
/// ([`take_machine_parent`]): made if it is not there yet, then sealed through
/// one handle to it, the one that judged it a plain folder
/// (`machine_tree::seal_machine_parent`). It runs whatever
/// `ROOMLERD_MACHINE_TREE_REPAIR` says, as the seal always has. Never the
/// daemon's. FR-145 P3b — made by handle, never through a link
/// (`make_machine_parent`).
#[cfg(windows)]
pub fn seal_machine_parent(path: &std::path::Path) -> std::result::Result<(), Untaken> {
    let parent = path.parent().and_then(|p| p.parent()).ok_or_else(|| {
        Untaken::Failed(format!(
            "machine-global config path {} has no grandparent dir to harden",
            path.display()
        ))
    })?;
    make_machine_parent(parent).map_err(Untaken::Failed)?;
    let closed = match machine_tree_for_a_save(path, false).map_err(Untaken::Stopped)? {
        Some((tree, closed)) if tree.parent() == parent => closed,
        _ => crate::machine_tree::Closed::nothing(),
    };
    crate::machine_tree::seal_machine_parent_under(parent, &closed).map_err(Untaken::Failed)
}

/// FR-145 P3b-3 — Setup's take of the machine folder for the machine config at
/// `path` before the enroll spends the token, once it has taken and sealed the
/// parent ([`take_machine_parent`], [`seal_machine_parent`]): an existing
/// machine folder that an account other than an administrator of this
/// computer owns is taken for Administrators, in a hold of its own, as the
/// take after the enroll would take it ([`take_machine_folder`]), so that
/// account holds no right in it while the enroll runs. It makes nothing: a
/// machine folder that is not there stays so until the save after the enroll
/// makes it, sealed. One that an administrator's own account owns is left to
/// the take after the enroll. `Ok(false)` at any other path, when there was
/// nothing to take, or with `ROOMLERD_MACHINE_TREE_REPAIR=0`; the look that
/// follows ([`check_machine_folder_before_the_token`]) stops at a machine
/// folder such an account still owns.
///
/// A take that wrote the folder's owner but not its DACL, where the folder as
/// the take leaves it is refused, or cannot be read
/// (`machine_tree::NotTaken::OwnerOnly`), is [`Untaken::Stopped`]
/// ([`untaken_before_the_token`]): the machine tree's check at a start would
/// refuse it, as an account other than SYSTEM or Administrators may still
/// change it, or the look before the token would be refused its open of it.
/// The save after the enroll would seal it, but that is after the token.
/// Any other failure of the take is [`Untaken::Failed`]: where the write
/// changed nothing, its words say that the machine config's save seals it.
#[cfg(windows)]
pub fn take_existing_machine_folder(path: &std::path::Path) -> std::result::Result<bool, Untaken> {
    let Some((tree, closed)) = machine_tree_for_a_take(path).map_err(Untaken::Stopped)? else {
        return Ok(false);
    };
    if !crate::machine_tree::Switches::from_env().repair {
        return Ok(false);
    }
    crate::machine_tree::adopt_foreign_machine_folder_under(&tree, &closed)
        .map_err(|e| untaken_before_the_token(e, tree.folder()))
}

/// FR-145 P3b — what Setup finds at the parent and the machine folder for the
/// machine config at `path`, once it has taken and sealed the parent
/// ([`take_machine_parent`], [`seal_machine_parent`]) and taken an existing
/// machine folder another account owns ([`take_existing_machine_folder`]),
/// and before the enroll spends the token. It makes nothing: each is held
/// where it is there, by the walk that makes nothing
/// (`machine_tree::HeldPath::machine_owned_if_there`), and the write after the
/// enroll makes or takes the machine folder, as before.
///
/// FR-145 P3b-3 — Setup spends the enrollment token only on a machine tree its
/// save will accept. At the parent or at the machine folder, a link, an entry
/// that is not a folder, or one that ends elsewhere is [`Untaken::Stopped`], in
/// words that say what was found there; so is a folder that an account other
/// than an administrator still owns, its take having failed or been turned off
/// (`ROOMLERD_MACHINE_TREE_REPAIR=0`), in words that say it was not taken for
/// Administrators, and that the install stops; and so, in the same words, is one this
/// process may still not open (`ERROR_ACCESS_DENIED`), whose take could not
/// open it either. The save after the enroll would refuse each
/// of them. An absent machine folder is no stop: the save makes it, sealed. Any
/// other refusal is [`Untaken::Failed`]. Setup runs it whatever its takes and
/// its seal answered. Any change made to the tree after it looked still costs
/// the token: the save's own hold, its repair or the service's check then
/// refuses what changed or seals it, and nothing is written through it. At any
/// other path, and with `ROOMLERD_MACHINE_TREE_HELD=0`, nothing.
///
/// FR-145 P3b-3 — the same at `%ProgramData%` itself, where the save's walk
/// starts (`HeldPath::base`): a link, an entry that is not a folder, or one
/// that ends elsewhere there is [`Untaken::Stopped`], judged as that walk
/// judges it, in words of its own: what was found there, and that the
/// machine-global install does not write through it. They name no command,
/// since nothing Setup would advise may change `%ProgramData%`. Setup's read
/// stops there first, as its probe holds the machine folder from the same
/// base; this arm stops a base that changed after the read. Any other refusal
/// there is [`Untaken::Failed`].
#[cfg(windows)]
pub fn check_machine_folder_before_the_token(
    path: &std::path::Path,
) -> std::result::Result<(), Untaken> {
    use crate::machine_tree::{HeldPath, Why};
    const ERROR_ACCESS_DENIED: i32 = 5;
    let Some(tree) = machine_tree_of(path) else {
        return Ok(());
    };
    if !crate::machine_tree::held_switch_on("config") {
        return Ok(());
    }
    match HeldPath::machine_owned_if_there(tree.program_data(), tree.folder()) {
        Ok(_) => Ok(()),
        Err(r)
            if r.at == tree.program_data()
                && matches!(r.why, Why::Link | Why::NotFolder | Why::Elsewhere { .. }) =>
        {
            Err(Untaken::Stopped(format!(
                "{r}: the machine-global install does not write through it, so the install \
                 stops."
            )))
        }
        Err(r) if r.at != tree.parent() && r.at != tree.folder() => {
            Err(Untaken::Failed(r.to_string()))
        }
        Err(r) if matches!(r.why, Why::Foreign { .. }) => {
            Err(Untaken::Stopped(not_taken_for_administrators(&r)))
        }
        Err(r) if matches!(r.why, Why::Link | Why::NotFolder | Why::Elsewhere { .. }) => {
            let above = r.at.parent().unwrap_or(tree.program_data());
            Err(Untaken::Stopped(format!(
                "{r}: the machine config is never written there, so the install stops. From an \
                 elevated prompt, move it out of {}, then run Setup again.",
                above.display()
            )))
        }
        // FR-145 P3b-3 — one this process may still not open once its take
        // had its turn: the take could not open it either (the right to
        // restore files and directories could not be had), or
        // `ROOMLERD_MACHINE_TREE_REPAIR=0` turned it off. The save after the
        // enroll could not write there.
        Err(r) if matches!(&r.why, Why::Io(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED)) => {
            Err(Untaken::Stopped(not_taken_for_administrators(&r)))
        }
        Err(r) => Err(Untaken::Failed(r.to_string())),
    }
}

/// FR-145 P3b-3 — what Setup says where a folder of the machine tree that an
/// account other than an administrator owns (`r`, `Why::Foreign`), or that
/// this process may not open, is still so once its take had its turn: what
/// was found, why it was not taken for Administrators (naming the variable
/// that turned the take off, when one did), and that the install stops. The
/// save after the enroll would refuse it. The words name no command: where
/// the take could not run, an elevated prompt's command can do no more than
/// the take did, or is refused there.
#[cfg(windows)]
fn not_taken_for_administrators(r: &crate::machine_tree::held::Refusal) -> String {
    let why = match crate::machine_tree::repair_switch_turned_off_by() {
        Some(by) => format!("{by} turns off its take for Administrators"),
        None => "it could not be taken for Administrators".to_string(),
    };
    format!("{r}, and {why}: the machine config is never written there, so the install stops.")
}

/// FR-145 P3b-3 — every command a stop's words name, each with `{}` for the
/// entry it acts on ([`stop_command`]): the words print each as it stands
/// in its constant, and an elevated test runs each, as printed, against a
/// junction and a directory symbolic link at that path
/// (`every_command_a_stop_names_acts_on_the_entry_itself`). Each acts on the
/// entry itself, never where a link there leads.
#[cfg(all(windows, test))]
const STOP_COMMANDS: &[&str] = &[RESET_COMMAND];

/// An elevated prompt's reset of the entry's permissions to what it inherits,
/// on the entry itself (`/L`), never where a link at that path leads.
#[cfg(windows)]
const RESET_COMMAND: &str = "icacls \"{}\" /reset /L";

/// `command`, one of [`STOP_COMMANDS`], for the entry at `at`, as a stop's
/// words print it.
#[cfg(windows)]
fn stop_command(command: &str, at: &std::path::Path) -> String {
    command.replace("{}", &at.display().to_string())
}

/// #3609 — keep the outgoing config at `path` as its `.prev`, through a new
/// file: the bytes go into a temp file this save made (never into a `.prev` or
/// a temp file that was there, which would keep their owner and DACL), which
/// then takes the `.prev` name. At the machine location (`machine`) the bytes
/// are read only from a config that passes the machine tree's check, through
/// the handle it was checked on, and the new file gets its own owner and DACL
/// before it takes the name.
fn rotate_prev(path: &std::path::Path, machine: bool) -> Result<()> {
    use std::io::Write as _;
    let prev = prev_path(path);
    let Some(bytes) = outgoing_bytes(path, machine)? else {
        return Ok(());
    };
    let tmp = prev.with_extension(format!("prev.tmp.{}", std::process::id()));
    let written = (|| -> Result<()> {
        let mut f = crate::machine_tree::create_fresh(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(&bytes)
            .and_then(|()| f.sync_all())
            .with_context(|| format!("writing {}", tmp.display()))?;
        #[cfg(windows)]
        if machine {
            crate::machine_tree::seal_new_file(&f)
                .with_context(|| format!("setting the owner and DACL of {}", tmp.display()))?;
        }
        Ok(())
    })();
    let placed = written.and_then(|()| {
        std::fs::rename(&tmp, &prev).with_context(|| format!("placing {}", prev.display()))
    });
    if placed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    placed
}

/// The outgoing config's bytes for [`rotate_prev`]; `None` when it is gone.
fn outgoing_bytes(path: &std::path::Path, machine: bool) -> Result<Option<Vec<u8>>> {
    #[cfg(windows)]
    if machine {
        return crate::machine_tree::read_checked(path, 1 << 20).map_err(|why| {
            anyhow::anyhow!("{why}; it is not kept as {}", prev_path(path).display())
        });
    }
    #[cfg(not(windows))]
    let _ = machine;
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// #3609 — the `.prev` copy [`load`] recovers from. At the machine-global
/// location on Windows it is taken only while it passes the machine tree's
/// check ([`load_private_prev`]). It is not part of the chain the service
/// checks before it runs the config, so an old copy another account made never
/// stops a device: the next save replaces it with a new file ([`rotate_prev`]).
/// #4176 — the copy of a machine config that is not there is read through the
/// checks the config would pass instead ([`load_copy`]).
fn load_prev(path: &std::path::Path, prev: &PathBuf) -> Result<AgentConfig> {
    #[cfg(windows)]
    if machine_tree_of(path).is_some() {
        return load_private_prev(prev);
    }
    #[cfg(not(windows))]
    let _ = path;
    try_load(prev)
}

/// #3609 — a machine-global `.prev`, only while it is a plain file owned by
/// SYSTEM or Administrators that no other account may change, checked through
/// its handle (`machine_tree::read_checked`): what [`load`] and an elevated
/// writer's merge base ([`read_merge_base`]) recover from a config that is
/// there and does not load. #4176 — the bytes parsed are the bytes checked,
/// read through that handle, never read again by name.
#[cfg(windows)]
fn load_private_prev(prev: &std::path::Path) -> Result<AgentConfig> {
    match crate::machine_tree::read_checked(prev, 1 << 20) {
        Ok(Some(bytes)) => parse_bytes(bytes, prev),
        Ok(None) => Err(not_there(prev)),
        Err(why) => anyhow::bail!("{why}"),
    }
}

/// #4176 — the copy [`load`] runs on in place of the config at `path`, whose
/// read failed with `err`. The machine config that is not there is restored
/// only from a copy that passes the checks the config itself would, and holds
/// an enrollment ([`load_machine_copy`]), with the text those checks judged,
/// which the restore writes from; every other config recovers from its copy
/// as before ([`load_prev`]), with no text.
fn load_copy(
    path: &std::path::Path,
    prev: &PathBuf,
    err: &anyhow::Error,
) -> Result<(AgentConfig, Option<String>)> {
    #[cfg(windows)]
    if not_found(err)
        && let Some(tree) = machine_config_tree(path)
    {
        return load_machine_copy(&tree).map(|(cfg, text)| (cfg, Some(text)));
    }
    #[cfg(not(windows))]
    let _ = err;
    load_prev(path, prev).map(|cfg| (cfg, None))
}

/// #4176 — the machine tree `path` is the config of, when it is the machine
/// config itself ([`machine_tree_of`] answers for any path in its folder).
#[cfg(windows)]
fn machine_config_tree(path: &std::path::Path) -> Option<crate::machine_tree::MachineTree> {
    machine_tree_of(path).filter(|tree| tree.config() == path)
}

/// #4176 — what [`load`] restores the machine config that is not there from:
/// its copy, read through the checks the config would pass
/// (`machine_tree::read_machine_copy`: the chain as found, and its check) and
/// parsed from the bytes that were checked, only when it holds an enrollment.
/// A copy with none holds nothing the machine could run as SYSTEM, so it is
/// not written into the machine's place, where the service would then run it.
/// The service host and the SYSTEM worker's start ask the same question first
/// ([`machine_previous_copy`]), and restore only an `Enrolled`. The config
/// comes with the text it was parsed from, and what its parse read as TLS is
/// said here, once.
#[cfg(windows)]
fn load_machine_copy(tree: &crate::machine_tree::MachineTree) -> Result<(AgentConfig, String)> {
    let copy = machine_copy_config(tree)?;
    if !copy.cfg.has_primary_enrollment() {
        anyhow::bail!(
            "{} holds no enrollment, so the missing machine config is not restored from it",
            tree.prev().display()
        );
    }
    say_promoted(&tree.prev().display().to_string(), &copy.promoted);
    Ok((copy.cfg, copy.text))
}

/// #4176 — a machine config's copy, as [`machine_copy_config`] read it.
#[cfg(windows)]
struct MachineCopy {
    cfg: AgentConfig,
    /// The bytes the check judged, as text: what a restore writes from.
    text: String,
    /// What the parse read as TLS ([`parse_quietly`]), not yet said.
    promoted: Vec<(String, String)>,
}

/// #4176 — the copy of the machine config under `tree`, read through
/// `machine_tree::read_machine_copy` and parsed from those bytes without a
/// line ([`parse_quietly`]): a host that waits asks at every tick. No copy is
/// an error [`not_found`] answers yes for.
#[cfg(windows)]
fn machine_copy_config(tree: &crate::machine_tree::MachineTree) -> Result<MachineCopy> {
    let copy = tree.prev();
    let bytes = match crate::machine_tree::read_machine_copy(tree) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Err(not_there(&copy)),
        Err(why) => anyhow::bail!("{why}"),
    };
    let text = String::from_utf8(bytes)
        .map_err(|e| anyhow::anyhow!("reading config at {}: {e}", copy.display()))?;
    let (cfg, promoted) = parse_quietly(&text, &copy.display().to_string())?;
    Ok(MachineCopy {
        cfg,
        text,
        promoted,
    })
}

/// #4176 — a config was written at the machine `path` after its restore read
/// the copy, so the restore did not put its file in place
/// ([`move_where_none_is`]): the config that was written is loaded instead,
/// once it passes what the SYSTEM worker's ladder asks of a machine config
/// (`machine_tree::private_machine_config`).
#[cfg(windows)]
fn load_written_since(path: &PathBuf) -> Result<AgentConfig> {
    tracing::warn!(
        path = %path.display(),
        "config: a machine config was written while its copy was being restored; the restore \
         is dropped, and the config that was written is loaded"
    );
    if let Some(tree) = machine_config_tree(path)
        && let Err(crate::machine_tree::Refusal::NotPrivate(why)) =
            crate::machine_tree::private_machine_config(
                &tree,
                crate::machine_tree::Switches::from_env(),
            )
    {
        anyhow::bail!(
            "the machine config at {} is not loaded: {why}",
            path.display()
        );
    }
    let cfg = try_load(path)?;
    note_unknown_keys(path);
    Ok(cfg)
}

/// #4176 — a restore's last step: `tmp` takes the config's name at `path` only
/// where no file has it (`MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`).
/// A config written after the copy was read is never replaced: the move fails,
/// and the temp file is removed.
#[cfg(windows)]
fn move_where_none_is(tmp: &std::path::Path, path: &std::path::Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
    let wide =
        |p: &std::path::Path| -> Vec<u16> { p.as_os_str().encode_wide().chain(Some(0)).collect() };
    let (from, to) = (wide(tmp), wide(path));
    // SAFETY: two NUL-terminated paths that live across the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
        let e = std::io::Error::last_os_error();
        let _ = std::fs::remove_file(tmp);
        return Err(anyhow::Error::new(e).context(format!(
            "putting the restored config in place at {}",
            path.display()
        )));
    }
    Ok(())
}

/// A config's bytes, read through a checked handle, parsed by [`try_load`]'s
/// rules with `path` naming them.
#[cfg(windows)]
fn parse_bytes(bytes: Vec<u8>, path: &std::path::Path) -> Result<AgentConfig> {
    let raw = String::from_utf8(bytes)
        .map_err(|e| anyhow::anyhow!("reading config at {}: {e}", path.display()))?;
    parse_raw(&raw, &path.display().to_string())
}

/// The error a read of `path` that found nothing gives: [`not_found`] answers
/// yes for it, as for [`try_load`]'s own.
#[cfg(windows)]
fn not_there(path: &std::path::Path) -> anyhow::Error {
    anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound))
        .context(format!("reading config at {}", path.display()))
}

/// #4157 — what [`load`] restores the copy without: the marks a run leaves on
/// the config ([`mark_run_starting`], `last_run_boot`), which [`previous_run`]
/// reads. The crash count and the rest of the copy stay as they are.
fn clear_run_marks(cfg: &mut AgentConfig) {
    cfg.last_run_unhealthy = false;
    cfg.last_run_boot = None;
}

/// #4157 — the last good copy of a config that is not there, as [`load`] would
/// read it to restore it ([`previous_copy`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviousCopy {
    /// It loads, and holds a primary enrollment.
    Enrolled,
    /// It loads, and holds no primary enrollment
    /// ([`AgentConfig::has_primary_enrollment`]).
    NoEnrollment,
    /// There is none.
    Missing,
    /// It is there, and does not load or may not be read. At the
    /// machine-global location on Windows, also one that fails the machine
    /// tree's check: #4176, the checks the config itself would pass
    /// ([`machine_previous_copy`]).
    Broken,
}

/// #4157 — what a start whose config at `path` is missing can run on: its last
/// good copy ([`prev_path`]), read through the same check as [`load`]'s
/// restore. It reads the copy and writes nothing. #4176 — for the machine
/// config on Windows, [`machine_previous_copy`].
pub fn previous_copy(path: &std::path::Path) -> PreviousCopy {
    #[cfg(windows)]
    if let Some(tree) = machine_config_tree(path) {
        return machine_previous_copy(&tree);
    }
    what_copy(load_prev(path, &prev_path(path)))
}

fn what_copy(copy: Result<AgentConfig>) -> PreviousCopy {
    match copy {
        Ok(cfg) if cfg.has_primary_enrollment() => PreviousCopy::Enrolled,
        Ok(_) => PreviousCopy::NoEnrollment,
        Err(e) if not_found(&e) => PreviousCopy::Missing,
        Err(_) => PreviousCopy::Broken,
    }
}

/// #4379 — [`load`] without its restore: the config at `path` as it is, or the
/// error its read or parse ends with (a missing file's holds an I/O "not
/// found"). Its last good copy ([`prev_path`]) is neither read nor written,
/// and no file is written. For a start that must not run on that copy:
/// `roomlerd`'s enrolled worker under FR-43's macOS supervisor, whose copy on a
/// Mac converted to one row can hold an enrollment that moved to the root
/// daemon.
pub fn load_without_restore(path: &PathBuf) -> Result<AgentConfig> {
    let cfg = try_load(path)?;
    note_unknown_keys(path);
    Ok(cfg)
}

/// FR-155 P3b — [`load`] that writes nothing: the config at `path`, else its
/// last good copy ([`prev_path`]), read and checked as [`load`] reads it,
/// with that copy's run marks cleared, and nothing put back. For a read of a
/// file this process may not write now (root's daemon on a Mac while another
/// run holds the one-row lock) or need not write (a read): the next writer,
/// which holds the right to write, restores the file.
pub fn load_without_writing(path: &PathBuf) -> Result<AgentConfig> {
    let err = match try_load(path) {
        Ok(cfg) => {
            note_unknown_keys(path);
            return Ok(cfg);
        }
        Err(e) => e,
    };
    read_from_the_copy(path, err)
}

/// [`load_without_writing`]'s recovery of the config at `path`, whose read or
/// parse failed with `err`: its last good copy, and nothing written.
fn read_from_the_copy(path: &std::path::Path, err: anyhow::Error) -> Result<AgentConfig> {
    let prev = prev_path(path);
    match load_copy(path, &prev, &err) {
        Ok((mut cfg, _)) => {
            tracing::warn!(
                path = %path.display(),
                read_from = %prev.display(),
                error = %format!("{err:#}"),
                "config unreadable or missing: read from the previous good copy, and nothing \
                 written; the next save puts the file back"
            );
            // #4157 — the copy's run marks say nothing of how its run ended.
            clear_run_marks(&mut cfg);
            Ok(cfg)
        }
        Err(_) => Err(err),
    }
}

/// #4176 — what the machine config under `tree`, which is not there, can be
/// restored from: its copy, read through the checks the config itself would
/// pass (`machine_tree::read_machine_copy`). A copy that fails one is
/// `Broken`, whatever it holds. The one question the service host
/// (`roomlerd`'s `win_service::supervisor::config_opens_in`, after the machine
/// config and the SYSTEM profile's) and the SYSTEM worker's start
/// ([`previous_copy`]) ask, so they cannot disagree; [`load`] restores only
/// what it calls `Enrolled`. It reads the copy and writes nothing. Why a copy
/// is not restored is logged once per reason, and nothing its parse finds is
/// said: not once per tick of a host that waits.
#[cfg(windows)]
pub fn machine_previous_copy(tree: &crate::machine_tree::MachineTree) -> PreviousCopy {
    let copy = machine_copy_config(tree).map(|copy| copy.cfg);
    note_machine_copy(tree, &copy);
    what_copy(copy)
}

#[cfg(windows)]
fn note_machine_copy(tree: &crate::machine_tree::MachineTree, copy: &Result<AgentConfig>) {
    static LAST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
    let why = match copy {
        Ok(cfg) if cfg.has_primary_enrollment() => None,
        Ok(_) => Some("it holds no enrollment".to_string()),
        Err(e) if not_found(e) => None,
        // A parse error says where it stopped and nothing of the file
        // ([`parse_failure`]).
        Err(e) => Some(format!("{e:#}")),
    };
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if why != *last {
        if let Some(why) = &why {
            tracing::warn!(
                config = %tree.config().display(),
                copy = %tree.prev().display(),
                reason = %why,
                "config: the machine config is missing, and its copy is not restored: it does not \
                 pass the checks the config would, or holds no enrollment; the device runs as one \
                 with no machine enrollment"
            );
        }
        *last = why;
    }
}

/// #4453 — what an elevated save recovers a machine config that does not load
/// from ([`machine_merge_base`]): the `.prev` beside it, taken or refused as a
/// start takes or refuses it. It is taken only when what it inherits was the
/// machine's as found (`machine_tree::copy_inherits_as_found`, the rule a start
/// applies to a copy beside its config), and then through
/// [`load_private_prev`], as before. One that was not is said in one line, and
/// nothing is recovered from it: the writer writes a fresh config, as for any
/// `.prev` it does not take.
#[cfg(windows)]
fn copy_beside_the_config(
    tree: &crate::machine_tree::MachineTree,
) -> impl FnOnce(&PathBuf) -> Result<AgentConfig> {
    use crate::machine_tree::Refusal;
    let config = tree.config();
    let refused = match crate::machine_tree::copy_inherits_as_found(tree) {
        Ok(()) | Err(Refusal::Absent) => None,
        Err(Refusal::NotPrivate(why)) => Some(why),
    };
    move |prev: &PathBuf| match refused {
        None => load_private_prev(prev),
        Some(why) => {
            tracing::warn!(
                config = %config.display(),
                reason = %why,
                "config: the machine config does not load, and the copy beside it is not taken, \
                 as a start does not take it: what it inherits was not the machine's as found"
            );
            anyhow::bail!("{why}")
        }
    }
}

/// #4453 — [`machine_tree_of`] for an elevated save at `path` ([`save_with_base`],
/// [`seal_machine_parent`]; a save that takes: [`machine_tree_for_a_take`]),
/// which also keeps aside what the machine folder holds that was not the
/// machine's as found (`machine_tree::keep_aside_what_was_not_the_machines`):
/// the copy, the key files, and the config at `path` when the save keeps
/// nothing of it (`fresh`). As every change the machine tree makes, it is off with
/// `ROOMLERD_MACHINE_TREE_REPAIR=0`. `Err` names the file and what to do when
/// something cannot be kept aside.
///
/// It answers the tree with what the save holds for the writes that follow
/// (`machine_tree::Closed`), which the caller keeps until they are done.
#[cfg(windows)]
fn machine_tree_for_a_save(
    path: &std::path::Path,
    fresh: bool,
) -> std::result::Result<
    Option<(
        crate::machine_tree::MachineTree,
        crate::machine_tree::Closed,
    )>,
    String,
> {
    use crate::machine_tree::Outgoing;
    let Some(tree) = machine_tree_of(path) else {
        return Ok(None);
    };
    let outgoing = if fresh && path.parent() == Some(tree.folder()) {
        Outgoing::Fresh(path)
    } else {
        Outgoing::Kept
    };
    let closed = crate::machine_tree::close_and_keep_aside(
        &tree,
        outgoing,
        crate::machine_tree::Switches::from_env(),
    )?;
    Ok(Some((tree, closed)))
}

/// FR-145 P3b-3 — [`machine_tree_for_a_save`] for a save that takes the parent
/// or the machine folder ([`take_machine_parent`],
/// [`take_existing_machine_folder`], [`take_machine_folder`]): its close opens
/// the two as the take opens them
/// (`machine_tree::close_and_keep_aside_for_a_take`), so that one whose DACL
/// keeps Administrators out is closed, and what it holds judged as found,
/// before the take gives it to Administrators.
#[cfg(windows)]
fn machine_tree_for_a_take(
    path: &std::path::Path,
) -> std::result::Result<
    Option<(
        crate::machine_tree::MachineTree,
        crate::machine_tree::Closed,
    )>,
    String,
> {
    let Some(tree) = machine_tree_of(path) else {
        return Ok(None);
    };
    let closed = crate::machine_tree::close_and_keep_aside_for_a_take(
        &tree,
        crate::machine_tree::Outgoing::Kept,
        crate::machine_tree::Switches::from_env(),
    )?;
    Ok(Some((tree, closed)))
}

/// Why an elevated writer's take or seal of the machine folder's parent
/// ([`take_machine_parent`], [`seal_machine_parent`]), its take of an existing
/// machine folder ([`take_existing_machine_folder`]), or its look at the
/// parent and the machine folder ([`check_machine_folder_before_the_token`]),
/// did not finish.
#[cfg(windows)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Untaken {
    /// What the machine folder holds could not be kept aside, a folder could
    /// not be closed while the save judges what it holds, or a link, an entry
    /// that is not a folder, one that ends elsewhere, or a folder an account
    /// other than an administrator still owns stands at the parent or at the
    /// machine folder (the text names it and why), or one of the first
    /// three at `%ProgramData%` itself (the text says what was found there),
    /// or the take of the parent or of the machine folder wrote its owner but
    /// not its DACL and the entry as left is refused (the text says what to
    /// do): the writer stops before it spends anything.
    Stopped(String),
    /// Anything else, for this reason: the writer says it and goes on.
    Failed(String),
}

#[cfg(windows)]
impl std::fmt::Display for Untaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stopped(why) | Self::Failed(why) => f.write_str(why),
        }
    }
}

fn derive_ws_url(http_url: &str) -> String {
    let base = http_url.trim_end_matches('/');
    let ws = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!("{ws}/ws")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FR-93 P1 — the ONE fallback map, which the daemon and both smoke
    /// commands publish: every kind of bridged value reaches it, an unset key
    /// publishes nothing, and the derived stable port fills in only while the
    /// operator left it unset.
    #[test]
    fn env_fallbacks_carry_every_bridged_kind() {
        let mut cfg = test_fixture();
        cfg.drm_capture = Some(true);
        cfg.uinput = Some(false);
        cfg.overlay_pathmon = Some("shadow".into());
        cfg.encoder_cells_deny = Some("h264/nvenc".into());
        cfg.fps_deny = Some("hevc_qsv:120".into());
        cfg.zero_copy = Some(true);
        cfg.zero_copy_deny = Some("hevc_qsv:gpu".into());
        cfg.nvenc_split = Some("off".into());
        cfg.qsv_rate_mode = Some("qvbr".into());
        cfg.rc_carrier_rank = Some("prio".into());
        cfg.path_model = Some("on".into());
        cfg.inflight_budget = Some("shadow".into());
        cfg.video_deadline = Some("shadow".into());
        // FR-130 — default ON, so the direction worth bridging is the off.
        cfg.color_description = Some(false);
        let m = env_fallbacks(&cfg);
        let get = |k: &str| m.get(k).map(String::as_str);
        assert_eq!(get("FPS_DENY"), Some("hevc_qsv:120"));
        assert_eq!(get("ZERO_COPY"), Some("1"));
        assert_eq!(get("COLOR_DESCRIPTION"), Some("0"));
        assert_eq!(get("ZERO_COPY_DENY"), Some("hevc_qsv:gpu"));
        assert_eq!(get("NVENC_SPLIT"), Some("off"));
        assert_eq!(get("QSV_RATE_MODE"), Some("qvbr"));
        assert_eq!(get("RC_CARRIER_RANK"), Some("prio"));
        assert_eq!(get("PATH_MODEL"), Some("on"));
        assert_eq!(get("INFLIGHT_BUDGET"), Some("shadow"));
        assert_eq!(get("VIDEO_DEADLINE"), Some("shadow"));
        assert_eq!(get("DRM_CAPTURE"), Some("1"));
        assert_eq!(
            get("UINPUT"),
            Some("0"),
            "an explicit false is published, as 0"
        );
        assert_eq!(get("OVERLAY_PATHMON"), Some("shadow"));
        assert_eq!(get("ENCODER_CELLS_DENY"), Some("h264/nvenc"));
        assert_eq!(
            get("PORTAL_CAPTURE"),
            None,
            "an unset key publishes nothing"
        );
        let derived = derived_default_direct_port(&cfg.machine_id).to_string();
        assert_eq!(get("OVERLAY_DIRECT_PORT"), Some(derived.as_str()));

        cfg.overlay_direct_port = Some(41641);
        assert_eq!(
            env_fallbacks(&cfg)
                .get("OVERLAY_DIRECT_PORT")
                .map(String::as_str),
            Some("41641"),
            "the operator's port, not the derived one"
        );
    }

    /// FR-97 P2d-2b — the display-match policy reaches the map only when it is
    /// not the default, so a supervised Mac's root forwards an owner's choice
    /// and never imposes `auto` on its worker.
    #[test]
    fn display_match_rides_the_map_only_when_chosen() {
        let mut cfg = test_fixture();
        assert_eq!(
            env_fallbacks(&cfg).get("DISPLAY_MATCH"),
            None,
            "auto, the default"
        );
        cfg.display_match = DisplayMatchPolicy::Never;
        assert_eq!(
            env_fallbacks(&cfg).get("DISPLAY_MATCH").map(String::as_str),
            Some("never")
        );
        cfg.display_match = DisplayMatchPolicy::Always;
        assert_eq!(
            env_fallbacks(&cfg).get("DISPLAY_MATCH").map(String::as_str),
            Some("always")
        );
    }

    /// FR-97 P2c — Remote Apps reach the map only when switched off, as `0`:
    /// a supervised Mac's root forwards an off to its worker, and an on (the
    /// default) imposes nothing on the person's own config.
    #[test]
    fn remote_apps_ride_the_map_only_when_switched_off() {
        let mut cfg = test_fixture();
        assert!(cfg.virtual_desktop_apps.enabled, "on, the default");
        assert_eq!(env_fallbacks(&cfg).get("APPS"), None);
        cfg.virtual_desktop_apps.enabled = false;
        assert_eq!(
            env_fallbacks(&cfg).get("APPS").map(String::as_str),
            Some("0")
        );
    }

    /// FR-97 P2d-2b — `never` beats `auto` beats `always`, whichever side holds
    /// it, and a word this build does not know reads as `never`.
    #[test]
    fn the_stricter_display_match_policy_wins() {
        use DisplayMatchPolicy::{Always, Auto, Never};
        for (a, b, want) in [
            (Always, Auto, Auto),
            (Auto, Always, Auto),
            (Auto, Never, Never),
            (Never, Always, Never),
            (Always, Always, Always),
        ] {
            assert_eq!(a.strictest(b), want, "{a:?} with {b:?}");
        }
        for p in [Always, Auto, Never] {
            assert_eq!(DisplayMatchPolicy::from_word(p.as_str()), p);
        }
        assert_eq!(DisplayMatchPolicy::from_word("sometimes"), Never);
        assert_eq!(DisplayMatchPolicy::from_word(" auto "), Auto);
    }

    /// Smallest document `try_load` accepts — enough to exercise save/load.
    fn minimal_toml() -> String {
        r#"
server_url = "https://roomler.ai"
agent_token = "tok"
agent_id = "aid"
tenant_id = "tid"
machine_id = "mid"
machine_name = "devbox"
"#
        .to_string()
    }

    /// FR-147 — `parse_text` is `try_load` without the file: the same config
    /// from the same text, the same TLS rule, a key this build does not know
    /// still ignored, and nothing read or written beside it.
    #[test]
    fn parse_text_reads_what_try_load_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let text = format!(
            "{}\nnot_a_key_of_this_build = 1\n",
            minimal_toml().replace("https://roomler.ai", "http://roomler.example")
        );
        std::fs::write(&path, &text).unwrap();
        let from_file = try_load(&path).expect("try_load");
        let from_text = parse_text(&text, "the person's config").expect("parse_text");
        assert_eq!(
            toml::to_string(&from_text).unwrap(),
            toml::to_string(&from_file).unwrap()
        );
        assert!(
            from_text.server_url.starts_with("https://roomler.example"),
            "{}",
            from_text.server_url
        );
        let entries = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(entries, 1, "parse_text left nothing beside the file");
    }

    /// Its errors name `origin`, never a path, and keep `try_load`'s words:
    /// the NUL signature, and a parse error by line with no quoted text.
    #[test]
    fn parse_text_names_its_origin_in_its_errors() {
        let nul = format!(
            "{:#}",
            parse_text("\0\0\0\0", "uid 501's config").unwrap_err()
        );
        assert!(nul.contains("uid 501's config is 4 bytes of NUL"), "{nul}");
        let broken = "server_url = \"https://roomler.ai\"\nagent_token = \"secret-value\n";
        let said = format!("{:#}", parse_text(broken, "uid 501's config").unwrap_err());
        assert!(
            said.starts_with("parsing config at uid 501's config: TOML parse error at line"),
            "{said}"
        );
        assert!(!said.contains("secret-value"), "{said}");
    }

    /// Locks the devbox incident (2026-08-12): an unclean shutdown left
    /// config.toml the right LENGTH and entirely NUL, and the worker exit-1'd
    /// every 60 s for hours because a bricked config had no recovery path.
    /// Two properties: the corruption is named rather than reported as a
    /// line-1 TOML syntax error, and the `.prev` rotation heals the host.
    #[test]
    fn all_nul_config_is_named_and_recovered_from_the_previous_copy() {
        let dir = std::env::temp_dir().join(format!("rmlcfg-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");

        // A good save, then a second one — the first rotates into `.prev`.
        let cfg: AgentConfig = toml::from_str(&minimal_toml()).expect("minimal config parses");
        save(&path, &cfg).expect("first save");
        save(&path, &cfg).expect("second save populates .prev");
        assert!(prev_path(&path).exists(), ".prev rotation must exist");

        // Reproduce the corruption exactly: same length, all NUL.
        let len = std::fs::metadata(&path).unwrap().len() as usize;
        std::fs::write(&path, vec![0u8; len]).unwrap();

        // Named, not "expected an equals, found an identifier at line 1".
        let msg = format!("{:#}", try_load(&path).unwrap_err());
        assert!(
            msg.contains("NUL") && msg.contains("unclean shutdown"),
            "corruption must be named, got: {msg}"
        );

        // And the host heals instead of crash-looping.
        let healed = load(&path).expect("must recover from .prev");
        assert_eq!(healed.machine_name, "devbox");
        assert_eq!(healed.agent_token, "tok");
        // The recovered copy is reinstated, so the next boot is clean.
        assert_eq!(
            try_load(&path).expect("live file reinstated").machine_id,
            "mid"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A corrupt live file must never be allowed to destroy the good rotation.
    #[test]
    fn rotation_refuses_to_overwrite_prev_with_a_corrupt_live_file() {
        let dir = std::env::temp_dir().join(format!("rmlcfg2-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");

        let cfg: AgentConfig = toml::from_str(&minimal_toml()).expect("parses");
        save(&path, &cfg).unwrap();
        save(&path, &cfg).unwrap();
        let good = std::fs::read_to_string(prev_path(&path)).unwrap();

        std::fs::write(&path, vec![0u8; 64]).unwrap();
        save(&path, &cfg).unwrap(); // save over the corrupt file

        assert_eq!(
            std::fs::read_to_string(prev_path(&path)).unwrap(),
            good,
            ".prev must still hold the last PARSEABLE config"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #3609 — a save writes only files it made itself. A file left under the
    /// save's temp name or the `.prev` name keeps its own owner and DACL
    /// through a write into it, and a rename carries them to the config. So
    /// neither may receive the config: each is replaced by a new file. A hard
    /// link to each pre-made file is the witness, on any filesystem: it still
    /// reads what it held when the save is done.
    #[test]
    fn a_save_never_writes_into_a_file_it_did_not_make() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let cfg: AgentConfig = toml::from_str(&minimal_toml()).expect("parses");
        save(&path, &cfg).expect("a first save, so the next one rotates");
        let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
        let made_before: [(std::path::PathBuf, &str); 2] = [
            (tmp, "made before the save"),
            (prev_path(&path), "an old .prev"),
        ];
        let witnesses = dir.path().join("witnesses");
        std::fs::create_dir(&witnesses).unwrap();
        for (i, (file, text)) in made_before.iter().enumerate() {
            std::fs::write(file, text).unwrap();
            std::fs::hard_link(file, witnesses.join(i.to_string())).expect("a hard link");
        }
        let mut next = cfg.clone();
        next.machine_name = "renamed".into();
        save(&path, &next).expect("the save");
        let written_into: Vec<String> = made_before
            .iter()
            .enumerate()
            .filter(|(i, (_, text))| {
                std::fs::read_to_string(witnesses.join(i.to_string())).unwrap() != *text
            })
            .map(|(_, (file, _))| file.display().to_string())
            .collect();
        assert!(written_into.is_empty(), "written into: {written_into:?}");
        assert_eq!(load(&path).unwrap().machine_name, "renamed");
        assert_eq!(
            try_load(&prev_path(&path))
                .expect(".prev is the config before")
                .machine_name,
            "devbox"
        );
    }

    fn unknown_names(path: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = unknown_keys(&std::fs::read_to_string(path).unwrap())
            .unwrap()
            .iter()
            .map(|s| dotted(s))
            .collect();
        names.sort();
        names
    }

    fn saved_table(path: &std::path::Path) -> toml::Table {
        toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// #2078 / #2972 — what the running build does not model survives its
    /// saves: a top-level key (the field cases were `mutter_input` under 0.4.131
    /// and `hive_worker` under 0.4.177), a whole table, and a key inside a table
    /// this build does know. The change the save was for is made, and a second
    /// save keeps them too: the field defect showed at the NEXT start.
    #[test]
    fn keys_this_build_does_not_know_survive_its_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let raw = format!(
            "a_key_from_a_newer_build = true\n{}\n[forward_acl]\nenabled = true\n\
             rule_from_a_newer_build = \"strict\"\n\n[a_table_from_a_newer_build]\nlimit = 7\n",
            minimal_toml()
        );
        std::fs::write(&path, raw).unwrap();
        let want = [
            "a_key_from_a_newer_build",
            "a_table_from_a_newer_build",
            "forward_acl.rule_from_a_newer_build",
        ];
        assert_eq!(unknown_names(&path), want);

        let mut cfg = load(&path).expect("a file with keys this build does not know still loads");
        cfg.machine_name = "renamed".into();
        save(&path, &cfg).unwrap();
        let table = saved_table(&path);
        assert_eq!(table["a_key_from_a_newer_build"].as_bool(), Some(true));
        assert_eq!(
            table["forward_acl"]["rule_from_a_newer_build"].as_str(),
            Some("strict")
        );
        assert_eq!(
            table["a_table_from_a_newer_build"]["limit"].as_integer(),
            Some(7)
        );
        let back = try_load(&path).unwrap();
        assert_eq!(back.machine_name, "renamed", "the change the save was for");
        assert_eq!(back.agent_token, "tok");

        save(&path, &back).unwrap();
        assert_eq!(unknown_names(&path), want, "and through the next save");
        assert_eq!(try_load(&path).unwrap().machine_name, "renamed");
    }

    /// FR-137 S-B6 / S-B7 — FR-90's 23 real keys, as a 0.4.199 save wrote
    /// them (`hive_accounts` a whole table), survive two saves of a build that
    /// no longer knows them, so a build from a revert finds every one of them
    /// again, `hive_enabled = true` included. And they are no news: the
    /// once-per-start WARN leaves them out, and only them.
    #[test]
    fn fr90s_retired_keys_survive_two_saves_and_are_not_warned_of() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let hive = "hive_enabled = true\nhive_roots = [\"/srv/work\"]\nhive_max_sessions = 2\n\
            hive_harness = \"claude\"\nhive_api_key_helper = \"/usr/local/bin/key\"\n\
            hive_api_workspace_id = \"ws1\"\nhive_update_wait_secs = 600\n\
            hive_core_memory = false\nhive_adopt = true\nhive_allow_passwordless_sudo = false\n\
            hive_replica = false\nhive_archive = false\nhive_store_quota_mib = 512\n\
            vault_enabled = false\nvault_activity_log = false\nhive_net = false\n\
            hive_ssh = false\nhive_egress = true\nhive_worker = false\n\
            knowhow_scan_roots = []\nknowhow_scan_listeners = false\nknowhow_probe_reach = []\n";
        let raw = format!(
            "{hive}{}\n[hive_accounts]\nalice = \"alice\"\n",
            minimal_toml()
        );
        std::fs::write(&path, raw).unwrap();
        let mut want: Vec<String> = RETIRED_KEYS.iter().map(|k| k.to_string()).collect();
        want.sort();
        assert_eq!(unknown_names(&path), want, "all 23, and nothing else");

        let mut cfg = load(&path).expect("a 0.4.199 file still loads");
        cfg.machine_name = "renamed".into();
        save(&path, &cfg).unwrap();
        let back = try_load(&path).unwrap();
        assert_eq!(back.machine_name, "renamed", "the change the save was for");
        save(&path, &back).unwrap();
        assert_eq!(unknown_names(&path), want, "and through the next save");
        let table = saved_table(&path);
        assert_eq!(table["hive_enabled"].as_bool(), Some(true));
        assert_eq!(table["hive_egress"].as_bool(), Some(true));
        assert_eq!(table["hive_store_quota_mib"].as_integer(), Some(512));
        assert_eq!(table["hive_accounts"]["alice"].as_str(), Some("alice"));
        assert_eq!(table["hive_roots"][0].as_str(), Some("/srv/work"));

        for k in RETIRED_KEYS {
            assert!(is_retired_key(k), "{k}");
        }
        assert!(is_retired_key("hive_accounts.alice"), "inside the table");
        assert!(!is_retired_key("a_key_from_a_newer_build"));
        assert!(!is_retired_key("hive"), "a prefix is not a key");
        assert!(
            !is_retired_key("forward_acl.hive_enabled"),
            "nor a key elsewhere"
        );
    }

    /// #2078 — only keys this build IGNORES are carried over. One it knows and
    /// the save cleared stays cleared, though the file being replaced had it.
    #[test]
    fn a_known_key_the_save_cleared_stays_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let raw = format!(
            "zero_copy = true\na_key_from_a_newer_build = 1\n{}",
            minimal_toml()
        );
        std::fs::write(&path, raw).unwrap();
        let mut cfg = load(&path).unwrap();
        assert_eq!(cfg.zero_copy, Some(true));
        cfg.zero_copy = None;
        save(&path, &cfg).unwrap();
        let table = saved_table(&path);
        assert!(
            !table.contains_key("zero_copy"),
            "a cleared key came back: {table:?}"
        );
        assert_eq!(table["a_key_from_a_newer_build"].as_integer(), Some(1));
    }

    /// #2078 — a file with nothing unknown in it is written exactly as before
    /// the fix, byte for byte: the merge runs only when there is something to
    /// keep.
    #[test]
    fn a_file_with_nothing_unknown_is_written_exactly_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = fixture();
        cfg.orgs = vec![org_fixture("acme", "tid-acme")];
        save(&path, &cfg).unwrap();
        save(&path, &cfg).unwrap(); // reads the first save: nothing unknown in it
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            toml::to_string_pretty(&cfg).unwrap()
        );
    }

    /// FR-147 — what [`serialise_over`] makes from the bytes a caller holds is
    /// exactly what [`save`] writes over a file holding them: with nothing
    /// unknown in them, with a key this build does not know, and with one it
    /// cannot keep, which it names.
    #[test]
    fn serialise_over_makes_what_a_save_writes_over_the_same_bytes() {
        let mut cfg = fixture();
        cfg.orgs = vec![org_fixture("acme", "tid-acme")];
        let plain = toml::to_string_pretty(&cfg).unwrap();
        let mut with_gone = cfg.clone();
        with_gone.orgs.push(org_fixture("gone", "tid-gone"));
        let mut table: toml::Table =
            toml::from_str(&toml::to_string_pretty(&with_gone).unwrap()).unwrap();
        table["orgs"].as_array_mut().unwrap()[1]
            .as_table_mut()
            .unwrap()
            .insert("a_key_from_a_newer_build".into(), 1.into());
        let in_a_gone_org = toml::to_string_pretty(&table).unwrap();
        let cases = [
            ("nothing unknown", plain.clone(), false, Vec::<&str>::new()),
            (
                "a key this build does not know",
                format!("a_key_from_a_newer_build = 1\n{plain}"),
                true,
                Vec::new(),
            ),
            (
                "a key in an org this save no longer holds",
                in_a_gone_org,
                false,
                vec!["orgs.1.a_key_from_a_newer_build"],
            ),
        ];
        for (case, outgoing, kept, lost) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            std::fs::write(&path, &outgoing).unwrap();
            let (made, not_kept) = serialise_over(&cfg, &outgoing, &path).unwrap();
            save(&path, &cfg).unwrap();
            assert_eq!(made, std::fs::read_to_string(&path).unwrap(), "{case}");
            assert_eq!(made.contains("a_key_from_a_newer_build"), kept, "{case}");
            assert_eq!(not_kept, lost, "{case}");
        }
    }

    /// #2078 — a key a newer build wrote into an org's entry follows THAT org,
    /// found by its `tenant_id`, through a save that moves it, and is dropped
    /// (with a WARN) once the org is gone. Never by position and never by label:
    /// promoting an org puts the demoted primary at the promoted org's index,
    /// under the promoted org's label, with the array's length unchanged.
    #[test]
    fn an_org_entrys_unknown_key_follows_its_org() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = fixture(); // primary tenant: "tid"
        cfg.orgs = vec![
            org_fixture("zeta", "tid-z"),
            org_fixture("acme", "tid-acme"),
            org_fixture("beta", "tid-beta"),
        ];
        save(&path, &cfg).unwrap();
        // A newer build wrote a key into acme's entry and into beta's.
        let mut table = saved_table(&path);
        for i in [1usize, 2] {
            table
                .get_mut("orgs")
                .and_then(|v| v.as_array_mut())
                .and_then(|orgs| orgs.get_mut(i))
                .and_then(|org| org.as_table_mut())
                .unwrap()
                .insert(
                    "org_key_from_a_newer_build".into(),
                    toml::Value::Integer(i as i64),
                );
        }
        std::fs::write(&path, toml::to_string_pretty(&table).unwrap()).unwrap();
        assert_eq!(
            unknown_names(&path),
            [
                "orgs.1.org_key_from_a_newer_build",
                "orgs.2.org_key_from_a_newer_build"
            ]
        );

        // Removing zeta moves acme and beta down one: each key goes with its org.
        let mut moved = load(&path).unwrap();
        moved.orgs.remove(0);
        save(&path, &moved).unwrap();
        let orgs = saved_table(&path)["orgs"].as_array().unwrap().clone();
        assert_eq!(orgs[0]["tenant_id"].as_str(), Some("tid-acme"));
        assert_eq!(orgs[0]["org_key_from_a_newer_build"].as_integer(), Some(1));
        assert_eq!(orgs[1]["tenant_id"].as_str(), Some("tid-beta"));
        assert_eq!(orgs[1]["org_key_from_a_newer_build"].as_integer(), Some(2));

        // Promoting acme puts the demoted primary at acme's index, under acme's
        // label. acme's key does not pass to it, and beta's stays on beta.
        let mut promoted = load(&path).unwrap();
        promote_org_to_primary(&mut promoted, "acme", None).unwrap();
        save(&path, &promoted).unwrap();
        let orgs = saved_table(&path)["orgs"].as_array().unwrap().clone();
        assert_eq!(orgs.len(), 2);
        assert_eq!(
            orgs[0]["tenant_id"].as_str(),
            Some("tid"),
            "the demoted primary"
        );
        assert_eq!(
            orgs[0]["label"].as_str(),
            Some("acme"),
            "under acme's label"
        );
        assert!(
            orgs[0].get("org_key_from_a_newer_build").is_none(),
            "acme's key went to another org: {orgs:?}"
        );
        assert_eq!(orgs[1]["org_key_from_a_newer_build"].as_integer(), Some(2));
    }

    /// #2078 — a file that carries one unknown key is not re-sorted around it:
    /// the merged text keeps the struct's own order (`preserve_order`).
    #[test]
    fn a_merged_file_keeps_the_structs_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = fixture();
        cfg.orgs = vec![org_fixture("acme", "tid-acme")];
        save(&path, &cfg).unwrap();
        let plain = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("a_key_from_a_newer_build = true\n{plain}")).unwrap();
        save(&path, &cfg).unwrap();
        let merged = std::fs::read_to_string(&path).unwrap();
        let lines = |text: &str| -> Vec<String> {
            text.lines()
                .map(|l| l.split(" = ").next().unwrap_or("").trim().to_string())
                .filter(|k| !k.is_empty() && k != "a_key_from_a_newer_build")
                .collect()
        };
        assert_eq!(lines(&merged), lines(&plain), "{merged}");
        assert!(
            merged.contains("a_key_from_a_newer_build = true"),
            "{merged}"
        );
    }

    /// The merge's own guard. Were the unknown-key scan ever to name a key this
    /// build knows, the read-back check refuses the merge, and `save` writes the
    /// plain struct, rather than bring a cleared value back.
    #[test]
    fn the_merge_refuses_to_change_a_key_this_build_knows() {
        let mut cfg: AgentConfig = toml::from_str(&minimal_toml()).unwrap();
        cfg.zero_copy = None;
        let plain = toml::to_string_pretty(&cfg).unwrap();
        let raw = format!("zero_copy = true\n{}", minimal_toml());
        let wrong = [vec![KeyStep::Key("zero_copy".into())]];
        assert_eq!(
            merge_unknown_keys(&raw, &plain, &wrong).unwrap_err(),
            "the merged text changed a key this build knows"
        );
    }

    /// A declared route for the save tests; `id` is the identity an entry is
    /// found by, and may be empty.
    fn route_fixture(id: &str, local: u16) -> roomler_localapi::RouteDescriptor {
        roomler_localapi::RouteDescriptor {
            id: id.to_string(),
            kind: roomler_localapi::FlowKind::Forward,
            node: "aid".into(),
            local,
            remote: Some("127.0.0.1:80".into()),
            transport: String::new(),
            enabled: true,
            org: None,
        }
    }

    /// Writes `key = value` into entry `i` of the array of tables `array` in
    /// the file at `path`, as a newer build would.
    fn write_entry_key(
        path: &std::path::Path,
        array: &str,
        i: usize,
        key: &str,
        value: toml::Value,
    ) {
        let mut table = saved_table(path);
        table
            .get_mut(array)
            .and_then(|v| v.as_array_mut())
            .and_then(|entries| entries.get_mut(i))
            .and_then(|entry| entry.as_table_mut())
            .unwrap()
            .insert(key.into(), value);
        std::fs::write(path, toml::to_string_pretty(&table).unwrap()).unwrap();
    }

    /// Everything this thread logs while the scope lives, as text, through
    /// the one capture helper (#3403). FR-66 is a defect about SEVERITY, not
    /// about a return value, so nothing weaker than reading the emitted events
    /// can lock it.
    fn captured() -> (Captured, roomler_log_capture::Scope) {
        use tracing_subscriber::layer::SubscriberExt;
        let cap = Captured::default();
        let scope = roomler_log_capture::set_default(
            tracing_subscriber::registry().with(roomler_log_capture::layer(cap.clone())),
        );
        (cap, scope)
    }

    /// #2078 — the identity an entry is found by is THIS build's (an org's
    /// `tenant_id`), never read off the entry on disk. A newer build added an
    /// `id` to the org's entry: read off the entry, that was the identity, no
    /// org this build writes has one, and the entry was found nowhere — so
    /// both `id` and the key beside it were lost at the first save, with a
    /// WARN, in exactly the array the merge exists for.
    #[test]
    fn an_identity_key_this_build_does_not_know_does_not_lose_the_entrys_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = fixture();
        cfg.orgs = vec![org_fixture("acme", "tid-acme")];
        save(&path, &cfg).unwrap();
        write_entry_key(
            &path,
            "orgs",
            0,
            "id",
            toml::Value::String("org-row-id".into()),
        );
        write_entry_key(
            &path,
            "orgs",
            0,
            "org_key_from_a_newer_build",
            toml::Value::Integer(7),
        );
        assert_eq!(
            unknown_names(&path),
            ["orgs.0.id", "orgs.0.org_key_from_a_newer_build"]
        );

        let (cap, _guard) = captured();
        save(&path, &load(&path).unwrap()).unwrap();
        let orgs = saved_table(&path)["orgs"].as_array().unwrap().clone();
        assert_eq!(orgs.len(), 1);
        assert_eq!(orgs[0]["tenant_id"].as_str(), Some("tid-acme"));
        assert_eq!(
            orgs[0].get("id").and_then(toml::Value::as_str),
            Some("org-row-id"),
            "{orgs:?}"
        );
        assert_eq!(
            orgs[0]
                .get("org_key_from_a_newer_build")
                .and_then(toml::Value::as_integer),
            Some(7),
            "{orgs:?}"
        );
        let log = cap.text();
        assert!(!log.contains("NOT kept"), "{log}");
    }

    /// #2078 — a recovery from `.prev` keeps the copy's keys this build does
    /// not know. `load` reinstates the copy over a live file that does not
    /// parse, and the keys to keep are the copy's: read off the live file,
    /// the base every other save reads, there was nothing to parse, so the
    /// recovered host was written without them and nothing said so — at the
    /// one save that follows the event a `.prev` exists for.
    #[test]
    fn a_recovery_from_prev_keeps_the_keys_this_build_does_not_know() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg: AgentConfig = toml::from_str(&minimal_toml()).unwrap();
        std::fs::write(
            &path,
            format!("a_key_from_a_newer_build = true\n{}", minimal_toml()),
        )
        .unwrap();
        // Rotates the hand-written file into .prev, and keeps its key.
        save(&path, &cfg).unwrap();
        assert_eq!(
            unknown_names(&prev_path(&path)),
            ["a_key_from_a_newer_build"]
        );
        assert_eq!(unknown_names(&path), ["a_key_from_a_newer_build"]);

        // An unclean shutdown: the live file is the right length and all NUL.
        let len = std::fs::metadata(&path).unwrap().len() as usize;
        std::fs::write(&path, vec![0u8; len]).unwrap();

        let (cap, _guard) = captured();
        let healed = load(&path).expect("recovers from .prev");
        assert_eq!(healed.agent_token, "tok");
        let table = saved_table(&path);
        assert_eq!(
            table
                .get("a_key_from_a_newer_build")
                .and_then(toml::Value::as_bool),
            Some(true),
            "the reinstated file lost the copy's key: {table:?}"
        );
        assert_eq!(unknown_names(&path), ["a_key_from_a_newer_build"]);
        let log = cap.text();
        assert!(log.contains("RECOVERED"), "{log}");
        assert!(
            log.contains("kept in the file through every save"),
            "a recovered config's unknown keys are named, as every load's are; got: {log}"
        );
        assert!(!log.contains("NOT kept"), "{log}");
    }

    /// #3087 — the two callers of [`read_merge_base`] (the setup wizard's
    /// enrollment and `adopt-enrollment`) recover from `.prev` and then
    /// [`save`] over the live file that does not parse. The save read the keys
    /// to keep off that file, found nothing, and the recovered host lost them
    /// with a WARN, which is the case [`load`]'s own recovery already handled.
    #[test]
    fn a_save_over_a_corrupt_live_file_keeps_the_last_good_copys_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg: AgentConfig = toml::from_str(&minimal_toml()).unwrap();
        std::fs::write(
            &path,
            format!("a_key_from_a_newer_build = true\n{}", minimal_toml()),
        )
        .unwrap();
        save(&path, &cfg).unwrap();
        assert_eq!(
            unknown_names(&prev_path(&path)),
            ["a_key_from_a_newer_build"],
            "the premise: the last good copy holds the key"
        );

        // The live file breaks; what those callers do next.
        std::fs::write(&path, "agent_token = \"broken\n").unwrap();
        let recovered = read_merge_base(&path)
            .into_config()
            .expect("recovered from .prev");
        let (cap, _guard) = captured();
        save(&path, &recovered).unwrap();
        assert_eq!(
            unknown_names(&path),
            ["a_key_from_a_newer_build"],
            "the recovered file lost the copy's key: {}",
            cap.text()
        );
        assert!(!cap.text().contains("NOT kept"), "{}", cap.text());

        // …and it survives the next save, whose rotation the copy goes through.
        save(&path, &recovered).unwrap();
        assert_eq!(unknown_names(&path), ["a_key_from_a_newer_build"]);
        assert_eq!(
            unknown_names(&prev_path(&path)),
            ["a_key_from_a_newer_build"]
        );

        // With no copy that parses there is nothing to keep, and it says so.
        std::fs::write(&path, "agent_token = \"broken\n").unwrap();
        std::fs::write(prev_path(&path), "agent_token = \"broken too\n").unwrap();
        save(&path, &recovered).unwrap();
        assert!(unknown_names(&path).is_empty());
        assert!(cap.text().contains("NOT kept"), "{}", cap.text());
        assert_eq!(
            std::fs::read_to_string(prev_path(&path)).unwrap(),
            "agent_token = \"broken too\n",
            "a save never rotates a file that does not parse into .prev"
        );
    }

    /// Shaped like an agent token, and not one. Built at run time, because the
    /// secret scanner reads a literal of this shape as a live credential.
    fn token_shaped() -> String {
        let segment = |word: &str| format!("eyJ{}", word.repeat(3));
        [
            segment("notreal"),
            segment("alsofake"),
            "nosignature".repeat(2),
        ]
        .join(".")
    }

    /// Every way a hand edit leaves a value on a line the parser stops at: the
    /// syntax errors, whose `Display` quotes the line, and the schema errors,
    /// whose message can quote the value itself.
    fn lines_that_do_not_parse() -> Vec<(&'static str, String)> {
        let t = token_shaped();
        vec![
            ("an unterminated string", format!("agent_token = \"{t}")),
            ("a lost opening quote", format!("agent_token = {t}\"")),
            ("no quotes at all", format!("agent_token = {t}")),
            ("a value with no key", t.clone()),
            (
                "a string where a bool belongs",
                format!("agent_token = \"tok\"\noverlay_enabled = \"{t}\""),
            ),
            ("an array of it", format!("agent_token = [\"{t}\"]")),
            (
                "the key twice",
                format!("agent_token = \"{t}\"\nagent_token = \"{t}\""),
            ),
        ]
    }

    fn with_token_line(line: &str) -> String {
        let raw = minimal_toml();
        assert!(raw.contains("agent_token = \"tok\""), "the premise");
        raw.replace("agent_token = \"tok\"", line)
    }

    fn assert_no_value(shape: &str, what: &str, text: &str) {
        let token = token_shaped();
        for part in token.split('.') {
            assert!(
                !text.contains(part),
                "{shape}: {what} carries a value from the file: {text}"
            );
        }
    }

    /// #3086 — a config that does not parse puts nothing of the file in any error
    /// or log. A `toml` error quotes the line it stopped at, so a typo on
    /// `agent_token` printed the token: in the daemon's log, which uploads to the
    /// server, on the wizard's page and in the terminal. Every reader goes
    /// through [`try_load`], so nothing built on its error can carry a value.
    #[test]
    fn a_config_that_does_not_parse_puts_no_value_in_any_error_or_log() {
        for (shape, line) in lines_that_do_not_parse() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let raw = with_token_line(&line);
            std::fs::write(&path, &raw).unwrap();
            let (cap, _guard) = captured();

            let err = try_load(&path).expect_err(shape);
            assert_no_value(shape, "Display", &format!("{err}"));
            assert_no_value(shape, "the chain", &format!("{err:#}"));
            assert_no_value(shape, "Debug", &format!("{err:?}"));
            for cause in err.chain() {
                assert_no_value(shape, "a cause", &cause.to_string());
            }

            // What the wizard and `adopt-enrollment` show the person.
            match read_merge_base(&path) {
                MergeBase::Unreadable { reason, recovered } => {
                    assert!(recovered.is_none(), "{shape}: no .prev yet");
                    assert_no_value(shape, "the reason", &reason);
                    let kept = Ok(unreadable_copy_path(&path));
                    let told = describe_unreadable(&path, &reason, false, &kept);
                    assert_no_value(shape, "what the person is told", &told);
                }
                other => panic!("{shape}: {other:?}"),
            }

            // The probe's DEBUG line, and both of `load`'s: the live file's error
            // alone, then with the same line in the copy it falls back to.
            assert!(read_if_present(&path).is_none(), "{shape}");
            let err = load(&path).expect_err(shape);
            assert_no_value(shape, "load's error", &format!("{err:?}"));
            std::fs::write(prev_path(&path), &raw).unwrap();
            let err = load(&path).expect_err(shape);
            assert_no_value(shape, "load's error", &format!("{err:?}"));

            let log = cap.text();
            assert!(
                log.contains("config unreadable") && log.contains("treating as absent"),
                "the premise: the loggers ran: {log}"
            );
            assert_no_value(shape, "the log", &log);
        }
    }

    /// #3086 — what is left is still useful: the error says where, so the person
    /// can open the file and look, and a lost key is named, because otherwise it
    /// reads as a problem somewhere near line 1.
    #[test]
    fn a_parse_error_still_says_where_and_names_a_lost_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        std::fs::write(&path, with_token_line("agent_token = \"unterminated")).unwrap();
        let err = format!("{:#}", try_load(&path).unwrap_err());
        assert!(err.contains(&path.display().to_string()), "{err}");
        assert!(err.contains("line 3"), "{err}");

        // The schema's own word for it, not the file's.
        let raw = minimal_toml().replace("agent_token = \"tok\"\n", "");
        std::fs::write(&path, raw).unwrap();
        let err = format!("{:#}", try_load(&path).unwrap_err());
        assert!(err.contains("missing field `agent_token`"), "{err}");

        // An unreadable file is still read apart from a parse error.
        match read_merge_base(&path) {
            MergeBase::Unreadable { reason, .. } => {
                assert!(reason.contains("parsing config"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// #2078 — a key a newer build wrote into a route's entry follows THAT
    /// route, found by its `id`, through a save that reorders them.
    #[test]
    fn a_route_entrys_unknown_key_follows_its_route() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = fixture();
        cfg.tunnel_routes = vec![route_fixture("r1", 18080), route_fixture("r2", 18081)];
        save(&path, &cfg).unwrap();
        for (i, port) in [(0usize, 18080i64), (1, 18081)] {
            write_entry_key(
                &path,
                "tunnel_routes",
                i,
                "route_key_from_a_newer_build",
                toml::Value::Integer(port),
            );
        }
        assert_eq!(
            unknown_names(&path),
            [
                "tunnel_routes.0.route_key_from_a_newer_build",
                "tunnel_routes.1.route_key_from_a_newer_build"
            ]
        );

        let mut moved = load(&path).unwrap();
        moved.tunnel_routes.reverse();
        save(&path, &moved).unwrap();
        let routes = saved_table(&path)["tunnel_routes"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(routes[0]["id"].as_str(), Some("r2"));
        assert_eq!(
            routes[0]["route_key_from_a_newer_build"].as_integer(),
            Some(18081)
        );
        assert_eq!(routes[1]["id"].as_str(), Some("r1"));
        assert_eq!(
            routes[1]["route_key_from_a_newer_build"].as_integer(),
            Some(18080)
        );
    }

    /// #2078 — a route's `id` can be empty (`#[serde(default)]`), and an empty
    /// id is no identity: two such routes, reordered, each lose their key,
    /// with the WARN naming both, and neither key lands on the other route.
    #[test]
    fn routes_without_an_id_have_no_identity_and_their_keys_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = fixture();
        cfg.tunnel_routes = vec![route_fixture("", 18080), route_fixture("", 18081)];
        save(&path, &cfg).unwrap();
        for (i, port) in [(0usize, 18080i64), (1, 18081)] {
            write_entry_key(
                &path,
                "tunnel_routes",
                i,
                "route_key_from_a_newer_build",
                toml::Value::Integer(port),
            );
        }

        let (cap, _guard) = captured();
        let mut moved = load(&path).unwrap();
        moved.tunnel_routes.reverse();
        save(&path, &moved).unwrap();
        let routes = saved_table(&path)["tunnel_routes"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0]["local"].as_integer(), Some(18081));
        for route in &routes {
            assert!(
                route.get("route_key_from_a_newer_build").is_none(),
                "a key landed on a route it may not belong to: {routes:?}"
            );
        }
        let log = cap.text();
        assert!(log.contains("NOT kept"), "{log}");
        assert!(
            log.contains("tunnel_routes.0.route_key_from_a_newer_build")
                && log.contains("tunnel_routes.1.route_key_from_a_newer_build"),
            "{log}"
        );
    }

    /// #2078 — an empty route `id` is no identity even when exactly one route
    /// has it: a 1:1 pair of empty ids is not a match. Its key is dropped, with
    /// the WARN naming that key alone, while the key on the route beside it,
    /// found by its `id`, is kept.
    #[test]
    fn a_route_with_an_empty_id_has_no_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = fixture();
        cfg.tunnel_routes = vec![route_fixture("", 18080), route_fixture("r1", 18081)];
        save(&path, &cfg).unwrap();
        for (i, port) in [(0usize, 18080i64), (1, 18081)] {
            write_entry_key(
                &path,
                "tunnel_routes",
                i,
                "route_key_from_a_newer_build",
                toml::Value::Integer(port),
            );
        }

        let (cap, _guard) = captured();
        // Same order, same index: the one pairing an empty id could match.
        save(&path, &load(&path).unwrap()).unwrap();
        let routes = saved_table(&path)["tunnel_routes"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(routes[0]["id"].as_str(), Some(""));
        assert!(
            routes[0].get("route_key_from_a_newer_build").is_none(),
            "an empty id matched a route: {routes:?}"
        );
        assert_eq!(
            routes[1]["route_key_from_a_newer_build"].as_integer(),
            Some(18081)
        );
        let log = cap.text();
        let lost = log
            .lines()
            .find(|l| l.contains("NOT kept"))
            .unwrap_or_default();
        assert!(
            lost.contains("tunnel_routes.0.route_key_from_a_newer_build")
                && !lost.contains("tunnel_routes.1."),
            "{log}"
        );
    }

    /// #2078 — every kind of value TOML can hold is kept as written through
    /// two saves: a datetime, a float, an inline table, a mixed array, a
    /// quoted key, a whole `[[array]]` of tables and an empty table. Two
    /// saves, because the field defect showed at the NEXT start.
    #[test]
    fn every_kind_of_value_survives_two_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let raw = format!(
            "when = 2026-10-28T10:00:00Z\nratio = 0.5\nextra = {{ a = 1, b = \"two\" }}\n\
             \"a.quoted.key\" = true\nmixed = [1, \"a\"]\n{}\n\
             [[things_from_a_newer_build]]\nname = \"x\"\n\n\
             [[things_from_a_newer_build]]\nname = \"y\"\n\n\
             [an_empty_table_from_a_newer_build]\n",
            minimal_toml()
        );
        std::fs::write(&path, raw).unwrap();
        let want = [
            "a.quoted.key",
            "an_empty_table_from_a_newer_build",
            "extra",
            "mixed",
            "ratio",
            "things_from_a_newer_build",
            "when",
        ];
        assert_eq!(unknown_names(&path), want);
        let check = |table: toml::Table| {
            assert_eq!(
                table["when"]
                    .as_datetime()
                    .map(ToString::to_string)
                    .as_deref(),
                Some("2026-10-28T10:00:00Z")
            );
            assert_eq!(table["ratio"].as_float(), Some(0.5));
            assert_eq!(table["extra"]["a"].as_integer(), Some(1));
            assert_eq!(table["extra"]["b"].as_str(), Some("two"));
            assert_eq!(table["a.quoted.key"].as_bool(), Some(true));
            assert_eq!(table["mixed"][0].as_integer(), Some(1));
            assert_eq!(table["mixed"][1].as_str(), Some("a"));
            let things = table["things_from_a_newer_build"].as_array().unwrap();
            assert_eq!(things.len(), 2);
            assert_eq!(things[1]["name"].as_str(), Some("y"));
            assert_eq!(
                table["an_empty_table_from_a_newer_build"]
                    .as_table()
                    .map(|t| t.len()),
                Some(0)
            );
        };

        let mut cfg = load(&path).unwrap();
        cfg.machine_name = "renamed".into();
        save(&path, &cfg).unwrap();
        check(saved_table(&path));
        let back = try_load(&path).unwrap();
        assert_eq!(back.machine_name, "renamed", "the change the save was for");
        save(&path, &back).unwrap();
        check(saved_table(&path));
        assert_eq!(unknown_names(&path), want, "and through the next save");
    }

    /// Every array of tables this build writes either names the key its
    /// entries are found by (`entry_identity`) or is listed here as having
    /// none — a key inside an entry of such an array is dropped, with the
    /// WARN, at every save. A new `Vec<SomeTable>` field has to choose.
    #[test]
    fn every_array_of_tables_this_build_writes_names_its_identity() {
        const NO_IDENTITY: [&str; 1] = ["forward_acl.allowlist"];
        let raw = format!(
            "{}\n[[forward_acl.allowlist]]\n\
             host_pattern = {{ kind = \"exact\", value = \"db.intranet\" }}\n\
             port_range = {{ low = 5432, high = 5432 }}\n",
            minimal_toml()
        );
        let mut cfg: AgentConfig = toml::from_str(&raw).expect("a rule parses");
        cfg.orgs = vec![org_fixture("acme", "tid-acme")];
        cfg.tunnel_routes = vec![route_fixture("r1", 18080)];
        let written: toml::Table = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();

        fn arrays_of_tables(prefix: &str, table: &toml::Table, found: &mut Vec<(String, String)>) {
            for (key, value) in table {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                match value {
                    toml::Value::Array(items) if items.iter().any(toml::Value::is_table) => {
                        found.push((path, key.clone()));
                    }
                    toml::Value::Table(inner) => arrays_of_tables(&path, inner, found),
                    _ => {}
                }
            }
        }
        let mut found = Vec::new();
        arrays_of_tables("", &written, &mut found);
        let mut paths: Vec<&str> = found.iter().map(|(p, _)| p.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            ["forward_acl.allowlist", "orgs", "tunnel_routes"],
            "the arrays of tables this build writes changed: give the new one an identity in \
             entry_identity or list it in NO_IDENTITY, and add it here"
        );
        for (path, key) in &found {
            assert!(
                entry_identity(key).is_some() || NO_IDENTITY.contains(&path.as_str()),
                "[[{path}]] names no identity for its entries (entry_identity) and is not \
                 listed as having none"
            );
        }
    }

    #[test]
    fn ws_url_from_https() {
        assert_eq!(
            derive_ws_url("https://roomler.live"),
            "wss://roomler.live/ws"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn machine_global_config_path_under_programdata_roomler() {
        let p = machine_global_config_path();
        let s = p.to_string_lossy().to_lowercase();
        assert!(s.contains("roomler"), "path missing roomler: {s}");
        // S1b: appdirs resolves the NEW `roomler` segment on fresh/migrated
        // RETIRED-NAME-ANCHOR(6): pins the pre-rename fallback. The whole
        // point of the assertion is that BOTH segments are accepted.
        // machines and the legacy `roomler-agent` on pre-migration hosts —
        // both are valid; the old exact-tail assertion failed on any clean
        // Windows box.
        assert!(
            s.ends_with(r"roomler\roomler-agent\config.toml")
                || s.ends_with(r"roomler\roomler\config.toml"),
            "unexpected tail: {s}"
        );
        // Distinct from the perUser default (which is under %APPDATA%).
        assert_ne!(p, default_config_path().unwrap());
    }

    #[test]
    fn ws_url_from_http_localhost() {
        assert_eq!(
            derive_ws_url("http://localhost:3000"),
            "ws://localhost:3000/ws"
        );
    }

    /// Write `toml` as a config file and load it the way every reader does.
    fn load_toml(toml: &str) -> AgentConfig {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, toml).expect("write config");
        load(&path).expect("config loads")
    }

    /// FR-101 AC3, on the load path: a config holding `http://roomler.ai`
    /// signals over `wss://`, while `http://127.0.0.1` stays `ws://`.
    #[test]
    fn a_plaintext_server_url_is_read_as_tls_and_loopback_is_not() {
        let remote = load_toml(&minimal_toml().replace(
            "server_url = \"https://roomler.ai\"",
            "server_url = \"http://roomler.ai\"",
        ));
        assert_eq!(remote.server_url, "https://roomler.ai");
        assert_eq!(remote.ws_url(), "wss://roomler.ai/ws");

        let local = load_toml(&minimal_toml().replace(
            "server_url = \"https://roomler.ai\"",
            "server_url = \"http://127.0.0.1:3000\"",
        ));
        assert_eq!(local.server_url, "http://127.0.0.1:3000");
        assert_eq!(local.ws_url(), "ws://127.0.0.1:3000/ws");
    }

    /// The owner's escape keeps plaintext as written; an explicit `ws_url` and
    /// every `[[orgs]]` entry are read over TLS like the primary.
    #[test]
    fn every_server_url_is_secured_unless_the_owner_kept_plaintext() {
        let toml = minimal_toml().replace(
            "server_url = \"https://roomler.ai\"",
            "server_url = \"http://roomler.ai\"\nws_url = \"ws://roomler.ai/ws\"",
        ) + r#"
[[orgs]]
label = "other"
server_url = "HTTP://other.example"
agent_token = "tok2"
agent_id = "aid2"
tenant_id = "tid2"
"#;
        let cfg = load_toml(&toml);
        assert_eq!(cfg.server_url, "https://roomler.ai");
        assert_eq!(cfg.ws_url(), "wss://roomler.ai/ws");
        assert_eq!(cfg.orgs[0].server_url, "https://other.example");
        assert_eq!(cfg.orgs[0].ws_url(), "wss://other.example/ws");

        let lab = load_toml(&format!("allow_plaintext_server = true\n{toml}"));
        assert_eq!(lab.server_url, "http://roomler.ai");
        assert_eq!(lab.ws_url(), "ws://roomler.ai/ws");
        assert_eq!(lab.orgs[0].server_url, "HTTP://other.example");
    }

    /// The escape is the owner's alone: absent from a file it reads as off,
    /// and off never reaches the file.
    #[test]
    fn the_plaintext_escape_is_off_unless_written() {
        let cfg: AgentConfig = toml::from_str(&minimal_toml()).expect("parses");
        assert!(!cfg.allow_plaintext_server);
        let written = toml::to_string_pretty(&cfg).expect("serialises");
        assert!(!written.contains("allow_plaintext_server"), "{written}");
    }

    #[test]
    fn ws_url_strips_trailing_slash() {
        assert_eq!(
            derive_ws_url("https://roomler.live/"),
            "wss://roomler.live/ws"
        );
    }

    // The fixture body moved to `super::test_fixture` (P3e lever E: it must
    // exist under the `test-fixtures` FEATURE too, and this `#[cfg(test)]`
    // module doesn't). Alias kept so the 29 in-module callers read the same.
    pub(super) fn fixture() -> AgentConfig {
        super::test_fixture()
    }

    /// A minimal valid secondary-org entry for tests.
    pub(super) fn org_fixture(label: &str, tenant: &str) -> OrgEntry {
        OrgEntry {
            label: label.to_string(),
            server_url: "https://example.invalid".into(),
            ws_url: None,
            agent_token: format!("tok-{label}"),
            agent_id: format!("aid-{label}"),
            tenant_id: tenant.to_string(),
            enabled: true,
            overlay_mode: OrgOverlayMode::Off,
            overlay_wg_secret_key: None,
            overlay_wg_key_epoch: 0,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: Vec::new(),
            netstack_socks_port: None,
        }
    }

    #[test]
    fn orgs_toml_round_trip_preserves_entries() {
        let mut cfg = fixture();
        cfg.orgs = vec![
            org_fixture("acme", "tid-acme"),
            OrgEntry {
                enabled: false,
                overlay_mode: OrgOverlayMode::Netstack,
                overlay_wg_secret_key: Some("KEY-B".into()),
                overlay_advertised_routes: vec!["10.9.0.0/24".into()],
                advertise_routes: vec!["192.168.7.0/24".into()],
                ..org_fixture("beta-corp", "tid-beta")
            },
        ];
        let toml_str = toml::to_string_pretty(&cfg).expect("serialise");
        let back: AgentConfig = toml::from_str(&toml_str).expect("parse");
        assert_eq!(back.orgs, cfg.orgs, "orgs must survive a TOML round-trip");
        // The scalar (primary) identity is untouched by the table.
        assert_eq!(back.agent_id, cfg.agent_id);
        assert_eq!(back.tenant_id, cfg.tenant_id);
    }

    /// A stored PEM must survive a save→load→save cycle, including one that
    /// picked up CRLF somewhere along the way.
    ///
    /// ⚠️ **This test passes on unmodified code, and that is its result.** It
    /// was written to reproduce the field defect in roomler-ai#1564 — a corp
    /// laptop whose `ssh_host_key` held the literal text
    /// `-----BEGIN OPENSSH PRIVATE KEY-----\r\r\`, so the PEM's boundary line
    /// was not newline-terminated and every start logged `PEM error in
    /// pre-encapsulation boundary`. The proposed mechanism was that a CRLF in
    /// the value round-trips through `to_string_pretty` into `\r` escape text
    /// and then into a bare CR.
    ///
    /// It does not. `toml` 0.9 round-trips a CRLF-bearing PEM twice with the
    /// boundary line intact and no escape text in the value. So the save/load
    /// path we ship is **not** how that device's key was mangled, and the origin
    /// is still unknown — an older serializer, an editor writing the escapes
    /// directly, or a writer nobody has thought of yet. Do not cite this test as
    /// an explanation of #1564; it is a forward guard on the property, and it
    /// goes red if the serializer or its escaping is ever swapped.
    ///
    /// Kept because it is cheap and the property is real, and because the next
    /// person to chase that origin should not re-run the experiment that already
    /// came back negative.
    #[test]
    fn a_stored_key_survives_a_round_trip_even_with_crlf_in_it() {
        let pem_lf =
            "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAABBBB\n-----END OPENSSH PRIVATE KEY-----\n";
        let pem_crlf = pem_lf.replace('\n', "\r\n");

        for (label, pem) in [("lf", pem_lf.to_string()), ("crlf", pem_crlf)] {
            let mut cfg = fixture();
            cfg.ssh_host_key = Some(pem.clone());

            // Two full cycles: the field defect only appeared on a LATER save,
            // so one round trip is not enough to reproduce the class.
            let mut current = cfg;
            for pass in 1..=2 {
                let text = toml::to_string_pretty(&current).expect("serialise");
                current = toml::from_str(&text).unwrap_or_else(|e| {
                    panic!("{label}: pass {pass} failed to re-parse its own output: {e}")
                });
            }

            let back = current.ssh_host_key.expect("the key must still be there");
            // The property that actually matters: the boundary line is still a
            // whole line. Comparing to the original would be too strict for the
            // crlf case and too weak for what broke — a PEM whose BEGIN runs
            // into the base64 is exactly what `from_openssh` refuses.
            let first = back.lines().next().unwrap_or("");
            assert_eq!(
                first.trim_end_matches('\r'),
                "-----BEGIN OPENSSH PRIVATE KEY-----",
                "{label}: the boundary line did not survive: {first:?}"
            );
            assert!(
                !back.contains("\\r"),
                "{label}: the round trip left literal backslash-r escape text in the value, \
                 which is the exact shape that wedged a device in the field: {back:?}"
            );
        }
    }

    #[test]
    fn config_without_orgs_field_loads_and_serialises_without_it() {
        // Back-compat both ways: a legacy file has no `orgs` (defaults
        // empty), and a single-org config never writes the key (so a
        // rollback binary's parser has nothing to trip on).
        let raw = r#"
            server_url = "https://example.invalid"
            agent_token = "tok"
            agent_id = "aid"
            tenant_id = "tid"
            machine_id = "mid"
            machine_name = "host"
        "#;
        let cfg: AgentConfig = toml::from_str(raw).expect("legacy config must parse");
        assert!(cfg.orgs.is_empty());
        let out = toml::to_string_pretty(&cfg).expect("serialise");
        assert!(
            !out.contains("[[orgs]]"),
            "empty orgs table must not be written: {out}"
        );
    }

    #[test]
    fn for_org_swaps_identity_and_forces_overlay_off() {
        let mut cfg = fixture();
        cfg.overlay_enabled = true;
        cfg.overlay_wg_secret_key = Some("PRIMARY-KEY".into());
        cfg.overlay_exit_node = Some("exit-1".into());
        cfg.tunnel_routes = vec![roomler_localapi::RouteDescriptor {
            id: "r1".into(),
            kind: roomler_localapi::FlowKind::Forward,
            node: "aid".into(),
            local: 18080,
            remote: Some("127.0.0.1:80".into()),
            transport: String::new(),
            enabled: true,
            org: None,
        }];
        let mut org = org_fixture("acme", "tid-acme");
        org.overlay_wg_secret_key = Some("ACME-KEY".into());
        org.advertise_routes = vec!["10.1.0.0/24".into()];
        cfg.orgs = vec![org.clone()];

        let oc = cfg.for_org(&org);
        // Identity comes from the entry…
        assert_eq!(oc.server_url, org.server_url);
        assert_eq!(oc.agent_token, "tok-acme");
        assert_eq!(oc.agent_id, "aid-acme");
        assert_eq!(oc.tenant_id, "tid-acme");
        // …machine identity + operator knobs are shared…
        assert_eq!(oc.machine_id, cfg.machine_id);
        assert_eq!(oc.machine_name, cfg.machine_name);
        // …the org's own WG key rides along (never the primary's)…
        assert_eq!(oc.overlay_wg_secret_key.as_deref(), Some("ACME-KEY"));
        assert_eq!(oc.advertise_routes, vec!["10.1.0.0/24".to_string()]);
        // …and P1 forces the overlay + route surfaces off/empty.
        assert!(!oc.overlay_enabled, "P1: secondary overlay must be OFF");
        assert!(!oc.overlay_exit_node_enabled);
        assert!(oc.overlay_exit_node.is_none());
        assert!(oc.tunnel_routes.is_empty());
        assert!(oc.orgs.is_empty(), "no recursive org table");
    }

    /// P2c — a `tun` secondary's gate lifts ONLY when every condition holds:
    /// the operator flag, `overlay_mode = tun`, the primary's own control
    /// plane, and the org's own WG key. Each missing leg keeps the P1
    /// behaviour for exactly that org. #2493 — a `netstack` one's gate is its
    /// own port and its own key.
    #[test]
    fn for_org_lifts_overlay_only_under_the_p2c_gate() {
        let mut cfg = fixture();
        cfg.overlay_multi_org = true;
        let mut org = org_fixture("acme", "tid-acme");
        org.overlay_mode = OrgOverlayMode::Tun;
        org.server_url = cfg.server_url.clone(); // same control plane
        org.overlay_wg_secret_key = Some("ACME-KEY".into());

        // All four conditions hold ⇒ the secondary joins.
        assert!(cfg.for_org(&org).overlay_enabled, "full gate ⇒ ON");

        // Flag off ⇒ P1 behaviour, everything else unchanged.
        cfg.overlay_multi_org = false;
        assert!(!cfg.for_org(&org).overlay_enabled, "no operator opt-in");
        cfg.overlay_multi_org = true;

        // A foreign control plane can't ride a tun adapter (its blocks come
        // from a different registry).
        let mut foreign = org.clone();
        foreign.server_url = "https://other.invalid".into();
        assert!(
            !cfg.for_org(&foreign).overlay_enabled,
            "foreign server, tun"
        );
        assert!(
            !cfg.for_org(&org).derived_netstack,
            "a tun org takes its TUN"
        );

        // #2493 — netstack joins with a port of its own, on any control plane
        // and without the opt-in, and stays off without a port or a key.
        // Before the fix every one of these read OFF while `status` said
        // `overlay netstack`.
        let mut ns = org.clone();
        ns.overlay_mode = OrgOverlayMode::Netstack;
        ns.netstack_socks_port = None;
        assert!(!cfg.for_org(&ns).overlay_enabled, "netstack without a port");
        ns.netstack_socks_port = Some(10800);
        let nc = cfg.for_org(&ns);
        assert!(nc.overlay_enabled, "netstack with its port");
        assert!(nc.derived_netstack, "and it takes the netstack, not a TUN");
        assert_eq!(nc.netstack_socks_port, Some(10800), "the org's own port");
        assert!(
            nc.overlay_multi_org,
            "the device-wide flag stays as the primary set it (the hello reads it)"
        );
        ns.server_url = "https://other.invalid".into();
        assert!(
            cfg.for_org(&ns).overlay_enabled,
            "netstack on a foreign server"
        );
        cfg.overlay_multi_org = false;
        assert!(
            cfg.for_org(&ns).overlay_enabled,
            "netstack without the opt-in"
        );
        cfg.overlay_multi_org = true;
        ns.overlay_wg_secret_key = None;
        assert!(
            !cfg.for_org(&ns).overlay_enabled,
            "a keyless netstack org stays off"
        );
        let mut off = org.clone();
        off.overlay_mode = OrgOverlayMode::Off;
        assert!(!cfg.for_org(&off).overlay_enabled, "mode off");

        // No per-org WG key ⇒ can't join (and must never borrow the
        // primary's — cross-org pubkey correlation).
        let mut keyless = org.clone();
        keyless.overlay_wg_secret_key = None;
        let oc = cfg.for_org(&keyless);
        assert!(!oc.overlay_enabled, "keyless org stays off");
        assert!(
            oc.overlay_wg_secret_key.is_none(),
            "never the primary's key"
        );

        // Exit roles remain primary-only regardless of the gate.
        let on = cfg.for_org(&org);
        assert!(!on.overlay_exit_node_enabled);
        assert!(on.overlay_exit_node.is_none());
    }

    #[test]
    fn validate_orgs_flags_dupes_and_bad_labels() {
        let mut cfg = fixture();
        cfg.orgs = vec![
            org_fixture("acme", "tid-a"),
            org_fixture("acme", "tid-b"),    // dup label
            org_fixture("primary", "tid-c"), // reserved
            org_fixture("beta", "tid"), // duplicates the PRIMARY identity (fixture tenant "tid")
            org_fixture("gamma", "tid-a"), // dup (server, tenant) with the first entry
        ];
        let problems = cfg.validate_orgs();
        assert!(problems.iter().any(|p| p.contains("duplicate org label")));
        assert!(problems.iter().any(|p| p.contains("\"primary\"")));
        assert!(
            problems.iter().any(|p| p.contains("primary enrollment")),
            "{problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("another entry's (server, tenant)")),
            "{problems:?}"
        );

        let clean = AgentConfig {
            orgs: vec![org_fixture("acme", "tid-a"), org_fixture("beta", "tid-b")],
            ..fixture()
        };
        assert!(clean.validate_orgs().is_empty());
    }

    #[test]
    fn promote_org_swaps_identity_and_org_scoped_fields() {
        let mut cfg = fixture(); // primary: example.invalid / tid / tok
        cfg.overlay_enabled = true;
        cfg.overlay_wg_secret_key = Some("PRIM-KEY".into());
        cfg.overlay_advertised_routes = vec!["10.0.0.0/24".into()];
        cfg.overlay_exit_node = Some("exit-1".into());
        cfg.encoder_preference = EncoderPreferenceChoice::Software;
        let mut acme = org_fixture("acme", "tid-acme");
        acme.server_url = "https://acme.invalid".into();
        acme.overlay_wg_secret_key = Some("ACME-KEY".into());
        acme.advertise_routes = vec!["192.168.9.0/24".into()];
        cfg.orgs = vec![org_fixture("zeta", "tid-z"), acme];

        let done = promote_org_to_primary(&mut cfg, "acme", None).unwrap();

        // Promoted identity + org-scoped fields are now the scalars…
        assert_eq!(cfg.server_url, "https://acme.invalid");
        assert_eq!(cfg.agent_token, "tok-acme");
        assert_eq!(cfg.agent_id, "aid-acme");
        assert_eq!(cfg.tenant_id, "tid-acme");
        assert_eq!(cfg.overlay_wg_secret_key.as_deref(), Some("ACME-KEY"));
        assert_eq!(cfg.advertise_routes, vec!["192.168.9.0/24".to_string()]);
        // …acme was off the mesh, so the primary is (#2540: it follows the
        // promoted entry), and the exit node it USED, org-specific, clears…
        assert!(!cfg.overlay_enabled);
        assert!(!done.primary_on);
        assert!(cfg.overlay_exit_node.is_none());
        // …operator knobs stay put…
        assert!(matches!(
            cfg.encoder_preference,
            EncoderPreferenceChoice::Software
        ));
        // …and the demoted primary sits in acme's old slot under acme's label.
        assert_eq!(cfg.orgs.len(), 2);
        assert_eq!(cfg.orgs[0].label, "zeta");
        let demoted = &cfg.orgs[1];
        assert_eq!(demoted.label, "acme");
        assert_eq!(demoted.server_url, "https://example.invalid");
        assert_eq!(demoted.tenant_id, "tid");
        assert_eq!(demoted.agent_token, "tok");
        assert_eq!(demoted.overlay_wg_secret_key.as_deref(), Some("PRIM-KEY"));
        // The old primary was on the mesh, but with no `overlay_multi_org` and
        // on another control plane than acme it cannot stay on as `tun`.
        assert_eq!(demoted.overlay_mode, OrgOverlayMode::Off);
        assert!(done.demoted_lost_mesh);
        assert_eq!(done.demoted_label, "acme");
        assert!(demoted.enabled);

        // Unknown label is a hard error, config untouched.
        assert!(promote_org_to_primary(&mut cfg, "ghost", None).is_err());
    }

    /// #2540 — the swap that took a two-org host off both meshes. Both on
    /// their own OS TUN (`overlay_multi_org`, one control plane): both stay.
    #[test]
    fn promote_keeps_both_orgs_on_the_mesh_when_it_maps_exactly() {
        let mut cfg = fixture();
        cfg.overlay_enabled = true;
        cfg.overlay_multi_org = true;
        let mut grox = org_fixture("grox", "tid-grox");
        grox.overlay_mode = OrgOverlayMode::Tun;
        cfg.orgs = vec![grox];

        let done = promote_org_to_primary(&mut cfg, "grox", Some("vmtest")).unwrap();

        assert_eq!(cfg.tenant_id, "tid-grox");
        assert!(
            cfg.overlay_enabled,
            "the promoted tun org stays on the mesh"
        );
        assert!(cfg.overlay_multi_org, "a device-wide knob, untouched");
        assert_eq!(cfg.orgs.len(), 1);
        assert_eq!(cfg.orgs[0].tenant_id, "tid");
        assert_eq!(cfg.orgs[0].label, "vmtest");
        assert_eq!(
            cfg.orgs[0].overlay_mode,
            OrgOverlayMode::Tun,
            "the old primary stays on"
        );
        assert_eq!(
            done,
            Promotion {
                demoted_label: "vmtest".into(),
                primary_on: true,
                primary_was_netstack: false,
                demoted_mode: OrgOverlayMode::Tun,
                demoted_lost_mesh: false,
            }
        );
        assert!(cfg.validate_orgs().is_empty());
    }

    /// A netstack secondary cannot become a netstack primary through config
    /// (the primary's netstack is an env key that `overlay_multi_org`
    /// overrides): it starts off, and the swap says why.
    #[test]
    fn promote_a_netstack_org_starts_its_primary_off_and_says_so() {
        let mut cfg = fixture();
        cfg.overlay_enabled = true;
        cfg.overlay_multi_org = true;
        let mut ns = org_fixture("ns", "tid-ns");
        ns.overlay_mode = OrgOverlayMode::Netstack;
        cfg.orgs = vec![ns];

        let done = promote_org_to_primary(&mut cfg, "ns", None).unwrap();

        assert!(!cfg.overlay_enabled);
        assert!(!done.primary_on);
        assert!(done.primary_was_netstack);
        assert_eq!(
            done.demoted_mode,
            OrgOverlayMode::Tun,
            "the old primary still maps"
        );
    }

    /// Without `overlay_multi_org` a secondary has no per-org TUN, and a
    /// `tun` secondary must share the primary's control plane: the demoted
    /// org parks off in both cases, and the swap reports the mesh it lost.
    #[test]
    fn promote_parks_the_demoted_org_off_without_multi_org_or_across_planes() {
        for (multi_org, plane) in [
            (false, "https://example.invalid"),
            (true, "https://other.invalid"),
        ] {
            let mut cfg = fixture();
            cfg.overlay_enabled = true;
            cfg.overlay_multi_org = multi_org;
            let mut b = org_fixture("b", "tid-b");
            b.server_url = plane.into();
            b.overlay_mode = OrgOverlayMode::Tun;
            cfg.orgs = vec![b];

            let done = promote_org_to_primary(&mut cfg, "b", None).unwrap();

            assert!(
                cfg.overlay_enabled,
                "the promoted tun org stays on ({multi_org}, {plane})"
            );
            assert_eq!(
                cfg.orgs[0].overlay_mode,
                OrgOverlayMode::Off,
                "({multi_org}, {plane})"
            );
            assert!(done.demoted_lost_mesh, "({multi_org}, {plane})");
        }
        // An old primary that was off the mesh loses nothing.
        let mut cfg = fixture();
        cfg.orgs = vec![org_fixture("b", "tid-b")];
        let done = promote_org_to_primary(&mut cfg, "b", None).unwrap();
        assert!(!done.demoted_lost_mesh);
    }

    /// `--demoted-label`: sanitized, never "primary", never a label another
    /// org already has; a refusal leaves the config untouched.
    #[test]
    fn promote_with_a_demoted_label() {
        let mut cfg = fixture();
        cfg.orgs = vec![org_fixture("acme", "tid-a"), org_fixture("beta", "tid-b")];
        let before = cfg.orgs.clone();
        assert!(promote_org_to_primary(&mut cfg, "acme", Some("beta")).is_err());
        assert!(promote_org_to_primary(&mut cfg, "acme", Some("Primary")).is_err());
        assert!(promote_org_to_primary(&mut cfg, "acme", Some("!!")).is_err());
        assert_eq!(cfg.orgs, before);
        assert_eq!(cfg.tenant_id, "tid");

        let done = promote_org_to_primary(&mut cfg, "acme", Some("Old Home")).unwrap();
        assert_eq!(done.demoted_label, "old-home");
        assert_eq!(cfg.orgs[0].label, "old-home");
        assert_eq!(cfg.orgs[0].tenant_id, "tid");
        assert_eq!(cfg.tenant_id, "tid-a");
    }

    /// #4370 — the device of the cells below: an EPHEMERAL primary enrollment
    /// (row `row-eph-a`) beside two permanent `[[orgs]]` entries, `zeta` and
    /// `acme`.
    fn ephemeral_primary_beside_two_orgs() -> AgentConfig {
        let mut cfg = fixture();
        cfg.ephemeral = true;
        cfg.agent_id = "row-eph-a".into();
        let mut acme = org_fixture("acme", "tid-acme");
        acme.server_url = "https://acme.invalid".into();
        cfg.orgs = vec![org_fixture("zeta", "tid-z"), acme];
        cfg
    }

    /// #4370 — a promotion refused because the primary is ephemeral, told
    /// apart from every other refusal of `promote_org_to_primary`: it names
    /// the ephemeral row.
    fn is_the_ephemeral_refusal(err: &anyhow::Error) -> bool {
        let said = err.to_string();
        said.contains("ephemeral") && said.contains("row-eph-a")
    }

    /// #4370 T1 — an ephemeral primary is never promoted away: `set-primary`
    /// would move its row into `[[orgs]]`, where the device no longer knows it
    /// is ephemeral, and leave the promoted org marked ephemeral. Refused, with
    /// or without `--demoted-label`, and nothing in the config changes: its
    /// TOML is the same, the `[[orgs]]` order and labels included.
    #[test]
    fn promote_refuses_while_the_primary_is_ephemeral_and_changes_nothing() {
        for demoted_label in [None, Some("old-home")] {
            let mut cfg = ephemeral_primary_beside_two_orgs();
            let before = toml::to_string_pretty(&cfg).unwrap();

            let err = promote_org_to_primary(&mut cfg, "acme", demoted_label)
                .expect_err("an ephemeral primary is never promoted away");

            assert!(is_the_ephemeral_refusal(&err), "{demoted_label:?}: {err:#}");
            assert_eq!(
                toml::to_string_pretty(&cfg).unwrap(),
                before,
                "{demoted_label:?}: the config is as it was"
            );
            let labels: Vec<&str> = cfg.orgs.iter().map(|o| o.label.as_str()).collect();
            assert_eq!(labels, ["zeta", "acme"], "{demoted_label:?}");
            assert!(cfg.ephemeral, "{demoted_label:?}");
            assert_eq!(cfg.agent_id, "row-eph-a", "{demoted_label:?}");
            assert_eq!(cfg.tenant_id, "tid", "{demoted_label:?}");
        }
    }

    /// #4370 T2 — the ephemeral refusal comes first, whatever label is asked
    /// for: an unknown org, and a `--demoted-label` that is itself refused
    /// (another org's, the reserved one, an unusable one), are told the
    /// primary is ephemeral, and nothing in the config changes.
    #[test]
    fn promote_refuses_an_ephemeral_primary_before_it_reads_the_labels() {
        for (label, demoted_label) in [
            ("ghost", None),
            ("acme", Some("zeta")),
            ("acme", Some("Primary")),
            ("acme", Some("!!")),
        ] {
            let mut cfg = ephemeral_primary_beside_two_orgs();
            let before = toml::to_string_pretty(&cfg).unwrap();

            let err = promote_org_to_primary(&mut cfg, label, demoted_label)
                .expect_err("an ephemeral primary is never promoted away");

            assert!(
                is_the_ephemeral_refusal(&err),
                "({label}, {demoted_label:?}): {err:#}"
            );
            assert_eq!(
                toml::to_string_pretty(&cfg).unwrap(),
                before,
                "({label}, {demoted_label:?}): the config is as it was"
            );
        }
    }

    /// #4370 T4 — the same device with a PERMANENT primary is promoted as
    /// before, and the swap leaves `ephemeral` false.
    #[test]
    fn promote_from_a_permanent_primary_swaps_as_before() {
        let mut cfg = ephemeral_primary_beside_two_orgs();
        cfg.ephemeral = false;

        let done = promote_org_to_primary(&mut cfg, "acme", None).unwrap();

        assert_eq!(cfg.tenant_id, "tid-acme");
        assert_eq!(cfg.agent_id, "aid-acme");
        assert!(
            !cfg.ephemeral,
            "a swap never marks the new primary ephemeral"
        );
        assert_eq!(done.demoted_label, "acme");
        assert_eq!(cfg.orgs[1].label, "acme");
        assert_eq!(cfg.orgs[1].agent_id, "row-eph-a", "the demoted primary");
        assert_eq!(cfg.orgs[1].tenant_id, "tid");
    }

    #[test]
    fn sanitize_org_label_rules() {
        assert_eq!(sanitize_org_label(" Acme Corp "), Some("acme-corp".into()));
        assert_eq!(sanitize_org_label("roomler.ai"), Some("roomler-ai".into()));
        assert_eq!(sanitize_org_label("Ümlaut__x"), Some("mlaut-x".into()));
        assert_eq!(sanitize_org_label("primary"), None, "reserved");
        assert_eq!(sanitize_org_label("PRIMARY"), None, "reserved, any case");
        assert_eq!(sanitize_org_label("###"), None);
        assert_eq!(sanitize_org_label(""), None);
    }

    #[test]
    fn effective_overlay_routes_appends_default_route_for_exit_node() {
        let mut cfg = fixture();
        // Not an exit node → advertised routes pass through unchanged.
        cfg.overlay_advertised_routes = vec!["192.168.1.0/24".into()];
        assert_eq!(
            cfg.effective_overlay_advertised_routes(),
            vec!["192.168.1.0/24".to_string()]
        );

        // Exit node → 0.0.0.0/0 unioned in, appended last.
        cfg.overlay_exit_node_enabled = true;
        assert_eq!(
            cfg.effective_overlay_advertised_routes(),
            vec!["192.168.1.0/24".to_string(), "0.0.0.0/0".to_string()]
        );

        // An explicitly-listed /0 is not duplicated.
        cfg.overlay_advertised_routes = vec!["0.0.0.0/0".into()];
        assert_eq!(
            cfg.effective_overlay_advertised_routes(),
            vec!["0.0.0.0/0".to_string()]
        );

        // Pure exit node (no subnet routes) → just the default route.
        cfg.overlay_advertised_routes = Vec::new();
        assert_eq!(
            cfg.effective_overlay_advertised_routes(),
            vec!["0.0.0.0/0".to_string()]
        );
    }

    #[test]
    fn record_clean_run_resets_counter_and_promotes_version() {
        let mut cfg = fixture();
        cfg.crash_count = 4;
        cfg.last_crash_unix = 1_000;
        cfg.rollback_attempted = true;
        record_clean_run_at(&mut cfg, "0.1.50");
        assert_eq!(cfg.crash_count, 0);
        assert_eq!(cfg.last_crash_unix, 0);
        assert!(!cfg.rollback_attempted);
        assert_eq!(cfg.last_known_good_version.as_deref(), Some("0.1.50"));
    }

    #[test]
    fn record_crash_starts_window_at_one() {
        let mut cfg = fixture();
        record_crash_at(&mut cfg, 1_000_000);
        assert_eq!(cfg.crash_count, 1);
        assert_eq!(cfg.last_crash_unix, 1_000_000);
    }

    #[test]
    fn record_crash_increments_when_within_window() {
        let mut cfg = fixture();
        record_crash_at(&mut cfg, 1_000_000);
        record_crash_at(&mut cfg, 1_000_060); // +60s, in window
        record_crash_at(&mut cfg, 1_000_300); // +300s, still in window (10 min)
        assert_eq!(cfg.crash_count, 3);
        assert_eq!(cfg.last_crash_unix, 1_000_300);
    }

    #[test]
    fn record_crash_resets_when_outside_window() {
        let mut cfg = fixture();
        record_crash_at(&mut cfg, 1_000_000);
        record_crash_at(&mut cfg, 1_000_060);
        // +700s = 11 min 40s — outside the 10-min window.
        record_crash_at(&mut cfg, 1_000_760);
        assert_eq!(cfg.crash_count, 1, "counter resets on a fresh window");
        assert_eq!(cfg.last_crash_unix, 1_000_760);
    }

    #[test]
    fn should_rollback_false_when_no_known_good() {
        let mut cfg = fixture();
        cfg.crash_count = 5;
        cfg.last_crash_unix = 1_000_000;
        assert!(!should_rollback(&cfg, "0.1.51", 1_000_001));
    }

    #[test]
    fn should_rollback_false_when_under_threshold() {
        let mut cfg = fixture();
        cfg.last_known_good_version = Some("0.1.50".into());
        cfg.crash_count = 2; // threshold is 3
        cfg.last_crash_unix = 1_000_000;
        assert!(!should_rollback(&cfg, "0.1.51", 1_000_001));
    }

    #[test]
    fn should_rollback_false_when_target_equals_current() {
        // Refusing this case prevents a same-version-rollback loop.
        let mut cfg = fixture();
        cfg.last_known_good_version = Some("0.1.51".into());
        cfg.crash_count = 5;
        cfg.last_crash_unix = 1_000_000;
        assert!(!should_rollback(&cfg, "0.1.51", 1_000_001));
    }

    #[test]
    fn should_rollback_false_when_window_expired() {
        // A flaky day that adds 3 unrelated crashes over a week
        // shouldn't trigger rollback.
        let mut cfg = fixture();
        cfg.last_known_good_version = Some("0.1.50".into());
        cfg.crash_count = 3;
        cfg.last_crash_unix = 1_000_000;
        // +700s — outside CRASH_WINDOW_SECS.
        assert!(!should_rollback(&cfg, "0.1.51", 1_000_700));
    }

    #[test]
    fn should_rollback_true_in_active_window_above_threshold() {
        let mut cfg = fixture();
        cfg.last_known_good_version = Some("0.1.50".into());
        cfg.crash_count = 3;
        cfg.last_crash_unix = 1_000_000;
        assert!(should_rollback(&cfg, "0.1.51", 1_000_030));
    }

    #[test]
    fn should_rollback_false_when_already_attempted() {
        let mut cfg = fixture();
        cfg.last_known_good_version = Some("0.1.50".into());
        cfg.crash_count = 5;
        cfg.last_crash_unix = 1_000_000;
        cfg.rollback_attempted = true;
        assert!(
            !should_rollback(&cfg, "0.1.51", 1_000_001),
            "must not oscillate between bad versions"
        );
    }

    #[test]
    fn mark_run_starting_sets_unhealthy_flag() {
        let mut cfg = fixture();
        assert!(!cfg.last_run_unhealthy);
        mark_run_starting(&mut cfg);
        assert!(cfg.last_run_unhealthy);
    }

    #[test]
    fn record_clean_run_clears_unhealthy_flag() {
        let mut cfg = fixture();
        mark_run_starting(&mut cfg);
        record_clean_run_at(&mut cfg, "0.1.50");
        assert!(!cfg.last_run_unhealthy);
        assert_eq!(cfg.last_known_good_version.as_deref(), Some("0.1.50"));
    }

    #[test]
    fn mark_clean_shutdown_clears_only_unhealthy() {
        // Clean shutdown after 2 prior crashes shouldn't wipe the
        // counter — those still represent a crash window that the
        // 3rd crash should escalate.
        let mut cfg = fixture();
        cfg.crash_count = 2;
        cfg.last_crash_unix = 1_000_000;
        mark_run_starting(&mut cfg);
        mark_clean_shutdown(&mut cfg);
        assert!(!cfg.last_run_unhealthy);
        assert_eq!(cfg.crash_count, 2, "clean shutdown preserves crash history");
        assert_eq!(cfg.last_crash_unix, 1_000_000);
    }

    /// #3289 — one start, through the calls `run_cmd` makes at the top of a run.
    fn start_a_run(cfg: &mut AgentConfig, boot: Option<&str>, host_word: bool, now: u64) {
        if previous_run(cfg, boot, host_word) == PreviousRun::Crashed {
            record_crash_at(cfg, now);
        }
        mark_run_starting(cfg);
        cfg.last_run_boot = boot.map(str::to_string);
    }

    /// A device a self-update has just moved to 0.4.197: 0.4.196 is proven, the
    /// new version is not yet, and the run the update's exit ended was clean.
    fn just_updated() -> AgentConfig {
        let mut cfg = fixture();
        cfg.last_known_good_version = Some("0.4.196".into());
        cfg
    }

    #[test]
    fn a_clean_last_run_is_clean_whatever_the_boot_or_the_host_says() {
        let mut cfg = fixture();
        cfg.last_run_boot = Some("7".into());
        assert_eq!(previous_run(&cfg, Some("8"), false), PreviousRun::Clean);
        assert_eq!(previous_run(&cfg, Some("7"), true), PreviousRun::Clean);
        assert_eq!(previous_run(&cfg, None, false), PreviousRun::Clean);
    }

    #[test]
    fn an_unhealthy_last_run_is_a_crash_only_while_the_os_stayed_up() {
        let mut cfg = fixture();
        mark_run_starting(&mut cfg);
        cfg.last_run_boot = Some("7".into());
        assert_eq!(previous_run(&cfg, Some("7"), false), PreviousRun::Crashed);
        assert_eq!(
            previous_run(&cfg, Some("8"), false),
            PreviousRun::EndedWithTheOs
        );
        assert_eq!(
            previous_run(&cfg, Some("7"), true),
            PreviousRun::EndedByItsHost
        );
    }

    /// When in doubt it counts: a real crash loop must still reach the rollback,
    /// on a host that cannot name its boot and on a config an older build wrote.
    #[test]
    fn an_unknown_boot_reads_as_the_same_boot() {
        let mut cfg = fixture();
        mark_run_starting(&mut cfg);
        assert_eq!(cfg.last_run_boot, None);
        assert_eq!(previous_run(&cfg, Some("8"), false), PreviousRun::Crashed);
        assert_eq!(previous_run(&cfg, None, false), PreviousRun::Crashed);
        cfg.last_run_boot = Some("7".into());
        assert_eq!(previous_run(&cfg, None, false), PreviousRun::Crashed);
    }

    /// The field read, in its order: Windows kills the worker with its session
    /// (0x40010004), the host spawns another, and only then hears of the restart.
    /// That worker either stops cleanly or dies with the session too, and the next
    /// boot's worker finds it. Two restarts took 0.4.197 to `crash_count=3`.
    #[test]
    fn restarts_after_an_update_never_reach_a_rollback() {
        let mut cfg = just_updated();
        let mut now = 1_000_000;
        let mut tick = |cfg: &mut AgentConfig, boot: &str, host_word: bool| {
            now += 20;
            start_a_run(cfg, Some(boot), host_word, now);
            assert_eq!(cfg.crash_count, 0, "nothing crashed");
            assert!(!should_rollback(cfg, "0.4.197", now));
        };
        // The update's own worker.
        tick(&mut cfg, "7", false);
        // Restart 1: its session is torn down, the host's next worker stops cleanly.
        tick(&mut cfg, "7", true);
        mark_clean_shutdown(&mut cfg);
        tick(&mut cfg, "8", false);
        // Restart 2: the host's next worker dies with the session as well.
        tick(&mut cfg, "8", true);
        tick(&mut cfg, "9", false);
        // Restart 3: no worker in between, the host never saw it end.
        tick(&mut cfg, "10", false);
    }

    /// The other side of the same table: a worker that keeps dying on its own, with
    /// the OS up and no word from a host, reaches the rollback on the third start.
    #[test]
    fn a_real_crash_loop_still_reaches_the_rollback() {
        let mut cfg = just_updated();
        let mut now = 1_000_000;
        start_a_run(&mut cfg, Some("7"), false, now);
        for expected in 1..=3u32 {
            assert!(!should_rollback(&cfg, "0.4.197", now));
            now += 20;
            start_a_run(&mut cfg, Some("7"), false, now);
            assert_eq!(cfg.crash_count, expected);
        }
        assert!(should_rollback(&cfg, "0.4.197", now));
    }

    /// A restart in the middle of a crash loop neither counts nor wipes the count:
    /// the two crashes before it are still crashes of this version.
    #[test]
    fn a_restart_during_a_crash_loop_keeps_the_count() {
        let mut cfg = just_updated();
        let mut now = 1_000_000;
        start_a_run(&mut cfg, Some("7"), false, now);
        for _ in 0..2 {
            now += 20;
            start_a_run(&mut cfg, Some("7"), false, now);
        }
        assert_eq!(cfg.crash_count, 2);
        now += 60;
        start_a_run(&mut cfg, Some("8"), false, now);
        assert_eq!(cfg.crash_count, 2);
        assert!(!should_rollback(&cfg, "0.4.197", now));
        now += 20;
        start_a_run(&mut cfg, Some("8"), false, now);
        assert_eq!(cfg.crash_count, 3);
        assert!(should_rollback(&cfg, "0.4.197", now));
    }

    #[test]
    fn a_config_from_before_the_boot_key_loads_without_it() {
        let mut cfg = fixture();
        cfg.last_run_boot = Some("7".into());
        let text = toml::to_string(&cfg).unwrap();
        assert!(text.contains("last_run_boot = \"7\""));
        let old: String = text
            .lines()
            .filter(|l| !l.starts_with("last_run_boot"))
            .collect::<Vec<_>>()
            .join("\n");
        let back: AgentConfig = toml::from_str(&old).unwrap();
        assert_eq!(back.last_run_boot, None);
    }

    /// #4097 — a config with a value in each of [`RUN_STATE_KEYS`], so a save
    /// writes every one of them (a `None` is left out of the file).
    fn with_run_state() -> AgentConfig {
        let mut cfg = just_updated();
        cfg.crash_count = 2;
        cfg.last_crash_unix = 1_000_000;
        cfg.rollback_attempted = true;
        cfg.last_run_unhealthy = true;
        cfg.last_run_boot = Some("7".into());
        cfg
    }

    /// #4097 — a config's text as `save` writes it.
    fn saved_text(cfg: &AgentConfig) -> String {
        toml::to_string_pretty(cfg).unwrap()
    }

    /// #4097 — the top-level keys whose values differ between two configs as
    /// `save` writes them, sorted.
    fn top_level_keys_moved(before: &AgentConfig, after: &AgentConfig) -> Vec<String> {
        let table =
            |cfg: &AgentConfig| -> toml::Table { toml::from_str(&saved_text(cfg)).unwrap() };
        let (before, after) = (table(before), table(after));
        let mut keys: Vec<String> = before
            .keys()
            .chain(after.keys())
            .filter(|k| before.get(*k) != after.get(*k))
            .cloned()
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }

    #[test]
    fn each_run_state_key_is_a_top_level_key_of_a_saved_config() {
        let text = saved_text(&with_run_state());
        let table: toml::Table = toml::from_str(&text).unwrap();
        for key in RUN_STATE_KEYS {
            assert!(
                table.contains_key(key),
                "{key} is not a top-level key of:\n{text}"
            );
        }
    }

    /// #3332 — the quiet read of the ladder takes from a file `save` wrote
    /// exactly what the config holds, so a renamed field cannot leave the crash
    /// word reading defaults; its four keys are run-state keys; and a file that
    /// holds nothing is an error, never a clean ladder.
    #[test]
    fn the_crash_ladder_reads_back_what_the_config_holds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = with_run_state();
        cfg.last_known_good_version = Some("0.4.239".into());
        save(&path, &cfg).unwrap();
        let ladder = read_crash_ladder(&path).unwrap();
        assert_eq!(ladder, CrashLadder::of(&cfg));
        assert_eq!(
            ladder,
            CrashLadder {
                last_known_good_version: Some("0.4.239".into()),
                crash_count: 2,
                last_crash_unix: 1_000_000,
                rollback_attempted: true,
            }
        );
        for key in [
            "last_known_good_version",
            "crash_count",
            "last_crash_unix",
            "rollback_attempted",
        ] {
            assert!(RUN_STATE_KEYS.contains(&key), "{key}");
        }

        record_clean_run_at(&mut cfg, "0.4.240");
        save(&path, &cfg).unwrap();
        assert_eq!(read_crash_ladder(&path).unwrap(), CrashLadder::of(&cfg));

        std::fs::write(&path, "").unwrap();
        assert!(read_crash_ladder(&path).is_err(), "an empty file");
        std::fs::write(&path, [0u8; 64]).unwrap();
        assert!(read_crash_ladder(&path).is_err(), "a file of NUL bytes");
        std::fs::write(&path, "crash_count = \"tok-secret\"\n").unwrap();
        let said = format!("{:#}", read_crash_ladder(&path).unwrap_err());
        assert!(!said.contains("tok-secret"), "{said}");
        assert!(
            read_crash_ladder(&dir.path().join("missing.toml")).is_err(),
            "no file"
        );
    }

    /// #4097 — each step of the run bookkeeping moves something, and nothing
    /// outside [`RUN_STATE_KEYS`]; [`run_state_moved`] names what it moved.
    #[test]
    fn the_run_bookkeeping_moves_only_run_state_keys() {
        type Step = fn(&mut AgentConfig);
        let steps: [(&str, AgentConfig, Step); 5] = [
            ("mark_run_starting", fixture(), mark_run_starting),
            ("record_clean_run_at", with_run_state(), |c| {
                record_clean_run_at(c, "0.4.197")
            }),
            ("mark_clean_shutdown", with_run_state(), mark_clean_shutdown),
            ("record_crash_at", fixture(), |c| {
                record_crash_at(c, 1_000_000)
            }),
            (
                "mark_rollback_attempted",
                fixture(),
                mark_rollback_attempted,
            ),
        ];
        for (name, before, step) in steps {
            let mut after = before.clone();
            step(&mut after);
            let moved = top_level_keys_moved(&before, &after);
            assert!(!moved.is_empty(), "{name} moved nothing");
            for key in &moved {
                assert!(
                    RUN_STATE_KEYS.contains(&key.as_str()),
                    "{name} moved {key}, which is not in RUN_STATE_KEYS"
                );
            }
            let mut said: Vec<String> = run_state_moved(&saved_text(&before), &saved_text(&after))
                .unwrap_or_else(|| panic!("{name}: run_state_moved said no"))
                .into_iter()
                .map(str::to_string)
                .collect();
            said.sort();
            assert_eq!(said, moved, "{name}");
        }
    }

    /// #4097 — yes for a change of run state alone, however the file is
    /// written; no for any other key, for a key this build does not know, for
    /// a run-state name below the top level, and for a text that does not
    /// parse.
    #[test]
    fn run_state_moved_is_some_only_when_nothing_else_moved() {
        let before = saved_text(&with_run_state());
        let mut stopped = with_run_state();
        mark_clean_shutdown(&mut stopped);
        assert_eq!(
            run_state_moved(&before, &saved_text(&stopped)),
            Some(vec!["last_run_unhealthy"])
        );
        assert_eq!(
            run_state_moved(&before, &format!("# kept by hand\n{before}")),
            Some(vec![]),
            "the same values, written another way"
        );
        let mut renamed = with_run_state();
        renamed.machine_name = "Renamed".into();
        assert_eq!(
            run_state_moved(&before, &saved_text(&renamed)),
            None,
            "another key"
        );
        let mut moved_org = with_run_state();
        moved_org.orgs.push(org_fixture("second", "t2"));
        assert_eq!(
            run_state_moved(&before, &saved_text(&moved_org)),
            None,
            "an [[orgs]] entry"
        );
        let unknown = format!("future_key = 1\n{before}");
        assert_eq!(
            run_state_moved(&before, &unknown),
            None,
            "a key this build does not know"
        );
        assert_eq!(run_state_moved(&unknown, &before), None, "that key gone");
        let nested = format!("{before}\n[extra]\ncrash_count = 1\n");
        assert_eq!(
            run_state_moved(&before, &nested),
            None,
            "below the top level"
        );
        assert_eq!(
            run_state_moved(&before, "crash_count = ["),
            None,
            "after does not parse"
        );
        assert_eq!(
            run_state_moved("crash_count = [", &before),
            None,
            "before does not parse"
        );
    }

    // ---- Migration tests (rc.18 P4) ---------------------------------

    #[test]
    fn migrate_pre_rc18_stamps_schema_version() {
        // Old config has no version field. Migration runs the rc.18
        // step set and stamps CURRENT_SCHEMA_VERSION so subsequent
        // launches no-op.
        let mut cfg = fixture();
        assert!(cfg.config_schema_version.is_none());
        let changed = migrate(&mut cfg);
        assert!(changed, "first migration must rewrite the config");
        assert_eq!(
            cfg.config_schema_version.as_deref(),
            Some(CURRENT_SCHEMA_VERSION)
        );
    }

    #[test]
    fn migrate_same_schema_is_noop() {
        // Second launch on the same version: migrate returns false,
        // caller skips the save.
        let mut cfg = fixture();
        cfg.config_schema_version = Some(CURRENT_SCHEMA_VERSION.to_string());
        let changed = migrate(&mut cfg);
        assert!(!changed, "same-version migration must be a no-op");
    }

    #[test]
    fn migrate_trims_trailing_slash_on_server_url() {
        let mut cfg = fixture();
        cfg.server_url = "https://example.invalid/".into();
        let changed = migrate(&mut cfg);
        assert!(changed);
        assert_eq!(cfg.server_url, "https://example.invalid");
    }

    #[test]
    fn migrate_no_trailing_slash_to_trim() {
        // server_url already clean; ONLY the schema version stamp
        // counts as a change.
        let mut cfg = fixture();
        cfg.server_url = "https://example.invalid".into();
        let changed = migrate(&mut cfg);
        assert!(changed); // schema version stamp
        assert_eq!(cfg.server_url, "https://example.invalid");
    }

    #[test]
    fn migrate_resets_crash_count_from_pre_rc18_branch() {
        // last_known_good_version from 0.2.x with a live crash counter:
        // those crashes happened on a different branch, the counter
        // must not trip rollback against rc.18.
        let mut cfg = fixture();
        cfg.last_known_good_version = Some("0.2.7".into());
        cfg.crash_count = 2;
        cfg.last_crash_unix = 1_700_000_000;
        let changed = migrate(&mut cfg);
        assert!(changed);
        assert_eq!(cfg.crash_count, 0);
        assert_eq!(cfg.last_crash_unix, 0);
    }

    #[test]
    fn migrate_preserves_crash_count_for_same_branch() {
        // 0.3.x crash counter is still relevant when running 0.3.x —
        // don't wipe it.
        let mut cfg = fixture();
        cfg.last_known_good_version = Some("0.3.0-rc.16".into());
        cfg.crash_count = 1;
        cfg.last_crash_unix = 1_700_000_000;
        migrate(&mut cfg);
        assert_eq!(cfg.crash_count, 1, "0.3.x history must be preserved");
        assert_eq!(cfg.last_crash_unix, 1_700_000_000);
    }

    #[test]
    fn old_config_without_new_fields_loads_with_defaults() {
        // Backwards-compat: a config.toml written by a pre-0.1.51
        // agent must continue to load.
        let raw = r#"
            server_url = "https://example.invalid"
            agent_token = "tok"
            agent_id = "aid"
            tenant_id = "tid"
            machine_id = "mid"
            machine_name = "host"
        "#;
        let cfg: AgentConfig = toml::from_str(raw).expect("legacy config must parse");
        assert_eq!(cfg.crash_count, 0);
        assert_eq!(cfg.last_crash_unix, 0);
        assert!(!cfg.rollback_attempted);
        assert!(cfg.last_known_good_version.is_none());
    }

    // What `captured` collects: the capture helper's buffer (#3403).
    use roomler_log_capture::Captured;

    /// FR-66. Probing an absent optional config must be SILENT, while loading
    /// the config a process runs on must still shout — both halves in one test,
    /// because either alone permits the wrong fix.
    ///
    /// Without the second half, "make it quiet" passes by softening `load`'s
    /// ERROR to `warn!` — which trades a false alarm for a missed one, the
    /// explicit non-goal in `docs/fr/FR-66-*`. Without the first, the defect
    /// itself is unobservable: `netd_enabled()` already returned the right
    /// BOOLEAN while telling every healthy host to re-enroll.
    #[test]
    fn a_probe_is_silent_but_load_still_demands_re_enrollment() {
        let (cap, _guard) = captured();

        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("config.toml");
        assert!(
            !missing.exists(),
            "precondition: the probe target is absent"
        );

        // 1) The probe: absent means absent. No ERROR, no advice to enroll,
        // in either of `load`'s words (`enrolled (again)`, `re-enrolled`).
        assert!(
            read_if_present(&missing).is_none(),
            "an absent optional config must read as None"
        );
        let probe_log = cap.text();
        assert!(
            !probe_log.contains("enrolled"),
            "probing an optional config must not advise enrolling or re-enrolling; got: {probe_log}"
        );
        assert!(
            !probe_log.contains("ERROR"),
            "probing an optional config must not log at ERROR; got: {probe_log}"
        );

        // 2) The alarm still works. Same path, the loud reader. The file is not
        // there, so the advice is worded for a host that may never have been
        // enrolled (#4102); a file that does not load keeps `re-enrolled`.
        assert!(
            load(&missing).is_err(),
            "load of an absent config must still fail"
        );
        let load_log = cap.text();
        assert!(
            load_log.contains("the host must be enrolled (again)"),
            "load must still say the host needs enrolling (again); got: {load_log}"
        );
        assert!(
            load_log.contains("ERROR"),
            "load must still report at ERROR; got: {load_log}"
        );
    }

    /// FR-129 B1 — a merge reads the three cases apart, where the probe
    /// ([`read_if_present`]) sees `None` for every one of them: nothing there,
    /// a config that loads, and a file that is there and does not load.
    #[test]
    fn a_merge_tells_absent_loaded_and_unreadable_apart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        assert!(matches!(read_merge_base(&path), MergeBase::Absent));

        let mut cfg = test_fixture();
        cfg.overlay_enabled = true;
        save(&path, &cfg).expect("save");
        match read_merge_base(&path) {
            MergeBase::Loaded(c) => assert!(c.overlay_enabled),
            other => panic!("{other:?}"),
        }

        // A hand edit with a typo: the probe calls it absent.
        std::fs::write(&path, "overlay_enabled = ture\n").expect("write");
        assert!(read_if_present(&path).is_none(), "the probe's view");
        match read_merge_base(&path) {
            MergeBase::Unreadable { reason, recovered } => {
                assert!(reason.contains("parsing config"), "{reason}");
                assert!(!reason.contains('\n'), "one line: {reason}");
                assert!(recovered.is_none(), "no .prev was ever written");
            }
            other => panic!("{other:?}"),
        }
    }

    /// FR-129 B1 — a damaged config whose last good copy loads is recovered
    /// from it, as `load` would at the daemon's next start, and nothing is
    /// written by the read; the damaged file is kept aside, never over `.prev`.
    #[test]
    fn a_damaged_config_recovers_from_prev_and_is_kept_aside() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let mut first = test_fixture();
        first.overlay_enabled = true;
        save(&path, &first).expect("first save");
        let mut second = first.clone();
        second.machine_name = "second".into();
        save(&path, &second).expect("second save: rotates the first to .prev");
        // An unclean shutdown: the live file is the right length and all NUL.
        let len = std::fs::metadata(&path).unwrap().len() as usize;
        std::fs::write(&path, vec![0u8; len]).expect("zero it");
        let damaged = std::fs::read(&path).unwrap();

        let base = read_merge_base(&path);
        let (reason, recovered) = match base {
            MergeBase::Unreadable { reason, recovered } => (reason, recovered),
            other => panic!("{other:?}"),
        };
        assert!(reason.contains("NUL"), "{reason}");
        let recovered = recovered.expect("the .prev copy loads");
        assert!(recovered.overlay_enabled, "the operator state is there");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            damaged,
            "a read writes nothing"
        );

        let kept = keep_unreadable(&path).map_err(|e| e.to_string());
        let copy = kept.clone().expect("kept");
        assert_eq!(copy, unreadable_copy_path(&path));
        assert_eq!(std::fs::read(&copy).unwrap(), damaged);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "it can still hold a bearer token");
        }
        assert!(
            try_load(&prev_path(&path)).is_ok(),
            ".prev is still the last good copy"
        );

        let said = describe_unreadable(&path, &reason, true, &kept);
        assert!(said.contains("config.toml.prev"), "{said}");
        assert!(said.contains("config.toml.unreadable"), "{said}");
        assert!(said.contains("carry over"), "{said}");
        let said = describe_unreadable(&path, &reason, false, &Err("denied".into()));
        assert!(said.contains("do not carry over"), "{said}");
        assert!(said.contains("could not be kept (denied)"), "{said}");

        // The fold's view: the recovered config.
        assert!(
            read_merge_base(&path)
                .into_config()
                .is_some_and(|c| c.overlay_enabled)
        );
    }

    /// #3609 — the copy of a config that does not load goes into a new file of
    /// its own. A file left under the copy's name keeps its owner and DACL
    /// through a copy into it, and the copy can hold a bearer token. A hard
    /// link to the file left there is the witness: it still reads what it held.
    #[test]
    fn the_unreadable_copy_is_never_written_into_a_file_it_did_not_make() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, vec![0u8; 16]).expect("a damaged config");
        let dest = unreadable_copy_path(&path);
        std::fs::write(&dest, b"made before").expect("a file left under the name");
        let witness = dir.path().join("witness");
        std::fs::hard_link(&dest, &witness).expect("a hard link");
        let kept = keep_unreadable(&path).expect("kept");
        assert_eq!(kept, dest);
        assert_eq!(
            std::fs::read(&witness).unwrap(),
            b"made before",
            "written into"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), vec![0u8; 16]);
    }

    /// What `roomlerd re-enroll` and `roomlerd org` load at the machine-global
    /// location ([`load_existing_as_found`], [`load_as_found`],
    /// [`load_as_found_without_writing`]): only the config file they judged as
    /// the machine's, read through the same open file, and with no config
    /// there, only the copy a start would take. On trees made by
    /// `machine_tree::test_support`, never the computer's own. They set owners,
    /// so they run on CI's elevated runner.
    #[cfg(windows)]
    mod machine_load {
        use super::*;
        use crate::machine_tree::test_support::*;
        use crate::machine_tree::{MachineTree, Switches};

        /// Set in a case's child process ([`in_child`]).
        const CHILD: &str = "ROOMLER_NODE_TEST_MACHINE_LOAD_CHILD";
        /// What a case in a child process says once it has run.
        const CHECKED: &str = "machine-load case: checked";
        /// The server the copy beside a sealed tree's config names.
        const COPY: &str = "https://c.invalid";

        type Loader = fn(&PathBuf) -> Result<AgentConfig>;

        /// The three loaders, with their names.
        const LOADERS: [(&str, Loader); 3] = [
            ("load_existing_as_found", existing),
            ("load_as_found", load_as_found),
            (
                "load_as_found_without_writing",
                load_as_found_without_writing,
            ),
        ];

        /// [`load_existing_as_found`], with "no config" as an error: nothing
        /// was loaded.
        fn existing(path: &PathBuf) -> Result<AgentConfig> {
            load_existing_as_found(path)?
                .ok_or_else(|| anyhow::anyhow!("no existing config at {}", path.display()))
        }

        /// `tree` stands in for the computer's own machine tree on this
        /// test's thread.
        fn stand_in(tree: &MachineTree) {
            super::super::STAND_IN.with(|it| *it.borrow_mut() = Some(tree.clone()));
        }

        /// A config that names `server` as its server.
        fn naming(server: &str) -> String {
            minimal_toml().replace("https://roomler.ai", server)
        }

        /// A tree under `root` whose config names `server`, with a copy beside
        /// it that names [`COPY`], as an elevated save leaves them: repaired as
        /// one is writing.
        fn sealed_tree(root: &std::path::Path, server: &str) -> MachineTree {
            let tree = waiting_tree(root);
            std::fs::write(tree.config(), naming(server)).unwrap();
            std::fs::write(tree.prev(), naming(COPY)).unwrap();
            crate::machine_tree::repair(&tree, true);
            tree
        }

        /// The server a loader's config names, or its error.
        fn server_of(load: Loader, tree: &MachineTree) -> Result<String> {
            load(&tree.config()).map(|cfg| cfg.server_url)
        }

        /// What the swap hook (`between_check_and_use`) does when it runs: a
        /// config naming `https://b.invalid` is written at the config's path.
        fn written_at_the_path(tree: &MachineTree) {
            let (config, text) = (tree.config(), naming("https://b.invalid"));
            between_check_and_use(move || std::fs::write(&config, text).unwrap());
        }

        /// The case `name`, in a child process of this test binary with one
        /// test thread: a case that sets the swap hook, which is process-wide.
        /// `true` in the child, which runs the case. The parent asks for an
        /// elevated token first, then waits for the child and checks it said
        /// it ran.
        fn in_child(name: &str) -> bool {
            if std::env::var_os(CHILD).is_some() {
                return true;
            }
            if !elevated_or_skip(name) {
                return false;
            }
            let module = module_path!();
            let test = format!(
                "{}::{name}",
                module.split_once("::").map_or(module, |(_, rest)| rest)
            );
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{said}");
            assert!(said.contains(CHECKED), "the child ran the case: {said}");
            false
        }

        /// L1 — each loader opens the machine config once, and loads what it
        /// reads through that open file.
        #[test]
        fn the_machine_config_is_loaded_through_one_open() {
            if !elevated_or_skip("the machine config loaded through one open") {
                return;
            }
            let mut wrong = Vec::new();
            for (name, load) in LOADERS {
                let root = tempfile::tempdir().unwrap();
                let tree = sealed_tree(root.path(), "https://a.invalid");
                stand_in(&tree);
                let (server, opens) = opens_of(&tree.config(), || server_of(load, &tree));
                match server {
                    Ok(server) if server == "https://a.invalid" => {}
                    other => wrong.push(format!("{name}: {other:?}")),
                }
                if opens != 1 {
                    wrong.push(format!("{name}: {opens} opens"));
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// L2 — with no config at the path when a loader opens it,
        /// `load_existing_as_found` loads nothing, and the other two load only
        /// the copy a start would take (`load_machine_copy`), which
        /// `load_as_found` puts in the config's place only where no file is.
        /// Never a file the swap hook writes at the path. (a) No copy; (b) a
        /// copy, and the hook; (c) a copy, and no hook.
        #[test]
        fn with_no_config_at_the_open_only_the_judged_copy_is_loaded() {
            if !in_child("with_no_config_at_the_open_only_the_judged_copy_is_loaded") {
                return;
            }
            let mut wrong = Vec::new();
            for (name, load) in LOADERS {
                let root = tempfile::tempdir().unwrap();
                let tree = waiting_tree(root.path());
                stand_in(&tree);
                written_at_the_path(&tree);
                if let Ok(server) = server_of(load, &tree) {
                    wrong.push(format!("(a) {name}: {server}"));
                }

                let root = tempfile::tempdir().unwrap();
                let tree = sealed_tree(root.path(), "https://a.invalid");
                std::fs::remove_file(tree.config()).unwrap();
                stand_in(&tree);
                written_at_the_path(&tree);
                let got = server_of(load, &tree);
                let want = (name == "load_as_found_without_writing").then_some(COPY);
                if got.as_deref().ok() != want {
                    wrong.push(format!("(b) {name}: {got:?}"));
                }

                let root = tempfile::tempdir().unwrap();
                let tree = sealed_tree(root.path(), "https://a.invalid");
                std::fs::remove_file(tree.config()).unwrap();
                stand_in(&tree);
                let got = server_of(load, &tree);
                let want = (name != "load_existing_as_found").then_some(COPY);
                if got.as_deref().ok() != want {
                    wrong.push(format!("(c) {name}: {got:?}"));
                }
                let file = std::fs::read_to_string(tree.config()).ok();
                if file.as_deref().is_some_and(|text| text.contains(COPY))
                    != (name == "load_as_found")
                {
                    wrong.push(format!("(c) {name}: the config's path holds {file:?}"));
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
            println!("{CHECKED}");
        }

        /// L3 — each loader loads the machine config it judged, read through
        /// the same open file: when the swap hook renames that file and writes
        /// a config naming `https://b.invalid` at its name, what is loaded is
        /// the file that was judged.
        #[test]
        fn the_config_loaded_is_the_file_that_was_judged() {
            if !in_child("the_config_loaded_is_the_file_that_was_judged") {
                return;
            }
            let mut wrong = Vec::new();
            for (name, load) in LOADERS {
                let root = tempfile::tempdir().unwrap();
                let tree = sealed_tree(root.path(), "https://a.invalid");
                stand_in(&tree);
                let (config, text) = (tree.config(), naming("https://b.invalid"));
                between_check_and_use(move || {
                    std::fs::rename(&config, config.with_extension("toml.old")).unwrap();
                    std::fs::write(&config, text).unwrap();
                });
                match server_of(load, &tree) {
                    Ok(server) if server == "https://a.invalid" => {}
                    other => wrong.push(format!("{name}: {other:?}")),
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
            println!("{CHECKED}");
        }

        /// L4 — a control: a machine config that was not the machine's as
        /// found is refused, saying that nothing was sent; once an elevated
        /// save's repair has sealed the tree, it loads.
        #[test]
        fn a_config_that_was_not_the_machines_loads_only_once_sealed() {
            if !elevated_or_skip("a config that was not the machine's, refused") {
                return;
            }
            let mut wrong = Vec::new();
            for (name, load) in LOADERS {
                let root = tempfile::tempdir().unwrap();
                let tree = waiting_tree(root.path());
                std::fs::write(tree.config(), naming("https://a.invalid")).unwrap();
                stand_in(&tree);
                match server_of(load, &tree) {
                    Err(why) if format!("{why:#}").contains("nothing was sent") => {}
                    other => wrong.push(format!("{name}, as found: {other:?}")),
                }
                crate::machine_tree::repair(&tree, true);
                match server_of(load, &tree) {
                    Ok(server) if server == "https://a.invalid" => {}
                    other => wrong.push(format!("{name}, sealed: {other:?}")),
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// L5 — the check's switch. Off, a config that was not the machine's as
        /// found is loaded, with a WARN. On or off, a link at the config's
        /// name, a config this process may not open to read, and one that does
        /// not open for another reason are refused, though the copy beside
        /// each would load. With `writes` on and off.
        #[test]
        fn what_the_check_switch_changes_and_what_it_never_does() {
            use std::os::windows::fs::OpenOptionsExt as _;
            if !elevated_or_skip("the check switch on the machine config's loads") {
                return;
            }
            // As an elevated writer's token holds them: the privileges that
            // override a DACL held but disabled (#3073).
            crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
            let off = Switches {
                check: false,
                ..Switches::ON
            };
            let load = |tree: &MachineTree, switches: Switches, writes: bool| -> Result<String> {
                machine_load_as_found(&tree.config(), tree, switches, writes)?
                    .map(|cfg| cfg.server_url)
                    .ok_or_else(|| anyhow::anyhow!("no config at the open"))
            };
            let mut wrong = Vec::new();
            for writes in [true, false] {
                let root = tempfile::tempdir().unwrap();
                let tree = waiting_tree(root.path());
                std::fs::write(tree.config(), naming("https://a.invalid")).unwrap();
                stand_in(&tree);
                match load(&tree, off, writes) {
                    Ok(server) if server == "https://a.invalid" => {}
                    other => wrong.push(format!("not sealed, {off:?}, writes {writes}: {other:?}")),
                }

                let root = tempfile::tempdir().unwrap();
                let tree = sealed_tree(root.path(), "https://a.invalid");
                let elsewhere = root.path().join("elsewhere.toml");
                std::fs::write(&elsewhere, naming("https://b.invalid")).unwrap();
                std::fs::remove_file(tree.config()).unwrap();
                std::os::windows::fs::symlink_file(&elsewhere, tree.config()).unwrap();
                stand_in(&tree);
                for switches in [Switches::ON, off] {
                    if let Ok(server) = load(&tree, switches, writes) {
                        wrong.push(format!("a link, {switches:?}, writes {writes}: {server}"));
                    }
                }

                let root = tempfile::tempdir().unwrap();
                let tree = sealed_tree(root.path(), "https://a.invalid");
                set_dacl(&tree.config(), "D:P(A;;FA;;;SY)");
                stand_in(&tree);
                for switches in [Switches::ON, off] {
                    if let Ok(server) = load(&tree, switches, writes) {
                        wrong.push(format!(
                            "not readable, {switches:?}, writes {writes}: {server}"
                        ));
                    }
                }

                let root = tempfile::tempdir().unwrap();
                let tree = sealed_tree(root.path(), "https://a.invalid");
                let held = std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(tree.config())
                    .unwrap();
                stand_in(&tree);
                for switches in [Switches::ON, off] {
                    if let Ok(server) = load(&tree, switches, writes) {
                        wrong.push(format!(
                            "not opened, {switches:?}, writes {writes}: {server}"
                        ));
                    }
                }
                drop(held);
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }
    }

    /// #3609 — what an elevated writer (Setup's machine write, `roomlerd enroll
    /// --machine-global`, `roomlerd adopt-enrollment`) folds a new enrollment
    /// into at the machine-global location: only a config that is private to
    /// the computer's administrators once the machine tree is repaired. On
    /// trees made by `machine_tree::test_support`, never the computer's own.
    #[cfg(windows)]
    mod machine_merge_base {
        use super::*;
        use crate::machine_tree::test_support::*;
        use crate::machine_tree::{MachineTree, Switches};

        fn base(tree: &MachineTree) -> MergeBase {
            machine_merge_base(&tree.config(), tree, Switches::ON)
        }

        /// #3666 — `tree` stands in for the computer's own machine tree on
        /// this test's thread: a save or a check at its config takes the
        /// machine path.
        fn stand_in(tree: &MachineTree) {
            super::super::STAND_IN.with(|it| *it.borrow_mut() = Some(tree.clone()));
        }

        /// #3666 — a config with a key this build does not know, which a save
        /// that keeps the outgoing file's keys would carry over.
        fn planted() -> String {
            format!("{}planted_marker = \"planted\"\n", minimal_toml())
        }

        /// #3666 — a config an administrator wrote into a machine folder that
        /// `%ProgramData%` still lets Users add to is never folded into: as
        /// found, before any repair, any account could have put it there.
        #[test]
        fn a_config_in_an_open_machine_folder_is_never_folded() {
            if !elevated_or_skip("a config in an open machine folder, folded") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            std::fs::write(tree.config(), minimal_toml()).unwrap();
            match base(&tree) {
                MergeBase::NotPrivate { reason } => assert!(
                    reason.contains(&tree.folder().display().to_string()),
                    "{reason}"
                ),
                other => panic!("folded: {other:?}"),
            }
        }

        /// #3666 — a writer that folds nothing keeps nothing the folder held:
        /// not the outgoing config as `.prev`, not an old `.prev`, not the
        /// keys this build does not know. Neither the config nor its copy
        /// was the machine's as found, so each is kept aside, holding what it
        /// held, under a name no reader loads.
        #[test]
        fn a_fresh_machine_save_carries_nothing_the_folder_held_into_the_new_config() {
            if !elevated_or_skip("a fresh machine save") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            std::fs::write(tree.config(), planted()).unwrap();
            std::fs::write(tree.prev(), planted()).unwrap();
            stand_in(&tree);
            let cfg = try_load(&tree.config()).unwrap();
            save_fresh(&tree.config(), &cfg).unwrap();
            assert!(!tree.prev().exists(), "no .prev is kept");
            let written = std::fs::read_to_string(tree.config()).unwrap();
            assert!(!written.contains("planted"), "{written}");
            assert_eq!(crate::machine_tree::check(&tree), Ok(()));
            for name in [CONFIG_ASIDE, SET_ASIDE] {
                assert_eq!(
                    std::fs::read_to_string(tree.folder().join(name)).ok(),
                    Some(planted()),
                    "{name} holds what the folder held"
                );
            }
        }

        fn other_account() -> String {
            local_guest().unwrap_or_else(|| USERS.to_string())
        }

        /// What a save keeps of the file it replaces at the machine location,
        /// the keys this build does not know, it keeps only from a file that
        /// SYSTEM and Administrators alone may change: from one another account
        /// owns, nothing. Elsewhere nothing changes.
        #[test]
        fn a_machine_save_keeps_no_key_from_a_file_another_account_owns() {
            if !elevated_or_skip("the keys a machine save keeps") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            let path = tree.config();
            std::fs::write(&path, format!("{}future_switch = true\n", minimal_toml())).unwrap();
            crate::machine_tree::repair(&tree, false);
            let cfg = try_load(&path).unwrap();
            let kept = serialise_for(&path, &path, &cfg, true).unwrap();
            assert!(kept.contains("future_switch"), "a private file's: {kept}");

            assert!(icacls(
                &path,
                &["/setowner", &format!("*{}", other_account())]
            ));
            let dropped = serialise_for(&path, &path, &cfg, true).unwrap();
            assert!(!dropped.contains("future_switch"), "{dropped}");
            let elsewhere = serialise_for(&path, &path, &cfg, false).unwrap();
            assert!(elsewhere.contains("future_switch"), "{elsewhere}");
        }

        /// A config another account owns is never folded into: what it
        /// holds may be that account's choice. The reason names it.
        #[test]
        fn a_machine_config_another_account_owns_is_never_folded() {
            if !elevated_or_skip("a machine config another account owns, folded") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            std::fs::write(tree.config(), minimal_toml()).unwrap();
            assert!(icacls(
                &tree.config(),
                &["/setowner", &format!("*{}", other_account())]
            ));
            match base(&tree) {
                MergeBase::NotPrivate { reason } => assert!(
                    reason.contains(&format!("{} is owned by", tree.config().display())),
                    "{reason}"
                ),
                other => panic!("folded: {other:?}"),
            }
        }

        /// The same for a config in a machine folder another account owns (a
        /// person's daemon made it to stage files): that account may have put
        /// any file there, whoever owns the file.
        #[test]
        fn a_machine_config_in_a_folder_another_account_owns_is_never_folded() {
            if !elevated_or_skip("a machine folder another account owns, folded") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            assert!(icacls(
                tree.folder(),
                &["/setowner", &format!("*{}", other_account())]
            ));
            std::fs::write(tree.config(), minimal_toml()).unwrap();
            match base(&tree) {
                MergeBase::NotPrivate { reason } => assert!(
                    reason.contains(&format!("{} is owned by", tree.folder().display())),
                    "{reason}"
                ),
                other => panic!("folded: {other:?}"),
            }
        }

        /// A config of an administrator's that an administrator's own entry
        /// on its folder reaches (Explorer's prompt, its usual case) is
        /// repaired first, and then folded: the device's settings carry over.
        /// #3666 — one that another account's entry reaches is not folded:
        /// that account could have chosen what it holds.
        #[test]
        fn a_drifted_machine_config_is_folded_once_repaired() {
            if !elevated_or_skip("a drifted machine config, folded") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = unsealed_tree(root.path());
            std::fs::write(tree.config(), minimal_toml()).unwrap();
            crate::machine_tree::repair(&tree, true);
            let me = me();
            // Inheritance on, so the folder's entry reaches the config.
            assert!(icacls(&tree.config(), &["/inheritance:e"]));
            assert!(icacls(
                tree.folder(),
                &["/grant", &format!("*{me}:(OI)(CI)F")]
            ));
            match base(&tree) {
                MergeBase::Loaded(cfg) => assert_eq!(cfg.machine_name, "devbox"),
                other => panic!("{other:?}"),
            }
            let config = sddl(&tree.config());
            assert!(sealed(&config, false), "repaired before the fold: {config}");
            assert!(icacls(&tree.config(), &["/inheritance:e"]));
            assert!(icacls(
                tree.folder(),
                &["/grant", "*S-1-5-32-546:(OI)(CI)F"]
            ));
            assert!(
                names(&sddl(&tree.config()), GUESTS),
                "it reaches the config"
            );
            match base(&tree) {
                MergeBase::NotPrivate { reason } => assert!(
                    reason.contains(&tree.folder().display().to_string()),
                    "{reason}"
                ),
                other => panic!("folded: {other:?}"),
            }
        }

        /// A config that does not load is recovered from its last good copy
        /// only when that copy is private too.
        #[test]
        fn a_damaged_machine_config_recovers_only_from_a_private_previous_copy() {
            if !elevated_or_skip("a damaged machine config's recovery") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = enrolled_tree(root.path());
            std::fs::write(tree.config(), "overlay_enabled = ture\n").unwrap();
            std::fs::write(tree.prev(), minimal_toml()).unwrap();
            match base(&tree) {
                MergeBase::Unreadable { recovered, .. } => assert!(
                    recovered.is_some_and(|c| c.machine_name == "devbox"),
                    "a private copy is recovered from"
                ),
                other => panic!("{other:?}"),
            }
            assert!(icacls(
                &tree.prev(),
                &["/setowner", &format!("*{}", other_account())]
            ));
            match base(&tree) {
                MergeBase::Unreadable { recovered, .. } => assert!(
                    recovered.is_none(),
                    "a copy another account owns is never recovered from"
                ),
                other => panic!("{other:?}"),
            }
        }

        /// #4453 — what an elevated save finds at the machine path, beside the
        /// copy (`.prev`): the cases a start and the save take or refuse alike
        /// ([`an_elevated_save_takes_the_copy_only_where_a_start_takes_it`]).
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Beside {
            /// A config that loads, beside a copy that inherits, from the
            /// parent through the folder, an entry giving Users write.
            ConfigThatLoads,
            /// No config, beside a copy a start restores (#4176).
            NoConfigACopyAStartRestores,
            /// No config, beside a copy that inherits, with the folder, an
            /// entry giving Users write: a start does not restore it.
            NoConfigACopyAStartRefuses,
            /// From here on, a config that does not load, beside: a copy as an
            /// elevated save leaves it.
            SealedCopy,
            /// A copy that inherits, from an inherit-only entry of the folder's
            /// own, an entry giving an administrator's own account (this
            /// elevated process's) write.
            CopyInheritsAnAdministratorsWrite,
            /// A copy that inherits, from the parent through the folder, an
            /// entry giving Users write that applies to neither of them: the
            /// parent, the folder, the config and the keys were closed as found.
            CopyInheritsWrite,
            /// A copy that inherits an entry giving Users write from an
            /// inherit-only entry of the folder's own.
            CopyInheritsWriteFromTheFolder,
            /// A copy another account owns.
            CopyAnotherAccountOwns,
        }

        /// What a start runs on.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Runs {
            TheConfig,
            TheCopy,
            /// No machine config: the host waits, or the worker's load fails.
            Nothing,
        }

        /// What an elevated save's merge base folds the enrollment into.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Folds {
            /// No config there: a fresh config, whatever the copy holds.
            Absent,
            TheConfig,
            /// A config that does not load, recovered from its copy.
            TheCopy,
            /// A config that does not load, and no copy taken: a fresh config.
            NothingRecovered,
            /// A config that is set aside.
            NotPrivate,
        }

        impl Beside {
            const ALL: [Beside; 8] = [
                Beside::ConfigThatLoads,
                Beside::NoConfigACopyAStartRestores,
                Beside::NoConfigACopyAStartRefuses,
                Beside::SealedCopy,
                Beside::CopyInheritsAnAdministratorsWrite,
                Beside::CopyInheritsWrite,
                Beside::CopyInheritsWriteFromTheFolder,
                Beside::CopyAnotherAccountOwns,
            ];

            /// What a start runs on, and what the save folds into. Beside a
            /// config that does not load, they take or refuse the same copy.
            fn want(self) -> (Runs, Folds) {
                match self {
                    Beside::ConfigThatLoads => (Runs::TheConfig, Folds::TheConfig),
                    Beside::NoConfigACopyAStartRestores => (Runs::TheCopy, Folds::Absent),
                    Beside::NoConfigACopyAStartRefuses => (Runs::Nothing, Folds::Absent),
                    Beside::SealedCopy | Beside::CopyInheritsAnAdministratorsWrite => {
                        (Runs::TheCopy, Folds::TheCopy)
                    }
                    Beside::CopyInheritsWrite
                    | Beside::CopyInheritsWriteFromTheFolder
                    | Beside::CopyAnotherAccountOwns => (Runs::Nothing, Folds::NothingRecovered),
                }
            }

            /// Whether the save says, in one line, that the copy is not taken
            /// because it was not the machine's as found.
            fn said(self) -> bool {
                matches!(
                    self,
                    Beside::CopyInheritsWrite | Beside::CopyInheritsWriteFromTheFolder
                )
            }
        }

        const THE_CONFIG: &str = "the config";
        const THE_COPY: &str = "the copy";
        /// The save's line for a copy it does not take by the as-found rule.
        const NOT_TAKEN: &str = "the copy beside it is not taken";

        /// An enrolled config named `name` (its `machine_name`), as text.
        fn enrolled(name: &str) -> String {
            let mut cfg = test_fixture();
            cfg.machine_name = name.into();
            toml::to_string(&cfg).unwrap()
        }

        /// A machine tree under `root` shaped as `case` says, from
        /// `machine_tree::test_support`'s trees. The texts are written into
        /// the files those made, so each keeps its owner and DACL.
        fn tree_beside(root: &std::path::Path, case: Beside) -> MachineTree {
            let tree = match case {
                Beside::NoConfigACopyAStartRestores => {
                    missing_config(root, MissingConfig::Restorable)
                }
                Beside::NoConfigACopyAStartRefuses => {
                    missing_config(root, MissingConfig::WriteOnTheParentWithoutReplace)
                }
                Beside::ConfigThatLoads | Beside::CopyInheritsWrite => {
                    config_present(root, ConfigPresent::CopyInheritsWrite)
                }
                _ => config_present(root, ConfigPresent::Sealed),
            };
            std::fs::write(tree.prev(), enrolled(THE_COPY)).unwrap();
            match case {
                Beside::NoConfigACopyAStartRestores | Beside::NoConfigACopyAStartRefuses => {}
                Beside::ConfigThatLoads => {
                    std::fs::write(tree.config(), enrolled(THE_CONFIG)).unwrap()
                }
                _ => std::fs::write(tree.config(), "agent_token = \"broken\n").unwrap(),
            }
            match case {
                Beside::CopyInheritsAnAdministratorsWrite => inherits_from_the_folder(&tree, &me()),
                Beside::CopyInheritsWriteFromTheFolder => inherits_from_the_folder(&tree, USERS),
                Beside::CopyAnotherAccountOwns => assert!(icacls(
                    &tree.prev(),
                    &["/setowner", &format!("*{}", other_account())]
                )),
                _ => {}
            }
            tree
        }

        /// The folder given an inherit-only entry of its own that gives `sid`
        /// write on the files it holds, and the copy set to inherit all it
        /// holds.
        fn inherits_from_the_folder(tree: &MachineTree, sid: &str) {
            assert!(icacls(
                tree.folder(),
                &["/grant", &format!("*{sid}:(OI)(IO)(W)")]
            ));
            assert!(icacls(&tree.prev(), &["/reset"]), "the copy inherits");
        }

        /// What a start runs on in `tree`: the service host's question at its
        /// tick, then the SYSTEM worker's ladder's at its start (each the
        /// repair, then the check); with no config, the copy a start restores
        /// (#4176); then the worker's load.
        fn a_start(tree: &MachineTree) -> Runs {
            use crate::machine_tree::{Refusal, private_machine_config};
            stand_in(tree);
            let _host_tick = private_machine_config(tree, Switches::ON);
            let starts = match private_machine_config(tree, Switches::ON) {
                Ok(()) => true,
                Err(Refusal::Absent) => previous_copy(&tree.config()) == PreviousCopy::Enrolled,
                Err(Refusal::NotPrivate(_)) => false,
            };
            match starts.then(|| load(&tree.config())) {
                Some(Ok(cfg)) if cfg.machine_name == THE_CONFIG => Runs::TheConfig,
                Some(Ok(cfg)) if cfg.machine_name == THE_COPY => Runs::TheCopy,
                Some(Ok(cfg)) => panic!("a start ran {}", cfg.machine_name),
                Some(Err(_)) | None => Runs::Nothing,
            }
        }

        /// What an elevated save in `tree` folds into: its merge base.
        fn a_save(tree: &MachineTree) -> Folds {
            match base(tree) {
                MergeBase::Absent => Folds::Absent,
                MergeBase::Loaded(cfg) if cfg.machine_name == THE_CONFIG => Folds::TheConfig,
                MergeBase::Unreadable {
                    recovered: Some(cfg),
                    ..
                } if cfg.machine_name == THE_COPY => Folds::TheCopy,
                MergeBase::Unreadable {
                    recovered: None, ..
                } => Folds::NothingRecovered,
                MergeBase::NotPrivate { .. } => Folds::NotPrivate,
                other => panic!("{other:?}"),
            }
        }

        /// #4453 — an elevated save whose machine config does not load takes
        /// the copy beside it only where a start takes it, and says in one
        /// line when the copy was not the machine's as found. Each case is
        /// built twice, alike: one tree for a start, one for the save. Beside
        /// a config that loads, and with no config (a start restores the copy,
        /// a save writes a fresh config, #4176), the save is as before.
        #[test]
        fn an_elevated_save_takes_the_copy_only_where_a_start_takes_it() {
            if !elevated_or_skip("an elevated save beside a copy") {
                return;
            }
            let mut wrong = Vec::new();
            for case in Beside::ALL {
                let root = tempfile::tempdir().unwrap();
                let runs = a_start(&tree_beside(root.path(), case));
                let root = tempfile::tempdir().unwrap();
                let tree = tree_beside(root.path(), case);
                let (said, guard) = captured();
                let folds = a_save(&tree);
                drop(guard);
                if (runs, folds) != case.want() {
                    wrong.push(format!(
                        "{case:?}: a start runs {runs:?} and the save folds into {folds:?}, \
                         want {:?}",
                        case.want()
                    ));
                }
                let lines = said.text().matches(NOT_TAKEN).count();
                if lines != usize::from(case.said()) {
                    wrong.push(format!("{case:?}: {lines} lines say the copy is not taken"));
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// #4453 — the name beside it that a `.prev` a start would not take is
        /// set aside under. No reader loads it.
        const SET_ASIDE: &str = "config.toml.prev.set-aside";

        /// Where the copy a start refuses is in `tree` once a save has run: set
        /// aside with what it held, and no longer at its name.
        fn set_aside_in(tree: &MachineTree, case: Beside, wrong: &mut Vec<String>) {
            let aside = tree.folder().join(SET_ASIDE);
            if tree.prev().exists() {
                wrong.push(format!(
                    "{case:?}: the copy a start refuses is still at its name"
                ));
            } else if std::fs::read_to_string(&aside).ok() != Some(enrolled(THE_COPY)) {
                wrong.push(format!(
                    "{case:?}: the copy a start refuses is not at {SET_ASIDE}"
                ));
            }
        }

        /// #4453 — an elevated save's read of its merge base sets aside a
        /// `.prev` that a start would not take, beside a config that loads and
        /// beside one that does not.
        #[test]
        fn an_elevated_saves_read_sets_aside_a_copy_a_start_refuses() {
            if !elevated_or_skip("an elevated save's read beside a copy a start refuses") {
                return;
            }
            let mut wrong = Vec::new();
            for case in [
                Beside::ConfigThatLoads,
                Beside::CopyInheritsWrite,
                Beside::CopyInheritsWriteFromTheFolder,
            ] {
                let root = tempfile::tempdir().unwrap();
                let tree = tree_beside(root.path(), case);
                let _ = base(&tree);
                set_aside_in(&tree, case, &mut wrong);
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// #4453 — an elevated save that stops with its config not written has
        /// set aside a `.prev` that a start would not take: beside a config
        /// that loads, beside one that does not load, and, writing a fresh
        /// config, with no config. The save's own temp file cannot be made: a
        /// folder that holds a file has its name.
        #[test]
        fn an_elevated_save_that_stops_sets_aside_a_copy_a_start_refuses() {
            if !elevated_or_skip("an elevated save that stops, beside a copy a start refuses") {
                return;
            }
            let mut wrong = Vec::new();
            for case in [
                Beside::ConfigThatLoads,
                Beside::CopyInheritsWrite,
                Beside::NoConfigACopyAStartRefuses,
            ] {
                let root = tempfile::tempdir().unwrap();
                let tree = tree_beside(root.path(), case);
                stand_in(&tree);
                let temp = tree
                    .config()
                    .with_extension(format!("toml.tmp.{}", std::process::id()));
                std::fs::create_dir(&temp).unwrap();
                std::fs::write(temp.join("held"), "").unwrap();
                let mut cfg = test_fixture();
                cfg.machine_name = "the save".into();
                let saved = match case {
                    Beside::NoConfigACopyAStartRefuses => save_fresh(&tree.config(), &cfg),
                    _ => save(&tree.config(), &cfg),
                };
                if saved.is_ok() {
                    wrong.push(format!("{case:?}: the save did not stop"));
                }
                set_aside_in(&tree, case, &mut wrong);
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// At the machine-global location, an elevated save folds an
        /// enrollment only into the config file it judged, read through the
        /// same open file: the config is opened once, with each switch on or
        /// off. The repair's own open, which may change the file's owner and
        /// DACL, is not one of them.
        #[test]
        fn an_elevated_save_reads_the_config_it_judged_through_one_open() {
            if !elevated_or_skip("an elevated save's one open of its config") {
                return;
            }
            let mut wrong = Vec::new();
            for switches in [
                Switches::ON,
                Switches {
                    repair: false,
                    ..Switches::ON
                },
                Switches {
                    check: false,
                    ..Switches::ON
                },
                Switches {
                    repair: false,
                    check: false,
                    held: false,
                },
            ] {
                let root = tempfile::tempdir().unwrap();
                let tree = config_present(root.path(), ConfigPresent::Sealed);
                let (got, opens) = opens_of(&tree.config(), || {
                    machine_merge_base(&tree.config(), &tree, switches)
                });
                match got {
                    MergeBase::Loaded(cfg) if cfg.machine_name == "host" => {}
                    other => wrong.push(format!("{switches:?}: {other:?}")),
                }
                if opens != 1 {
                    wrong.push(format!("{switches:?}: {opens} opens"));
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// A machine config this process may not read is denied: nothing is
        /// decided about it, and its owner and DACL stay as they are.
        #[test]
        fn a_machine_config_this_process_may_not_read_is_denied() {
            if !elevated_or_skip("a machine config this process may not read") {
                return;
            }
            // As an elevated writer's token holds them: the privileges that
            // override a DACL held but disabled (#3073).
            crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
            let root = tempfile::tempdir().unwrap();
            let tree = config_present(root.path(), ConfigPresent::Sealed);
            set_dacl(&tree.config(), "D:P(A;;FA;;;SY)");
            let as_set = sddl(&tree.config());
            match base(&tree) {
                MergeBase::Denied { .. } => {}
                other => panic!("{other:?}"),
            }
            assert_eq!(sddl(&tree.config()), as_set);
        }

        /// A machine config that does not open is still judged: here a handle
        /// with no read sharing holds it for the whole call. With the check on
        /// it is refused (`NotPrivate`); with the check off it is a config that
        /// does not load (`Unreadable`).
        #[test]
        fn a_machine_config_that_does_not_open_is_still_judged() {
            use std::os::windows::fs::OpenOptionsExt as _;
            if !elevated_or_skip("a machine config that does not open") {
                return;
            }
            let mut wrong = Vec::new();
            for switches in [
                Switches::ON,
                Switches {
                    check: false,
                    ..Switches::ON
                },
            ] {
                let root = tempfile::tempdir().unwrap();
                let tree = config_present(root.path(), ConfigPresent::Sealed);
                let held = std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(tree.config())
                    .unwrap();
                let got = machine_merge_base(&tree.config(), &tree, switches);
                drop(held);
                let as_wanted = if switches.check {
                    matches!(got, MergeBase::NotPrivate { .. })
                } else {
                    matches!(got, MergeBase::Unreadable { .. })
                };
                if !as_wanted {
                    wrong.push(format!("{switches:?}: {got:?}"));
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// At the machine-global location only a file of the machine folder
        /// itself is folded into: a config in a folder below it is set aside.
        #[test]
        fn a_path_below_the_machine_folder_is_never_folded() {
            if !elevated_or_skip("a config below the machine folder") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = config_present(root.path(), ConfigPresent::Sealed);
            let below = tree.folder().join("below");
            std::fs::create_dir(&below).unwrap();
            let path = below.join("config.toml");
            std::fs::write(&path, minimal_toml()).unwrap();
            match machine_merge_base(&path, &tree, Switches::ON) {
                MergeBase::NotPrivate { reason } => {
                    assert_eq!(reason, "it is not a file of the machine folder itself")
                }
                other => panic!("folded: {other:?}"),
            }
        }

        /// The key file the trees of `machine_tree::test_support` hold in the
        /// keys folder, and what it holds.
        const KEY: &str = "66f0c0ffee00000000000a01.json";
        const KEY_TEXT: &str = r#"{"version":1}"#;
        /// The name in the machine folder a config that was not the machine's
        /// as found is kept aside under. No reader loads it.
        const CONFIG_ASIDE: &str = "config.toml.set-aside";
        /// What a line says of a key file or a config that was not the
        /// machine's as found, with the check switched off.
        const LEFT_WITH_THE_CHECK_OFF: &str =
            "ROOMLERD_MACHINE_TREE_CHECK=0, so it is left where it is";

        /// The name in the machine folder the key file `name` is kept aside
        /// under. No reader loads it.
        fn key_aside(tree: &MachineTree, name: &str) -> std::path::PathBuf {
            tree.folder().join(format!("peer-auth.{name}.set-aside"))
        }

        /// The names in `tree`'s machine folder that something is kept aside
        /// under.
        fn kept_aside(tree: &MachineTree) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(tree.folder())
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".set-aside"))
                .collect();
            names.sort();
            names
        }

        /// Lines of `text` that hold `words` and name `path` in their `path`
        /// field.
        fn lines_naming(text: &str, words: &str, path: &std::path::Path) -> usize {
            let field = format!("path={} ", path.display());
            text.lines()
                .filter(|line| line.contains(words) && line.contains(&field))
                .count()
        }

        /// An elevated save that keeps nothing of the config it found keeps
        /// aside a key file that was not the machine's as found: the folder it
        /// is in let Users add to it. The key file is moved to
        /// `peer-auth.<name>.set-aside` in the machine folder, holding what it
        /// held, and the tree the save leaves passes the check.
        #[test]
        fn a_fresh_machine_save_keeps_aside_a_key_file_it_did_not_judge() {
            if !elevated_or_skip("a fresh machine save beside a key file") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = unsealed_tree(root.path());
            stand_in(&tree);
            save_fresh(&tree.config(), &test_fixture()).unwrap();
            assert!(
                tree.keys().join(KEY).symlink_metadata().is_err(),
                "the key file is not at its name"
            );
            assert_eq!(
                std::fs::read_to_string(key_aside(&tree, KEY))
                    .ok()
                    .as_deref(),
                Some(KEY_TEXT)
            );
            assert_eq!(crate::machine_tree::check(&tree), Ok(()));
        }

        /// An elevated writer's merge base keeps aside a key file that was not
        /// the machine's as found, beside a config it folds into: the key
        /// file's entries let Users write to it.
        #[test]
        fn a_fold_keeps_aside_a_key_file_that_was_not_the_machines_as_found() {
            if !elevated_or_skip("a fold beside a key file Users may write") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = config_present(root.path(), ConfigPresent::KeyFileInheritsWrite);
            match base(&tree) {
                MergeBase::Loaded(cfg) => assert_eq!(cfg.machine_name, "host"),
                other => panic!("{other:?}"),
            }
            assert!(
                tree.keys().join(KEY).symlink_metadata().is_err(),
                "the key file is not at its name"
            );
            assert_eq!(
                std::fs::read_to_string(key_aside(&tree, KEY))
                    .ok()
                    .as_deref(),
                Some(KEY_TEXT)
            );
            assert_eq!(crate::machine_tree::check(&tree), Ok(()));
        }

        /// A save keeps aside a copy (`.prev`) that was not the machine's as
        /// found, though its own owner and entries are as an elevated save
        /// leaves them: the folder it is in let Users add to it.
        #[test]
        fn a_save_keeps_aside_a_copy_it_did_not_judge() {
            if !elevated_or_skip("a save beside a copy in an open folder") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::CopyInAnOpenFolder);
            let copy = std::fs::read(tree.prev()).unwrap();
            stand_in(&tree);
            save(&tree.config(), &test_fixture()).unwrap();
            assert!(
                tree.prev().symlink_metadata().is_err(),
                "the copy is not at its name"
            );
            assert_eq!(
                std::fs::read(tree.folder().join(SET_ASIDE)).ok(),
                Some(copy)
            );
            assert_eq!(crate::machine_tree::check(&tree), Ok(()));
        }

        /// A save that cannot keep aside a copy that was not the machine's as
        /// found (every name it is kept aside under is in use) stops, names
        /// the copy, and leaves the parent, the folder and the copy as it
        /// found them: their owners and entries, and what the copy holds. No
        /// config is written.
        #[test]
        fn a_save_that_cannot_keep_aside_what_it_did_not_judge_stops_and_leaves_the_tree_as_it_was()
        {
            if !elevated_or_skip("a save that cannot keep a copy aside") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::CopyInAnOpenFolder);
            for n in 0..10 {
                let name = match n {
                    0 => SET_ASIDE.to_string(),
                    n => format!("{SET_ASIDE}-{n}"),
                };
                std::fs::write(tree.folder().join(name), "in use").unwrap();
            }
            let copy = std::fs::read(tree.prev()).unwrap();
            let found = [sddl(tree.parent()), sddl(tree.folder()), sddl(&tree.prev())];
            stand_in(&tree);
            let why = save_fresh(&tree.config(), &test_fixture()).expect_err("the save stops");
            assert!(
                format!("{why:#}").contains(&tree.prev().display().to_string()),
                "it names the copy: {why:#}"
            );
            assert_eq!(
                [sddl(tree.parent()), sddl(tree.folder()), sddl(&tree.prev())],
                found,
                "the owners and entries as found"
            );
            assert_eq!(std::fs::read(tree.prev()).unwrap(), copy);
            assert!(
                tree.config().symlink_metadata().is_err(),
                "no config is written"
            );
        }

        /// A config an elevated writer's merge base refuses as found is kept
        /// aside as `config.toml.set-aside`, holding what it held: its name is
        /// free for the fresh config the writer writes in its place.
        #[test]
        fn a_config_that_was_not_the_machines_as_found_is_kept_aside() {
            if !elevated_or_skip("a config refused as found, kept aside") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            std::fs::write(tree.config(), minimal_toml()).unwrap();
            match base(&tree) {
                MergeBase::NotPrivate { .. } => {}
                other => panic!("folded: {other:?}"),
            }
            assert!(
                tree.config().symlink_metadata().is_err(),
                "the config is not at its name"
            );
            assert_eq!(
                std::fs::read_to_string(tree.folder().join(CONFIG_ASIDE)).ok(),
                Some(minimal_toml())
            );
        }

        /// A fold into a tree an elevated save left keeps nothing aside: the
        /// copy and the key file stay at their names, and the key file holds
        /// what it held.
        #[test]
        fn a_fold_into_a_sealed_tree_keeps_aside_nothing() {
            if !elevated_or_skip("a fold into a sealed tree") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = config_present(root.path(), ConfigPresent::Sealed);
            let staging = tree.folder().join("staging");
            std::fs::create_dir(&staging).unwrap();
            std::fs::write(staging.join("received.bin"), b"r").unwrap();
            let entries = [
                tree.parent().to_path_buf(),
                tree.folder().to_path_buf(),
                tree.keys(),
                tree.config(),
                tree.prev(),
                tree.keys().join(KEY),
                staging.clone(),
                staging.join("received.bin"),
            ];
            let found = sddls("K1-before", &entries);
            match base(&tree) {
                MergeBase::Loaded(cfg) => assert_eq!(cfg.machine_name, "host"),
                other => panic!("{other:?}"),
            }
            assert_eq!(kept_aside(&tree), Vec::<String>::new());
            assert!(tree.prev().exists(), "the copy stays at its name");
            assert_eq!(
                std::fs::read_to_string(tree.keys().join(KEY)).unwrap(),
                KEY_TEXT
            );
            assert_eq!(
                sddls("K1-after", &entries),
                found,
                "every owner and entry as it was"
            );
        }

        /// Each entry's owner and DACL in SDDL, printed for the measurements.
        fn sddls(cell: &str, entries: &[PathBuf]) -> Vec<String> {
            entries
                .iter()
                .map(|entry| {
                    let got = sddl(entry);
                    println!("SDDL {cell} {} {got}", entry.display());
                    got
                })
                .collect()
        }

        /// A waiting host's tree under `root` with `staging\` holding a file,
        /// made by this process: the tree, and the parent, the folder,
        /// `staging\` and the file.
        fn waiting_with_staging(root: &std::path::Path) -> (MachineTree, Vec<PathBuf>) {
            let tree = waiting_tree(root);
            let staging = tree.folder().join("staging");
            std::fs::create_dir(&staging).unwrap();
            std::fs::write(staging.join("received.bin"), b"r").unwrap();
            let entries = vec![
                tree.parent().to_path_buf(),
                tree.folder().to_path_buf(),
                staging.clone(),
                staging.join("received.bin"),
            ];
            (tree, entries)
        }

        /// A fresh save on a waiting host's tree leaves the parent, the folder
        /// and what the folder holds as the repair alone leaves a twin tree.
        #[test]
        fn a_fresh_save_on_a_waiting_tree_ends_as_the_repair_alone_leaves_it() {
            if !elevated_or_skip("a fresh save on a waiting tree, beside the repair alone") {
                return;
            }
            let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (a, entries_a) = waiting_with_staging(root_a.path());
            let (b, entries_b) = waiting_with_staging(root_b.path());
            stand_in(&a);
            save_fresh(&a.config(), &test_fixture()).unwrap();
            crate::machine_tree::repair(&b, true);
            assert_eq!(
                sddls("M-b1-save", &entries_a),
                sddls("M-b1-repair", &entries_b)
            );
            assert_eq!(crate::machine_tree::check(&a), Ok(()));
        }

        /// The same under a parent with an entry of its own that lets Guests
        /// change it: the save cuts that entry as the repair alone does.
        #[test]
        fn a_fresh_save_under_an_open_parent_ends_as_the_repair_alone_leaves_it() {
            if !elevated_or_skip("a fresh save under an open parent, beside the repair alone") {
                return;
            }
            let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (a, entries_a) = waiting_with_staging(root_a.path());
            let (b, entries_b) = waiting_with_staging(root_b.path());
            for tree in [&a, &b] {
                set_own_entries(tree.parent(), "D:(A;OICI;0x1301bf;;;BG)");
            }
            stand_in(&a);
            save_fresh(&a.config(), &test_fixture()).unwrap();
            crate::machine_tree::repair(&b, true);
            assert_eq!(
                sddls("M-b2-save", &entries_a),
                sddls("M-b2-repair", &entries_b)
            );
        }

        /// An elevated writer's take of a parent and a machine folder that
        /// Guests own leaves them, and what the folder holds, as the two takes
        /// alone leave a twin tree.
        #[test]
        fn taking_a_tree_another_owner_made_ends_as_the_takes_alone_leave_it() {
            if !elevated_or_skip("a take of a tree Guests own, beside the takes alone") {
                return;
            }
            let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (a, entries_a) = waiting_with_staging(root_a.path());
            let (b, entries_b) = waiting_with_staging(root_b.path());
            for tree in [&a, &b] {
                for dir in [tree.parent(), tree.folder()] {
                    assert!(icacls(dir, &["/setowner", &format!("*{GUESTS}")]));
                }
            }
            stand_in(&a);
            assert_eq!(take_machine_folder(&a.config()), Ok(true));
            assert_eq!(crate::machine_tree::adopt_machine_parent(&b), Ok(true));
            assert_eq!(crate::machine_tree::adopt_machine_folder(&b), Ok(true));
            assert_eq!(
                sddls("M-b3-take", &entries_a),
                sddls("M-b3-takes", &entries_b)
            );
        }

        /// A save that stops, under a parent with an entry of its own that lets
        /// Guests delete what it holds, leaves the parent, the folder and the
        /// copy with exactly the owners and entries they had.
        #[test]
        fn a_save_that_stops_writes_back_an_open_parent_and_its_folder_as_found() {
            if !elevated_or_skip("a save that stops under an open parent") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::CopyInAnOpenFolder);
            set_own_entries(tree.parent(), "D:(A;;0x40;;;BG)");
            for n in 0..10 {
                let name = match n {
                    0 => SET_ASIDE.to_string(),
                    n => format!("{SET_ASIDE}-{n}"),
                };
                std::fs::write(tree.folder().join(name), "in use").unwrap();
            }
            let entries = [
                tree.parent().to_path_buf(),
                tree.folder().to_path_buf(),
                tree.prev(),
            ];
            let found = sddls("M-c-before", &entries);
            stand_in(&tree);
            let why = save_fresh(&tree.config(), &test_fixture()).expect_err("the save stops");
            assert!(
                format!("{why:#}").contains(&tree.prev().display().to_string()),
                "it names the copy: {why:#}"
            );
            assert_eq!(
                sddls("M-c-after", &entries),
                found,
                "the owners and entries as found"
            );
            assert!(
                tree.config().symlink_metadata().is_err(),
                "no config is written"
            );
        }

        /// A fresh save on a waiting host's tree, which holds no config, no
        /// copy and no key file, keeps nothing aside, and the tree it leaves
        /// passes the check.
        #[test]
        fn a_fresh_save_on_a_waiting_tree_keeps_aside_nothing() {
            if !elevated_or_skip("a fresh save on a waiting tree") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            stand_in(&tree);
            save_fresh(&tree.config(), &test_fixture()).unwrap();
            assert_eq!(kept_aside(&tree), Vec::<String>::new());
            assert_eq!(crate::machine_tree::check(&tree), Ok(()));
        }

        /// With the check switched off (`ROOMLERD_MACHINE_TREE_CHECK=0`), an
        /// elevated writer's merge base still keeps aside a copy a start would
        /// not take. A key file and a config that were not the machine's as
        /// found stay at their names, and one line names each.
        #[test]
        fn with_the_check_off_the_copy_is_kept_aside_and_a_key_file_and_the_config_are_said() {
            if !elevated_or_skip("the check switched off, beside what was not the machine's") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = unsealed_tree(root.path());
            std::fs::write(tree.config(), minimal_toml()).unwrap();
            // A copy a start does not take.
            inherits_from_the_folder(&tree, USERS);
            let copy = std::fs::read(tree.prev()).unwrap();
            let key = tree.keys().join(KEY);
            let (said, guard) = captured();
            let got = machine_merge_base(
                &tree.config(),
                &tree,
                Switches {
                    check: false,
                    ..Switches::ON
                },
            );
            drop(guard);
            match got {
                MergeBase::Loaded(_) => {}
                other => panic!("{other:?}"),
            }
            let aside = tree.folder().join(SET_ASIDE);
            assert!(
                tree.prev().symlink_metadata().is_err(),
                "the copy is not at its name"
            );
            assert_eq!(std::fs::read(&aside).ok(), Some(copy));
            assert_eq!(std::fs::read_to_string(&key).unwrap(), KEY_TEXT);
            assert_eq!(
                std::fs::read_to_string(tree.config()).unwrap(),
                minimal_toml()
            );
            let text = said.text();
            let lines = [
                lines_naming(&text, "that a start would not take is set aside", &aside),
                lines_naming(&text, LEFT_WITH_THE_CHECK_OFF, &key),
                lines_naming(&text, LEFT_WITH_THE_CHECK_OFF, &tree.config()),
            ];
            assert_eq!(lines, [1, 1, 1], "one line names each:\n{text}");
        }

        /// The take of a tree Guests own, where `%ProgramData%` gives the
        /// creator of what is made in it full control: after the take, the
        /// machine folder holds no entry for the account that made it, and no
        /// creator's entry, whether the take held the tree or the two takes
        /// ran alone; the two trees are alike, and a save then leaves them
        /// alike.
        #[test]
        fn taking_a_tree_another_owner_made_under_a_creator_owner_entry_ends_as_the_takes_alone_leave_it()
         {
            if !elevated_or_skip("a take under a creator owner entry, beside the takes alone") {
                return;
            }
            let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (a, entries_a) = waiting_with_staging(root_a.path());
            let (b, entries_b) = waiting_with_staging(root_b.path());
            for (root, tree) in [(root_a.path(), &a), (root_b.path(), &b)] {
                set_dacl(
                    &root.join("ProgramData"),
                    "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICIIO;FA;;;CO)(A;OICI;0x1200a9;;;BU)\
                     (A;CI;0x116;;;BU)",
                );
                for dir in [tree.parent(), tree.folder()] {
                    assert!(icacls(dir, &["/setowner", &format!("*{GUESTS}")]));
                }
            }
            stand_in(&a);
            assert_eq!(take_machine_folder(&a.config()), Ok(true));
            assert_eq!(crate::machine_tree::adopt_machine_parent(&b), Ok(true));
            assert_eq!(crate::machine_tree::adopt_machine_folder(&b), Ok(true));
            let taken = sddls("M-b3co-take", &entries_a);
            let takes = sddls("M-b3co-takes", &entries_b);
            for folder in [&taken[1], &takes[1]] {
                assert!(
                    !folder.contains(";;;BG)") && !folder.contains("(A;ID;FA;;;"),
                    "no entry for Guests and no creator's entry: {folder}"
                );
            }
            assert_eq!(taken[0], takes[0], "the parent");
            assert_eq!(taken[1], takes[1], "the folder");
            assert_eq!(taken[2..], takes[2..], "what the folder holds");
            for tree in [&a, &b] {
                stand_in(tree);
                save_fresh(&tree.config(), &test_fixture()).unwrap();
            }
            assert_eq!(
                sddls("M-b3co-save", &entries_a),
                sddls("M-b3co-save-takes", &entries_b)
            );
        }

        /// A tree a fresh save left, under a stand-in `%ProgramData%` that
        /// then lets Users change what it holds, as the parent below it takes
        /// over.
        fn under_an_open_program_data(root: &std::path::Path) -> MachineTree {
            let tree = waiting_tree(root);
            stand_in(&tree);
            save_fresh(&tree.config(), &test_fixture()).unwrap();
            set_dacl(
                &root.join("ProgramData"),
                "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)(A;CI;0x116;;;BU)\
                 (A;OICI;0x1301bf;;;BU)",
            );
            tree
        }

        /// The parent, the machine folder and the config.
        fn parent_folder_config(tree: &MachineTree) -> Vec<PathBuf> {
            vec![
                tree.parent().to_path_buf(),
                tree.folder().to_path_buf(),
                tree.config(),
            ]
        }

        /// With the check switched off, a fold under a parent that
        /// `%ProgramData%` opens says each of its three lines once, in order,
        /// the last with the check's own reason, and leaves the tree as the
        /// repair alone leaves a twin.
        #[test]
        fn with_the_check_off_a_fold_under_a_parent_program_data_opens_says_each_line_once() {
            if !elevated_or_skip("a fold under an open %ProgramData%, with the check off") {
                return;
            }
            let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let a = under_an_open_program_data(root_a.path());
            let b = under_an_open_program_data(root_b.path());
            stand_in(&a);
            let (said, guard) = captured();
            let got = machine_merge_base(
                &a.config(),
                &a,
                Switches {
                    check: false,
                    ..Switches::ON
                },
            );
            drop(guard);
            assert!(matches!(got, MergeBase::Loaded(_)), "it folds");
            crate::machine_tree::repair(&b, true);
            let why = crate::machine_tree::check(&b)
                .expect_err("the check refuses the twin")
                .replace(
                    &b.parent().display().to_string(),
                    &a.parent().display().to_string(),
                );
            let text = said.text();
            let at = |words: &str| -> Vec<usize> {
                text.lines()
                    .enumerate()
                    .filter(|(_, line)| line.contains(words))
                    .map(|(n, _)| n)
                    .collect()
            };
            let left = at("ROOMLERD_MACHINE_TREE_CHECK=0, so it is left where it is");
            let as_found = at("the machine config was not the machine's as found; \
                 ROOMLERD_MACHINE_TREE_CHECK=0, so an enrollment is folded into it anyway");
            let checked = at("the machine config is not private; \
                 ROOMLERD_MACHINE_TREE_CHECK=0, so an enrollment is folded into it anyway");
            assert_eq!(
                (left.len(), as_found.len(), checked.len()),
                (1, 1, 1),
                "each line once:\n{text}"
            );
            assert!(
                left[0] < as_found[0] && as_found[0] < checked[0],
                "in order:\n{text}"
            );
            let line = text.lines().nth(checked[0]).unwrap_or_default();
            assert!(
                line.contains(&format!("reason={why}")),
                "the check's own reason ({why}):\n{line}"
            );
            assert_eq!(
                sddls("M-f-fold", &parent_folder_config(&a)),
                sddls("M-f-repair", &parent_folder_config(&b))
            );
        }

        /// A save that keeps the outgoing config, under a parent that
        /// `%ProgramData%` opens, keeps it as `.prev`, says nothing of it, and
        /// leaves the parent and the machine folder as the repair alone leaves
        /// a twin.
        #[test]
        fn a_save_under_a_parent_program_data_opens_ends_as_the_repair_alone_leaves_it() {
            if !elevated_or_skip("a save under an open %ProgramData%, beside the repair alone") {
                return;
            }
            let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let a = under_an_open_program_data(root_a.path());
            let b = under_an_open_program_data(root_b.path());
            stand_in(&a);
            let (said, guard) = captured();
            save(&a.config(), &test_fixture()).unwrap();
            drop(guard);
            crate::machine_tree::repair(&b, true);
            assert!(a.prev().exists(), "the outgoing config is kept as .prev");
            let text = said.text();
            assert!(
                !text.contains("the outgoing config was not kept as .prev"),
                "{text}"
            );
            let prev = sddls("M-f-save-prev", &[a.prev()]).remove(0);
            assert!(sealed(&prev, false), "{prev}");
            let entries = |tree: &MachineTree| parent_folder_config(tree)[..2].to_vec();
            assert_eq!(
                sddls("M-f-save", &entries(&a)),
                sddls("M-f-save-repair", &entries(&b))
            );
        }

        /// The names in `dir`, sorted.
        fn names_in(dir: &std::path::Path) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        }

        /// FR-145 P3a — an elevated save that writes a fresh config into a
        /// tree the check judges not the machine's, every folder on the way
        /// owned by SYSTEM or Administrators, leaves a tree the next check
        /// judges the machine's: a machine folder Users may add to, a drifted
        /// tree, and a config another account owns.
        #[test]
        fn an_elevated_fresh_save_leaves_a_tree_the_check_judges_the_machines() {
            if !elevated_or_skip("a fresh save into a tree that was not the machine's") {
                return;
            }
            for case in ["an open folder", "a drifted tree", "a config another owns"] {
                let root = tempfile::tempdir().unwrap();
                let tree = match case {
                    "an open folder" => {
                        let tree = waiting_tree(root.path());
                        std::fs::write(tree.config(), minimal_toml()).unwrap();
                        tree
                    }
                    "a drifted tree" => unsealed_tree(root.path()),
                    _ => {
                        let tree = enrolled_tree(root.path());
                        assert!(icacls(
                            &tree.config(),
                            &["/setowner", &format!("*{}", other_account())]
                        ));
                        tree
                    }
                };
                for dir in [tree.parent(), tree.folder()] {
                    assert!(icacls(dir, &["/setowner", "*S-1-5-32-544"]));
                }
                assert!(
                    crate::machine_tree::check(&tree).is_err(),
                    "{case}: not the machine's"
                );
                stand_in(&tree);
                save_fresh(&tree.config(), &test_fixture())
                    .unwrap_or_else(|e| panic!("{case}: {e:#}"));
                assert_eq!(crate::machine_tree::check(&tree), Ok(()), "{case}");
            }
        }

        /// FR-145 P3a — a save where the machine folder, or its parent, is
        /// owned by an account that is not an administrator leaves the tree
        /// exactly as found: every owner and DACL, what the folder holds, and
        /// the config. The check still refuses the tree, and the save says
        /// why, naming the folder.
        #[test]
        fn a_save_leaves_a_folder_or_parent_another_account_owns_as_found() {
            if !elevated_or_skip("a save in a tree another account owns") {
                return;
            }
            for theirs in ["the machine folder", "the parent"] {
                for fresh in [true, false] {
                    let root = tempfile::tempdir().unwrap();
                    let (tree, mut entries) = waiting_with_staging(root.path());
                    std::fs::write(tree.config(), minimal_toml()).unwrap();
                    entries.push(tree.config());
                    let dir = match theirs {
                        "the parent" => tree.parent(),
                        _ => tree.folder(),
                    };
                    assert!(icacls(
                        dir,
                        &["/setowner", &format!("*{}", other_account())]
                    ));
                    let found = sddls("P3a-T2-before", &entries);
                    let held = names_in(tree.folder());
                    stand_in(&tree);
                    let saved = if fresh {
                        save_fresh(&tree.config(), &test_fixture())
                    } else {
                        save(&tree.config(), &test_fixture())
                    };
                    let why = format!("{:#}", saved.expect_err("the save is refused"));
                    assert!(
                        why.contains(&dir.display().to_string()) && why.contains("owned by"),
                        "{theirs}: {why}"
                    );
                    assert_eq!(sddls("P3a-T2-after", &entries), found, "{theirs}: as found");
                    assert_eq!(
                        names_in(tree.folder()),
                        held,
                        "{theirs}: nothing set aside or written"
                    );
                    assert_eq!(
                        std::fs::read_to_string(tree.config()).unwrap(),
                        minimal_toml()
                    );
                    assert!(
                        crate::machine_tree::check(&tree).is_err(),
                        "{theirs}: still refused"
                    );
                }
            }
        }

        /// FR-145 P3a — a machine save makes nothing through a link on the
        /// way: a junction where the parent goes, or where the machine folder
        /// goes, to an empty folder elsewhere. The save is refused, and the
        /// folder the link leads to stays empty.
        #[test]
        fn a_machine_save_makes_nothing_through_a_link_on_the_way() {
            if !elevated_or_skip("a machine save beside a junction") {
                return;
            }
            for at in ["the parent", "the machine folder"] {
                let root = tempfile::tempdir().unwrap();
                let pd = program_data(root.path());
                let elsewhere = root.path().join("elsewhere");
                std::fs::create_dir(&elsewhere).unwrap();
                let parent = pd.join("roomler");
                if at == "the parent" {
                    junction(&parent, &elsewhere);
                } else {
                    std::fs::create_dir(&parent).unwrap();
                    assert!(icacls(&parent, &["/setowner", "*S-1-5-32-544"]));
                    junction(&parent.join("roomler"), &elsewhere);
                }
                let tree = MachineTree::under(&parent);
                stand_in(&tree);
                let saved = save_fresh(&tree.config(), &test_fixture());
                assert!(saved.is_err(), "{at}: refused");
                assert!(
                    names_in(&elsewhere).is_empty(),
                    "{at}: nothing made where it leads: {:?}",
                    names_in(&elsewhere)
                );
            }
        }

        /// FR-145 P3b — `%ProgramData%\roomler` alone, below a stand-in for
        /// `%ProgramData%` under `root`, inheriting all it holds and owned by
        /// `owner` (a SID): the machine folder is not there yet.
        fn parent_alone(root: &std::path::Path, owner: &str) -> MachineTree {
            let parent = program_data(root).join("roomler");
            std::fs::create_dir(&parent).unwrap();
            assert!(icacls(&parent, &["/reset"]), "the parent inherits");
            assert!(icacls(&parent, &["/setowner", &format!("*{owner}")]));
            MachineTree::under(&parent)
        }

        /// FR-145 P3b — Setup's probe of the machine path makes what a save
        /// there makes, by handle: a machine folder that is not there is made
        /// with SYSTEM and Administrators alone, and no probe file is left in
        /// it.
        #[test]
        fn the_probe_makes_a_missing_machine_folder_sealed_and_leaves_nothing_in_it() {
            if !elevated_or_skip("Setup's probe of a missing machine folder") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = parent_alone(root.path(), crate::machine_tree::ADMINISTRATORS);
            stand_in(&tree);
            probe_writable(&tree.config()).unwrap();
            let made = sddls("P3b-B5-made", &[tree.folder().to_path_buf()]).remove(0);
            assert!(
                owner(&made) == "BA" && sealed(&made, true),
                "made sealed: {made}"
            );
            assert_eq!(
                names_in(tree.folder()),
                Vec::<String>::new(),
                "no probe file is left"
            );
        }

        /// FR-145 P3b — Setup's probe where `%ProgramData%\roomler` is owned
        /// by an account that is not an administrator, and the machine folder
        /// is not there: nothing is made or written in that parent, which
        /// keeps its owner and DACL. The probe answers that the path may be
        /// written: the take that follows decides that parent.
        #[test]
        fn the_probe_leaves_a_parent_another_account_owns_as_found() {
            if !elevated_or_skip("Setup's probe under a parent another account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = parent_alone(root.path(), &other_account());
            let parent = [tree.parent().to_path_buf()];
            let found = sddls("P3b-B5-before", &parent);
            stand_in(&tree);
            let probed = probe_writable(&tree.config());
            assert!(probed.is_ok(), "{probed:?}");
            assert_eq!(
                names_in(tree.parent()),
                Vec::<String>::new(),
                "nothing made in that parent"
            );
            assert_eq!(sddls("P3b-B5-after", &parent), found, "as found");
        }

        /// FR-145 P3b — an elevated writer's take where the machine folder is
        /// not there, below a parent another account owns that hands an entry
        /// for Guests down: the parent is taken for Administrators first, and
        /// the machine folder is then made by handle with SYSTEM and
        /// Administrators alone, holding nothing that parent hands down.
        #[test]
        fn the_take_makes_a_missing_machine_folder_sealed_below_the_parent_it_took() {
            if !elevated_or_skip("the take of a missing machine folder") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = parent_alone(root.path(), &other_account());
            set_own_entries(tree.parent(), "D:(A;OICI;FA;;;BG)");
            stand_in(&tree);
            assert_eq!(take_machine_folder(&tree.config()), Ok(true));
            let [parent, folder] = <[String; 2]>::try_from(sddls(
                "P3b-B6-taken",
                &[tree.parent().to_path_buf(), tree.folder().to_path_buf()],
            ))
            .unwrap();
            assert_eq!(owner(&parent), "BA", "the parent is taken: {parent}");
            assert!(
                owner(&folder) == "BA" && sealed(&folder, true),
                "made sealed, holding nothing the parent hands down: {folder}"
            );
        }

        /// FR-145 P3b — Setup's seal of `%ProgramData%\roomler` makes that
        /// folder by a walk that never follows a link: where `%ProgramData%`
        /// is reached through a junction, the seal is refused and nothing is
        /// made where the junction leads.
        #[test]
        fn the_parents_seal_makes_nothing_through_a_link() {
            if !elevated_or_skip("the parent's seal beside a junction") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let pd = program_data(root.path());
            let link = root.path().join("ProgramData-link");
            junction(&link, &pd);
            let tree = MachineTree::under(&link.join("roomler"));
            stand_in(&tree);
            let sealed = seal_machine_parent(&tree.config());
            assert!(sealed.is_err(), "refused: {sealed:?}");
            assert!(
                names_in(&pd).is_empty(),
                "nothing made where it leads: {:?}",
                names_in(&pd)
            );
        }

        /// FR-145 P3b — with `ROOMLERD_MACHINE_TREE_HELD=0` an elevated
        /// writer's take runs in the order it had before P3b: the machine
        /// folder is made by path first, and nothing is taken when that
        /// fails. Here a file stands at the machine folder's name, below a
        /// parent another account owns: the take says it could not make the
        /// folder, the parent keeps its owner and DACL, and the file stays a
        /// file. A child process runs the take, because the switch is read
        /// from the process environment.
        #[test]
        fn with_the_switch_off_a_take_that_cannot_make_the_machine_folder_takes_nothing() {
            const ROOT: &str = "ROOMLER_NODE_TEST_TAKE_ORDER_ROOT";
            const CHECKED: &str = "take order case: checked";
            if let Some(root) = std::env::var_os(ROOT) {
                let parent = std::path::Path::new(&root)
                    .join("ProgramData")
                    .join("roomler");
                let tree = MachineTree::under(&parent);
                stand_in(&tree);
                let taken = take_machine_folder(&tree.config());
                let said = format!("creating {}", tree.folder().display());
                assert!(
                    matches!(&taken, Err(why) if why.starts_with(&said)),
                    "{taken:?}"
                );
                println!("{CHECKED}");
                return;
            }
            if !elevated_or_skip("the take's order with the switch off") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = parent_alone(root.path(), &other_account());
            std::fs::write(tree.folder(), b"x").unwrap();
            let parent = [tree.parent().to_path_buf()];
            let found = sddls("P3b-T44-before", &parent);
            let module = module_path!();
            let test = format!(
                "{}::with_the_switch_off_a_take_that_cannot_make_the_machine_folder_takes_nothing",
                module.split_once("::").map_or(module, |(_, rest)| rest)
            );
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
                .env(ROOT, root.path())
                .env("ROOMLERD_MACHINE_TREE_HELD", "0")
                .env_remove("ROOMLER_NODE_MACHINE_TREE_HELD")
                .env_remove("ROOMLERD_MACHINE_TREE_REPAIR")
                .env_remove("ROOMLER_NODE_MACHINE_TREE_REPAIR")
                .output()
                .unwrap();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{said}");
            assert!(said.contains(CHECKED), "the child ran the case: {said}");
            assert_eq!(
                sddls("P3b-T44-after", &parent),
                found,
                "the parent as found"
            );
            assert_eq!(std::fs::read(tree.folder()).unwrap(), b"x", "a file still");
        }

        /// FR-145 P3b — Setup's probe, where `%ProgramData%\roomler` is owned
        /// by an account that is not an administrator, stops at that folder
        /// and says so in one INFO line that names the folder and its owner.
        #[test]
        fn the_probe_says_in_one_line_where_another_accounts_parent_stopped_it() {
            if !elevated_or_skip("the probe's line under a parent another account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let other = other_account();
            let tree = parent_alone(root.path(), &other);
            stand_in(&tree);
            let (cap, _scope) = captured();
            let probed = probe_writable(&tree.config());
            assert!(probed.is_ok(), "{probed:?}");
            let text = cap.text();
            let parent = tree.parent().display().to_string();
            let lines: Vec<&str> = text
                .lines()
                .filter(|l| l.contains("INFO") && l.contains(&parent))
                .collect();
            assert!(
                matches!(lines[..], [line] if line.contains(&other)),
                "one INFO line naming {parent} and its owner {other}: {text}"
            );
        }

        /// FR-145 P3b-3 — `dir`'s owner and DACL, read through a handle of
        /// this call's own.
        fn sd_of(dir: &std::path::Path) -> crate::machine_tree::Sd {
            use std::os::windows::fs::OpenOptionsExt as _;
            use std::os::windows::io::AsRawHandle as _;
            // READ_CONTROL alone; FILE_FLAG_BACKUP_SEMANTICS opens a folder.
            let file = std::fs::OpenOptions::new()
                .access_mode(0x2_0000)
                .custom_flags(0x0200_0000)
                .open(dir)
                .unwrap();
            crate::machine_tree::security_of(
                file.as_raw_handle() as _,
                windows_sys::Win32::Security::Authorization::SE_FILE_OBJECT,
            )
            .unwrap()
        }

        /// FR-145 P3b-3 — Setup's take and seal of a parent another account
        /// owns, each in its own close as Setup runs them, where that account
        /// gave itself an explicit full-control entry handed down: the take is
        /// the trust transition, so that entry is gone, and the seal, which
        /// plans from the DACL the take left, puts none of it back.
        /// Administrators own the parent, and the check's rule for the parent
        /// passes.
        #[test]
        fn setups_take_and_seal_leave_no_entry_for_the_account_that_owned_the_parent() {
            if !elevated_or_skip("the take and seal of a parent another account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            assert!(icacls(tree.parent(), &["/setowner", &format!("*{GUESTS}")]));
            set_own_entries(tree.parent(), "D:(A;OICI;FA;;;BG)");
            let parent = [tree.parent().to_path_buf()];
            stand_in(&tree);
            assert_eq!(take_machine_parent(&tree.config()), Ok(true));
            let taken = sddls("P3b2-Q4a-taken", &parent).remove(0);
            assert!(
                !names(&taken, GUESTS),
                "the take keeps no entry for Guests: {taken}"
            );
            assert_eq!(seal_machine_parent(&tree.config()), Ok(()));
            let sealed_parent = sddls("P3b2-Q4a-sealed", &parent).remove(0);
            assert_eq!(owner(&sealed_parent), "BA", "{sealed_parent}");
            assert!(
                !names(&sealed_parent, GUESTS),
                "the seal puts none back: {sealed_parent}"
            );
            assert_eq!(
                crate::machine_tree::verdict(
                    &sd_of(tree.parent()),
                    crate::machine_tree::SWAP,
                    "the parent"
                ),
                Ok(())
            );
        }

        /// FR-145 P3b-3 — a parent another account owns (here Users, so this
        /// process reaches it) whose DACL is protected and holds that
        /// account's entry alone: the take never leaves SYSTEM or
        /// Administrators without full control, so the seal that follows
        /// opens it and raises no warning. Administrators own it, and SYSTEM
        /// and Administrators hold full control and nothing else.
        #[test]
        fn a_protected_parent_whose_only_entry_is_its_former_owners_is_taken_and_sealed() {
            if !elevated_or_skip("the take of a protected parent another account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            assert!(icacls(tree.parent(), &["/setowner", &format!("*{USERS}")]));
            set_dacl(tree.parent(), "D:P(A;OICI;FA;;;BU)");
            stand_in(&tree);
            assert_eq!(take_machine_parent(&tree.config()), Ok(true));
            assert_eq!(
                seal_machine_parent(&tree.config()),
                Ok(()),
                "the seal raises no warning"
            );
            let got = sddls("P3b2-Q4b", &[tree.parent().to_path_buf()]).remove(0);
            assert_eq!(owner(&got), "BA", "{got}");
            assert!(protected(&got), "{got}");
            let mut entries = aces(&got);
            entries.sort();
            assert_eq!(
                entries,
                ["A;OICI;FA;;;BA", "A;OICI;FA;;;SY"],
                "SYSTEM and Administrators alone: {got}"
            );
            assert_eq!(
                crate::machine_tree::verdict(
                    &sd_of(tree.parent()),
                    crate::machine_tree::SWAP,
                    "the parent"
                ),
                Ok(())
            );
        }

        /// FR-145 P3b-3 — the take of a parent another account owns drops
        /// every deny of its own, one that names Administrators included: an
        /// account that was not an administrator set it.
        #[test]
        fn the_take_of_a_parent_another_account_owns_drops_a_deny_naming_administrators() {
            if !elevated_or_skip("the take of a parent with a deny for Administrators") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            assert!(icacls(tree.parent(), &["/setowner", &format!("*{GUESTS}")]));
            set_own_entries(tree.parent(), "D:(D;OICI;0x40;;;BA)(A;OICI;FA;;;BG)");
            stand_in(&tree);
            assert_eq!(take_machine_parent(&tree.config()), Ok(true));
            let taken = sddls("P3b2-Q4c", &[tree.parent().to_path_buf()]).remove(0);
            assert!(
                !aces(&taken).iter().any(|ace| ace.starts_with("D;")),
                "no deny is left: {taken}"
            );
        }

        /// FR-145 P3b-3 — a parent that an administrator's own account owns
        /// (this process's) is taken for the group, as before, and keeps the
        /// entry of its own it held: an administrator set it. Only an owner
        /// that is not an administrator makes the take the trust transition.
        #[test]
        fn a_parent_an_administrators_own_account_owns_keeps_its_own_entries_at_the_take() {
            if !elevated_or_skip("the take of a parent an administrator's account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            let me = me();
            assert!(icacls(tree.parent(), &["/setowner", &format!("*{me}")]));
            set_own_entries(tree.parent(), "D:(A;OICI;0x1200a9;;;BG)");
            stand_in(&tree);
            assert_eq!(take_machine_parent(&tree.config()), Ok(true));
            let taken = sddls("P3b2-Q4d", &[tree.parent().to_path_buf()]).remove(0);
            assert_eq!(owner(&taken), "BA", "{taken}");
            assert!(names(&taken, GUESTS), "the entry it held is kept: {taken}");
        }

        /// FR-145 P3b-3 — an elevated save's take of a machine folder another
        /// account owns, holding an explicit entry for that account, is the
        /// trust transition too: Administrators own it, and no entry names
        /// that account.
        #[test]
        fn the_take_of_a_machine_folder_another_account_owns_leaves_no_entry_for_it() {
            if !elevated_or_skip("the take of a machine folder another account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            assert!(icacls(tree.folder(), &["/setowner", &format!("*{GUESTS}")]));
            set_own_entries(tree.folder(), "D:(A;OICI;FA;;;BG)");
            stand_in(&tree);
            assert_eq!(take_machine_folder(&tree.config()), Ok(true));
            let taken = sddls("P3b2-Q4e", &[tree.folder().to_path_buf()]).remove(0);
            assert_eq!(owner(&taken), "BA", "{taken}");
            assert!(!names(&taken, GUESTS), "no entry for Guests: {taken}");
        }

        /// FR-145 P3b-3 — Setup's take before the token takes an existing
        /// machine folder whose owner is not an administrator, and only such
        /// a folder: one an administrator's own account owns is left to the
        /// take after the enroll, and one that is not there is not made.
        #[test]
        fn the_take_before_the_token_takes_only_a_machine_folder_another_account_owns() {
            if !elevated_or_skip("the take of an existing machine folder before the token") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            let folder = [tree.folder().to_path_buf()];
            stand_in(&tree);
            let me = me();
            assert!(icacls(tree.folder(), &["/setowner", &format!("*{me}")]));
            assert_eq!(take_existing_machine_folder(&tree.config()), Ok(false));
            let mine = sddls("P3b2-R8-2c-mine", &folder).remove(0);
            assert!(
                same_account(&owner(&mine), &me),
                "an administrator's own account keeps it: {mine}"
            );
            assert!(icacls(tree.folder(), &["/setowner", &format!("*{GUESTS}")]));
            assert_eq!(take_existing_machine_folder(&tree.config()), Ok(true));
            let taken = sddls("P3b2-R8-2c-taken", &folder).remove(0);
            assert_eq!(owner(&taken), "BA", "{taken}");
            std::fs::remove_dir(tree.folder()).unwrap();
            assert_eq!(take_existing_machine_folder(&tree.config()), Ok(false));
            assert!(
                tree.folder().symlink_metadata().is_err(),
                "no machine folder is made"
            );
        }

        /// FR-145 P3b-3 — the look before the token stops at a machine folder
        /// this process may not open once its take could not run: Guests own
        /// it, its protected DACL names neither Administrators nor SYSTEM, and
        /// the take may not turn on the right to restore files (a stand-in for
        /// a policy that takes it from Administrators). The take answers a
        /// warning, and the look stops, saying that the folder could not be
        /// taken for Administrators: the save after the enroll could not
        /// write there. Taken once the right may be had, from a process that
        /// holds the rights that override a DACL disabled, as a prompt from
        /// the Start menu and the service do.
        #[test]
        fn the_look_stops_at_a_machine_folder_this_process_may_not_open() {
            if !elevated_or_skip("the look at a machine folder this process may not open") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            stand_in(&tree);
            assert!(icacls(tree.folder(), &["/setowner", &format!("*{GUESTS}")]));
            set_dacl(tree.folder(), "D:P(A;OICI;FA;;;BG)");
            let refused = refuse_the_restore();
            let took = take_existing_machine_folder(&tree.config());
            let look = check_machine_folder_before_the_token(&tree.config());
            drop(refused);
            let folder = tree.folder().display().to_string();
            assert!(matches!(&took, Err(Untaken::Failed(_))), "{took:?}");
            match &look {
                Err(Untaken::Stopped(why)) => {
                    assert!(
                        why.contains(&folder)
                            && why.contains("could not be taken for Administrators"),
                        "{why}"
                    );
                    // FR-145 P3b-3 — an elevated prompt's command is refused
                    // there, or can do no more than the take did.
                    assert!(
                        !why.contains("takeown") && !why.contains("icacls"),
                        "the words name no command: {why}"
                    );
                }
                other => panic!("the look stops before the token: {other:?}"),
            }
            crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
            assert_eq!(take_existing_machine_folder(&tree.config()), Ok(true));
            let taken = sddl(tree.folder());
            assert!(
                same_account(&owner(&taken), "BA") && !names(&taken, GUESTS),
                "{taken}"
            );
        }

        /// FR-145 P3b-3 (T78) — a take asks for the right to restore files
        /// and directories only where its first open is refused. Before the
        /// token: a machine folder Guests own whose DACL gives Administrators
        /// full control is taken with no ask; one whose DACL names neither
        /// Administrators nor SYSTEM is taken with one, by the close that
        /// judges it as found before the take, whose own open then works.
        /// After the enroll: the save's take of a tree as a host with the
        /// service and no enrollment has it asks nothing. The process holds
        /// the rights that override a DACL disabled first, as a prompt from
        /// the Start menu and the service do.
        #[test]
        fn a_take_asks_for_the_right_to_restore_only_where_its_first_open_is_refused() {
            if !elevated_or_skip("a take's ask for the right to restore files") {
                return;
            }
            crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
            for (case, dacl, asks) in [
                (
                    "open",
                    "D:P(A;OICI;FA;;;BG)(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)",
                    0,
                ),
                ("kept out", "D:P(A;OICI;FA;;;BG)", 1),
            ] {
                let root = tempfile::tempdir().unwrap();
                let tree = waiting_tree(root.path());
                stand_in(&tree);
                assert!(icacls(tree.folder(), &["/setowner", &format!("*{GUESTS}")]));
                set_dacl(tree.folder(), dacl);
                let (took, asked) = restores_asked(|| take_existing_machine_folder(&tree.config()));
                assert_eq!(took, Ok(true), "{case}");
                assert_eq!(asked, asks, "{case}: asked {asked} times");
                let taken = sddl(tree.folder());
                assert!(
                    same_account(&owner(&taken), "BA") && !names(&taken, GUESTS),
                    "{case}: {taken}"
                );
            }
            let root = tempfile::tempdir().unwrap();
            let tree = waiting_tree(root.path());
            stand_in(&tree);
            let (took, asked) = restores_asked(|| take_machine_folder(&tree.config()));
            assert!(took.is_ok(), "{took:?}");
            assert_eq!(asked, 0, "the save's take of a waiting tree asks nothing");
        }

        /// FR-145 P3b-3 (T78) — Setup's take of a parent whose DACL keeps
        /// Administrators out judges what the machine folder below it holds
        /// against the parent as found, as where they may walk through it:
        /// Guests own the parent, its protected DACL lets Administrators and
        /// SYSTEM read it (`read`, the control) or names neither (`none`),
        /// and it holds a machine folder Administrators own and closed, with
        /// the config's previous copy in it. Such a parent let Guests replace
        /// what it holds, so that copy is not the machine's: it is kept aside,
        /// holding what it held, and the parent is taken. The process holds
        /// the rights that override a DACL disabled first, as a prompt from
        /// the Start menu and the service do.
        #[test]
        fn a_take_of_a_parent_that_keeps_administrators_out_judges_its_machine_folder() {
            if !elevated_or_skip("a take of a parent that keeps Administrators out") {
                return;
            }
            crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
            for (case, dacl) in [
                (
                    "read",
                    "D:P(A;OICI;FA;;;BG)(A;OICI;0x1200a9;;;BA)(A;OICI;0x1200a9;;;SY)",
                ),
                ("none", "D:P(A;OICI;FA;;;BG)"),
            ] {
                let root = tempfile::tempdir().unwrap();
                let tree = waiting_tree(root.path());
                stand_in(&tree);
                std::fs::write(tree.prev(), planted()).unwrap();
                set_dacl(tree.folder(), "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
                assert!(icacls(tree.folder(), &["/setowner", "*S-1-5-32-544"]));
                assert!(icacls(tree.parent(), &["/setowner", &format!("*{GUESTS}")]));
                set_dacl(tree.parent(), dacl);
                assert_eq!(take_machine_parent(&tree.config()), Ok(true), "{case}");
                assert!(!tree.prev().exists(), "{case}: the copy is kept aside");
                assert_eq!(
                    std::fs::read_to_string(tree.folder().join(SET_ASIDE)).ok(),
                    Some(planted()),
                    "{case}: holding what it held"
                );
                let taken = sddl(tree.parent());
                assert!(
                    same_account(&owner(&taken), "BA") && !names(&taken, GUESTS),
                    "{case}: {taken}"
                );
            }
        }

        /// FR-145 P3b-3 — every command a stop's words name
        /// ([`STOP_COMMANDS`]), run as the words print it from an elevated
        /// prompt (`cmd /c`), acts on the entry at that path itself, never
        /// where a link there leads: a junction, and a directory symbolic
        /// link, to a folder of this test's own, which SYSTEM owns and whose
        /// DACL is protected. The link itself (SYSTEM's, its DACL protected)
        /// takes the change: its owner or DACL reads otherwise after. The
        /// folder it leads to keeps its owner and DACL. A temporary tree only.
        #[test]
        fn every_command_a_stop_names_acts_on_the_entry_itself() {
            use std::os::windows::process::CommandExt as _;
            if !elevated_or_skip("the commands a stop names, run at a link") {
                return;
            }
            let mut wrong = Vec::new();
            for command in STOP_COMMANDS {
                for kind in ["junction", "symlink"] {
                    let root = tempfile::tempdir().unwrap();
                    let target = root.path().join("target");
                    std::fs::create_dir(&target).unwrap();
                    set_dacl(
                        &target,
                        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)",
                    );
                    assert!(icacls(&target, &["/setowner", "*S-1-5-18"]));
                    let link = root.path().join("roomler");
                    match kind {
                        "junction" => junction(&link, &target),
                        _ => std::os::windows::fs::symlink_dir(&target, &link).unwrap(),
                    }
                    for args in [
                        &["/grant:r", "*S-1-5-18:(F)", "*S-1-5-32-544:(F)", "/L"][..],
                        &["/inheritance:r", "/L"],
                        &["/setowner", "*S-1-5-18", "/L"],
                    ] {
                        assert!(icacls(&link, args), "{kind}: icacls {args:?}");
                    }
                    let (link_before, target_before) = (own_sddl(&link), sddl(&target));
                    assert!(
                        link_before.starts_with("O:S-1-5-18D:P"),
                        "{kind}: the link itself, SYSTEM's and protected: {link_before}"
                    );
                    let printed = stop_command(command, &link);
                    let ran = std::process::Command::new(crate::appdirs::system32_tool("cmd.exe"))
                        .raw_arg(format!("/d /c {printed}"))
                        .output()
                        .expect("cmd runs");
                    let (link_after, target_after) = (own_sddl(&link), sddl(&target));
                    println!(
                        "SDDL P3b3-1b {kind} `{command}`: the link {link_before} -> \
                         {link_after}; where it leads {target_before} -> {target_after}"
                    );
                    if !ran.status.success() {
                        wrong.push(format!(
                            "{kind}: `{printed}` failed: {}",
                            String::from_utf8_lossy(&ran.stdout).trim()
                        ));
                    }
                    if link_after == link_before {
                        wrong.push(format!(
                            "{kind}: `{printed}` left the link itself as it was: {link_after}"
                        ));
                    }
                    if target_after != target_before {
                        wrong.push(format!(
                            "{kind}: `{printed}` changed where the link leads: {target_before} \
                             -> {target_after}"
                        ));
                    }
                }
            }
            assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        }

        /// FR-145 P3b-3 — Setup's take before the token of a machine folder
        /// Guests own, in Setup's order (the take of the parent, its seal, then
        /// the take of the machine folder), when the take's owner write
        /// succeeds and its DACL write is refused: the folder as the take and
        /// the save's close leave it is judged as a start's check and the look
        /// before the token judge it, whatever the save would do after the
        /// token.
        /// - `write-like`: an entry of its own gives Guests full control, and
        ///   nothing is written: a stop before the token.
        /// - `none` and `read-only none`: its protected DACL names neither
        ///   Administrators nor SYSTEM, and nothing is written: a stop, never
        ///   the warning that the save seals it. A start's check refuses the
        ///   first; the look's open alone refuses the second.
        /// - `read`: its entry of its own gives Guests read only, and nothing
        ///   is written: a warning, whose words say that Administrators own it
        ///   now, that its permissions were not rewritten, with the error, and
        ///   that the machine config's save seals it.
        /// - `written`: the DACL written, and then an error: a warning, as a
        ///   take that finished leaves it.
        ///
        /// A stop's words name the reset; the reset, run as they print it, and
        /// Setup again then leave a folder a start's check passes. After a
        /// warning the look passes, the save after the enroll seals the folder
        /// (Administrators own it, its DACL is protected, no entry names
        /// Guests), and a start's check passes. The refusal is stood in for at
        /// the one call (`fail_the_folders_dacl_write`), from a process that
        /// holds the rights that override a DACL disabled, as a prompt from the
        /// Start menu and the service do.
        #[test]
        fn a_take_of_a_machine_folder_whose_dacl_write_fails_stops_where_the_folder_as_left_is_refused()
         {
            use std::os::windows::process::CommandExt as _;
            if !elevated_or_skip("a take of a machine folder whose DACL write fails") {
                return;
            }
            crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
            let mut wrong = Vec::new();
            // The case, the folder's DACL, whether it is protected, whether the
            // refused write wrote it, and what the take answers: a stop for
            // this reason, or a warning in these words.
            let stop = |reason: &'static str| Ok::<_, &'static [&'static str]>(reason);
            for (case, dacl, protect, written, answer) in [
                (
                    "write-like",
                    "D:(A;OICI;FA;;;BG)",
                    false,
                    false,
                    stop("change it"),
                ),
                (
                    "none",
                    "D:P(A;OICI;FA;;;BG)",
                    true,
                    false,
                    stop("change it"),
                ),
                (
                    "read-only none",
                    "D:P(A;OICI;0x1200a9;;;BG)",
                    true,
                    false,
                    stop("this process may not open it to look at what it holds"),
                ),
                (
                    "read",
                    "D:(A;OICI;0x1200a9;;;BG)",
                    false,
                    false,
                    Err(&[
                        "Administrators own it now",
                        "its permissions were not rewritten (Access is denied",
                        "the machine config's save seals it",
                    ][..]),
                ),
                (
                    "written",
                    "D:(A;OICI;FA;;;BG)",
                    false,
                    true,
                    Err(&["taking it for Administrators: Access is denied"][..]),
                ),
            ] {
                let root = tempfile::tempdir().unwrap();
                let tree = waiting_tree(root.path());
                let folder = tree.folder().to_path_buf();
                assert!(
                    icacls(&folder, &["/setowner", &format!("*{GUESTS}")]),
                    "{case}"
                );
                if protect {
                    set_dacl(&folder, dacl);
                } else {
                    set_own_entries(&folder, dacl);
                }
                stand_in(&tree);
                if let Err(e) = take_machine_parent(&tree.config()) {
                    wrong.push(format!("{case}: the take of the parent: {e:?}"));
                }
                if let Err(e) = seal_machine_parent(&tree.config()) {
                    wrong.push(format!("{case}: the seal: {e:?}"));
                }
                fail_the_folders_dacl_write(written);
                let took = take_existing_machine_folder(&tree.config());
                if the_folders_dacl_write_fails().is_some() {
                    wrong.push(format!("{case}: the take never reached its DACL write"));
                }
                println!("P3b3 folder {case}: {took:?}");
                let printed = stop_command(RESET_COMMAND, &folder);
                match (&took, answer) {
                    (Err(Untaken::Stopped(why)), Ok(reason)) => {
                        for words in [
                            "Administrators own it now",
                            "could not be rewritten (Access is denied",
                            reason,
                            "so the install stops",
                            printed.as_str(),
                            "then run Setup again",
                        ] {
                            if !why.contains(words) {
                                wrong.push(format!("{case}: the words lack {words:?}: {why}"));
                            }
                        }
                    }
                    (Err(Untaken::Failed(why)), Err(said)) => {
                        for words in said {
                            if !why.contains(words) {
                                wrong.push(format!("{case}: the words lack {words:?}: {why}"));
                            }
                        }
                    }
                    (other, _) => wrong.push(format!("{case}: the take answered {other:?}")),
                }
                // Not written, the entry for Guests is still there; written, it
                // is gone.
                let taken = sddl(&folder);
                if !same_account(&owner(&taken), "BA") || names(&taken, GUESTS) == written {
                    wrong.push(format!("{case}: after the take: {taken}"));
                }
                if answer.is_ok() {
                    let ran = std::process::Command::new(crate::appdirs::system32_tool("cmd.exe"))
                        .raw_arg(format!("/d /c {printed}"))
                        .output()
                        .expect("cmd runs");
                    if !ran.status.success() {
                        wrong.push(format!(
                            "{case}: `{printed}` failed: {}",
                            String::from_utf8_lossy(&ran.stdout).trim()
                        ));
                    }
                    let reset = sddl(&folder);
                    if !same_account(&owner(&reset), "BA") || names(&reset, GUESTS) {
                        wrong.push(format!("{case}: after the reset: {reset}"));
                    }
                    if let Err(e) = take_machine_parent(&tree.config()) {
                        wrong.push(format!("{case}: the take of the parent again: {e:?}"));
                    }
                    if let Err(e) = seal_machine_parent(&tree.config()) {
                        wrong.push(format!("{case}: the seal again: {e:?}"));
                    }
                }
                match on_from_the_take(&tree) {
                    Ok(Ok(())) => {}
                    other => wrong.push(format!("{case}: Setup going on: {other:?}")),
                }
                let sealed = sddl(&folder);
                if !same_account(&owner(&sealed), "BA")
                    || !protected(&sealed)
                    || names(&sealed, GUESTS)
                {
                    wrong.push(format!("{case}: after the save: {sealed}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        }

        /// FR-145 P3b-3 — Setup's take of a parent Guests own whose protected
        /// DACL keeps Administrators out, when the take's owner write succeeds
        /// and its DACL write is refused, writing nothing: the parent as left
        /// is judged as a start's check and the look before the token judge
        /// it. Its DACL gives Guests full control and names neither
        /// Administrators nor SYSTEM (`none`, which a start's check refuses),
        /// or holds no entry at all (`empty`, which that check passes and the
        /// look's open refuses). Each is a stop before the token, whose words
        /// say that Administrators own the parent now, that its permissions
        /// could not be rewritten, with the error, what refuses it, and the
        /// command that resets it, then to run Setup again. Had Setup gone on,
        /// the look would have stopped. The command, run as the words print
        /// it, and Setup again then leave a tree a start's check passes. The
        /// refusal is stood in for at the one call (`fail_the_parents_dacl_write`),
        /// from a process that holds the rights that override a DACL disabled.
        #[test]
        fn a_take_of_a_parent_that_keeps_administrators_out_whose_dacl_write_fails_stops_and_its_reset_recovers()
         {
            use std::os::windows::process::CommandExt as _;
            if !elevated_or_skip(
                "a take of a parent that keeps Administrators out, its write refused",
            ) {
                return;
            }
            crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
            let mut wrong = Vec::new();
            for (case, dacl, reason) in [
                (
                    "none",
                    "D:P(A;OICI;FA;;;BG)",
                    "rename or replace what it holds",
                ),
                (
                    "empty",
                    "D:P",
                    "this process may not open it to look at what it holds",
                ),
            ] {
                let root = tempfile::tempdir().unwrap();
                let parent = program_data(root.path()).join("roomler");
                std::fs::create_dir(&parent).unwrap();
                assert!(
                    icacls(&parent, &["/setowner", &format!("*{GUESTS}")]),
                    "{case}"
                );
                set_dacl(&parent, dacl);
                let tree = MachineTree::under(&parent);
                stand_in(&tree);
                fail_the_parents_dacl_write(false);
                let took = take_machine_parent(&tree.config());
                if the_parents_dacl_write_fails().is_some() {
                    wrong.push(format!("{case}: the take never reached its DACL write"));
                }
                println!("P3b3 parent {case}: {took:?}");
                let printed = stop_command(RESET_COMMAND, &parent);
                match &took {
                    Err(Untaken::Stopped(why)) => {
                        for words in [
                            "Administrators own it now",
                            "could not be rewritten (Access is denied",
                            reason,
                            "so the install stops",
                            printed.as_str(),
                            "then run Setup again",
                        ] {
                            if !why.contains(words) {
                                wrong.push(format!("{case}: the words lack {words:?}: {why}"));
                            }
                        }
                    }
                    other => wrong.push(format!("{case}: the take answered {other:?}")),
                }
                // Administrators own it, and its DACL is as found.
                let taken = sddl(&parent);
                if !same_account(&owner(&taken), "BA")
                    || !protected(&taken)
                    || names(&taken, GUESTS) != (case == "none")
                {
                    wrong.push(format!("{case}: after the take: {taken}"));
                }
                // Why: had Setup gone on, its look would have stopped.
                match check_machine_folder_before_the_token(&tree.config()) {
                    Err(Untaken::Stopped(_)) => {}
                    other => wrong.push(format!("{case}: had Setup gone on, the look: {other:?}")),
                }
                let ran = std::process::Command::new(crate::appdirs::system32_tool("cmd.exe"))
                    .raw_arg(format!("/d /c {printed}"))
                    .output()
                    .expect("cmd runs");
                if !ran.status.success() {
                    wrong.push(format!(
                        "{case}: `{printed}` failed: {}",
                        String::from_utf8_lossy(&ran.stdout).trim()
                    ));
                }
                let reset = sddl(&parent);
                if !same_account(&owner(&reset), "BA") || names(&reset, GUESTS) || protected(&reset)
                {
                    wrong.push(format!("{case}: after the reset: {reset}"));
                }
                if let Err(e) = take_machine_parent(&tree.config()) {
                    wrong.push(format!("{case}: the take again: {e:?}"));
                }
                if let Err(e) = seal_machine_parent(&tree.config()) {
                    wrong.push(format!("{case}: the seal: {e:?}"));
                }
                match on_from_the_take(&tree) {
                    Ok(Ok(())) => {}
                    other => wrong.push(format!("{case}: Setup again: {other:?}")),
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        }

        /// FR-145 P3b-3 — a take whose read of the entry's DACL before its
        /// DACL write fails, and whose DACL write then answers an error,
        /// cannot tell whether that write changed the DACL. It judges every
        /// state the entry may end in: as read after the write, and, where the
        /// save's close holds the entry, with the DACL that close writes back.
        /// Here the write wrote, and the folder above the entry had changed
        /// what it hands down after the entry last inherited, so the state as
        /// written is refused while the state as found passes:
        /// - `parent`: Guests own it, and the stand-in `%ProgramData%` now
        ///   hands down full control to Everyone;
        /// - `machine folder`: Guests own it, with an entry of its own that
        ///   gives them read only, below a sealed parent that now hands down
        ///   to Users the right to add files and folders.
        ///
        /// Each is a stop before the token, whose words say what a start's
        /// check says of it, and the command that resets it. The entry ends
        /// as the write left it, which that check refuses. The failed read and
        /// the refusal are stood in for (`fail_the_read_before_the_dacl_write`,
        /// `fail_the_parents_dacl_write`, `fail_the_folders_dacl_write`), and
        /// what the folder above hands down is changed on that folder alone
        /// (`set_dacl_here_alone`).
        #[test]
        fn a_take_that_cannot_tell_what_its_failed_dacl_write_changed_stops_where_any_state_it_may_end_in_is_refused()
         {
            const EVERYONE: &str = "S-1-1-0";
            if !elevated_or_skip("a take that cannot tell what its failed DACL write changed") {
                return;
            }
            crate::machine_tree::tests::on_ntfs::disable_dacl_override_privileges();
            let dacl_of = |path: &std::path::Path| {
                let read = sddl(path);
                read.find("D:")
                    .map(|at| read[at..].to_string())
                    .unwrap_or_default()
            };
            let mut wrong = Vec::new();
            for case in ["parent", "machine folder"] {
                let root = tempfile::tempdir().unwrap();
                // The tree, the entry, the folder above it, the entry that
                // folder now hands down, whom it names, and what a start's
                // check says of the entry as written.
                let (tree, entry, above, handed, named, reason) = if case == "parent" {
                    let tree = half_take_tree(root.path(), false, GUESTS, "", true);
                    let (entry, above) = (
                        tree.parent().to_path_buf(),
                        tree.program_data().to_path_buf(),
                    );
                    let reason = "rename or replace what it holds";
                    (tree, entry, above, "(A;OICI;FA;;;WD)", EVERYONE, reason)
                } else {
                    let tree = waiting_tree(root.path());
                    let folder = tree.folder().to_path_buf();
                    assert!(
                        icacls(&folder, &["/setowner", &format!("*{GUESTS}")]),
                        "{case}"
                    );
                    set_own_entries(&folder, "D:(A;OICI;0x1200a9;;;BG)");
                    stand_in(&tree);
                    if let Err(e) = seal_machine_parent(&tree.config()) {
                        wrong.push(format!("{case}: the seal: {e:?}"));
                    }
                    let above = tree.parent().to_path_buf();
                    (
                        tree,
                        folder,
                        above,
                        "(A;OICI;0x116;;;BU)",
                        USERS,
                        "change it",
                    )
                };
                set_dacl_here_alone(&above, &format!("{}{handed}", dacl_of(&above)));
                // On that folder alone: the entry keeps what it inherited.
                let found = sddl(&entry);
                if names(&found, named) || !names(&sddl(&above), named) {
                    wrong.push(format!(
                        "{case}: the change is not on the folder above alone: {} / {found}",
                        sddl(&above)
                    ));
                    continue;
                }
                fail_the_read_before_the_dacl_write();
                let took = if case == "parent" {
                    fail_the_parents_dacl_write(true);
                    let took = take_machine_parent(&tree.config());
                    if the_parents_dacl_write_fails().is_some() {
                        wrong.push(format!("{case}: the take never reached its DACL write"));
                    }
                    took
                } else {
                    fail_the_folders_dacl_write(true);
                    let took = take_existing_machine_folder(&tree.config());
                    if the_folders_dacl_write_fails().is_some() {
                        wrong.push(format!("{case}: the take never reached its DACL write"));
                    }
                    took
                };
                if the_read_before_the_dacl_write_fails() {
                    wrong.push(format!(
                        "{case}: the take never read the DACL before its write"
                    ));
                }
                println!("P3b3 item 4 {case}: {took:?}");
                let printed = stop_command(RESET_COMMAND, &entry);
                match &took {
                    Err(Untaken::Stopped(why)) => {
                        for words in [
                            "Administrators own it now",
                            "could not be rewritten (Access is denied",
                            reason,
                            "so the install stops",
                            printed.as_str(),
                            "then run Setup again",
                        ] {
                            if !why.contains(words) {
                                wrong.push(format!("{case}: the words lack {words:?}: {why}"));
                            }
                        }
                    }
                    other => wrong.push(format!("{case}: the take answered {other:?}")),
                }
                // It ends as the write left it, which a start's check refuses.
                let left = sddl(&entry);
                if !same_account(&owner(&left), "BA") || !names(&left, named) {
                    wrong.push(format!("{case}: after the take: {left}"));
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        }

        /// FR-145 P3b-3 — Setup's takes and its seal before the token, each in
        /// the close of a hold of its own, leave the tree as the same takes
        /// and seal leave it with nothing held: a machine folder another
        /// account owned, inheriting, with an entry of its own for that account
        /// that what it holds inherits, a file in it whose DACL is not
        /// protected, and `peer-auth\` holding another such file. The take
        /// writes the folder's DACL; the close then writes back nothing it held
        /// over that, and derives below it what the folder now hands down
        /// (`peer-auth\`, which it closed, and what that holds), as with
        /// nothing held.
        #[test]
        fn setups_takes_and_seal_in_their_closes_end_as_with_nothing_held() {
            if !elevated_or_skip("Setup's takes and seal in their closes, beside nothing held") {
                return;
            }
            let (root_a, root_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (a, mut entries_a) = waiting_with_staging(root_a.path());
            let (b, mut entries_b) = waiting_with_staging(root_b.path());
            let guests = format!("*{GUESTS}");
            for (tree, entries) in [(&a, &mut entries_a), (&b, &mut entries_b)] {
                std::fs::create_dir(tree.keys()).unwrap();
                // A name no reader loads: nothing in `peer-auth\` is kept aside.
                let note = tree.keys().join("notes.txt");
                let file = tree.folder().join("held.txt");
                for written in [&note, &file] {
                    std::fs::write(written, b"x").unwrap();
                }
                entries.extend([tree.keys(), note, file]);
                let entry = format!("{guests}:(OI)(CI)(F)");
                assert!(icacls(tree.folder(), &["/grant", &entry]));
                assert!(icacls(tree.folder(), &["/setowner", &guests]));
            }
            let before = sddls("P3b2-R8-Q2-before", &entries_a);
            assert_eq!(owner(&before[1]), "BG", "Guests own it: {}", before[1]);
            for found in &before[1..] {
                assert!(!protected(found), "inheriting: {found}");
                assert!(names(found, GUESTS), "an entry for Guests: {found}");
            }
            stand_in(&a);
            assert_eq!(take_machine_parent(&a.config()), Ok(false));
            assert_eq!(seal_machine_parent(&a.config()), Ok(()));
            assert_eq!(take_existing_machine_folder(&a.config()), Ok(true));
            assert_eq!(crate::machine_tree::adopt_machine_parent(&b), Ok(false));
            assert_eq!(crate::machine_tree::seal_machine_parent(b.parent()), Ok(()));
            assert_eq!(crate::machine_tree::adopt_machine_folder(&b), Ok(true));
            let held = sddls("P3b2-R8-Q2-held", &entries_a);
            let alone = sddls("P3b2-R8-Q2-alone", &entries_b);
            assert_eq!(owner(&held[1]), "BA", "{}", held[1]);
            for found in &held[1..] {
                assert!(!names(found, GUESTS), "no entry for Guests: {found}");
            }
            assert_eq!(held, alone, "the parent, the folder and what it holds");
        }

        /// FR-145 P3b-3 — what follows a take of the parent that Setup goes on
        /// from, as Setup runs it: the take of an existing machine folder and
        /// the look, then, after the enroll, the take of the machine folder and
        /// the save; then a host's tick and a start's check, whose answer this
        /// returns. `Err` names a step before the start that failed.
        fn on_from_the_take(
            tree: &MachineTree,
        ) -> Result<Result<(), crate::machine_tree::Refusal>, String> {
            use crate::machine_tree::private_machine_config;
            take_existing_machine_folder(&tree.config())
                .map_err(|e| format!("the take of the machine folder: {e:?}"))?;
            check_machine_folder_before_the_token(&tree.config())
                .map_err(|e| format!("the look: {e:?}"))?;
            take_machine_folder(&tree.config())
                .map_err(|e| format!("the take after the enroll: {e}"))?;
            save_fresh(&tree.config(), &test_fixture())
                .map_err(|e| format!("the save after the enroll: {e:#}"))?;
            let _host_tick = private_machine_config(tree, Switches::ON);
            Ok(private_machine_config(tree, Switches::ON))
        }

        /// FR-145 P3b-3 — a tree under `root` for a take of the parent: a
        /// stand-in `%ProgramData%` that hands the creator of what is made in
        /// it full control (its CREATOR OWNER entry) where `creator_owner`, and
        /// Users what the computer's own hands them; the parent made, owned by
        /// `owned_by` (a SID), inheriting, with `own` (SDDL entries, or none)
        /// as entries of its own; a machine folder that inherits where
        /// `folder`. It stands in for the computer's own tree on this thread.
        fn half_take_tree(
            root: &std::path::Path,
            creator_owner: bool,
            owned_by: &str,
            own: &str,
            folder: bool,
        ) -> MachineTree {
            let pd = program_data(root);
            let creator = if creator_owner {
                "(A;OICIIO;FA;;;CO)"
            } else {
                ""
            };
            set_dacl(
                &pd,
                &format!(
                    "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA){creator}(A;OICI;0x1200a9;;;BU)\
                     (A;CI;0x116;;;BU)"
                ),
            );
            let parent = pd.join("roomler");
            std::fs::create_dir(&parent).unwrap();
            assert!(icacls(&parent, &["/setowner", &format!("*{owned_by}")]));
            assert!(icacls(&parent, &["/reset"]), "the parent inherits");
            if !own.is_empty() {
                set_own_entries(&parent, &format!("D:{own}"));
            }
            let tree = MachineTree::under(&parent);
            if folder {
                std::fs::create_dir(tree.folder()).unwrap();
                assert!(icacls(tree.folder(), &["/reset"]), "the folder inherits");
            }
            stand_in(&tree);
            tree
        }

        /// FR-145 P3b-3 — a take of the parent whose owner write succeeds and
        /// whose DACL write is refused, where the parent as the take and the
        /// save's close leave it does not pass a start's check: Setup stops
        /// before the token, whoever owned the parent. An administrator's own
        /// account, named by the entry a stand-in `%ProgramData%`'s CREATOR
        /// OWNER entry hands down; and a standard account whose parent gives
        /// Everyone full control and its owner no entry. Each with and without
        /// a machine folder, whose close holds the parent while the take runs.
        /// The words say that Administrators own the parent now, that its
        /// permissions could not be rewritten, with the error, what a start's
        /// check says of it as it stands, so the install stops, and the
        /// command that resets it, then to run Setup again. Why: had Setup
        /// gone on, the look, the takes and the save pass, and a start's check
        /// refuses the parent. Then the command, run as the words print it,
        /// derives what the parent inherits for Administrators, and Setup's
        /// take, seal, look and save again leave a parent a start's check
        /// passes. The refusal is stood in for at the one call
        /// (`fail_the_parents_dacl_write`).
        #[test]
        fn a_take_that_leaves_the_parent_as_a_start_refuses_it_stops_setup_and_its_reset_recovers()
        {
            use crate::machine_tree::Refusal;
            use std::os::windows::process::CommandExt as _;
            const EVERYONE: &str = "S-1-1-0";
            if !elevated_or_skip("a take that leaves the parent as a start refuses it") {
                return;
            }
            let me = me();
            let mut wrong = Vec::new();
            // `goes_on`: the case goes on as Setup would have, to a start's refusal.
            // Not the second: there the save's repair, before any config is
            // there, cuts Everyone's entry, and the stop closes the time until
            // it does.
            for (who, creator_owner, owned_by, own, kept, goes_on) in [
                (
                    "an administrator's own account",
                    true,
                    me.as_str(),
                    "",
                    me.as_str(),
                    true,
                ),
                (
                    "a standard account, Everyone with full control",
                    false,
                    GUESTS,
                    "(A;OICI;FA;;;WD)",
                    EVERYONE,
                    false,
                ),
            ] {
                for folder in [false, true] {
                    let case = format!("{who}; a machine folder: {folder}");
                    let root = tempfile::tempdir().unwrap();
                    let tree = half_take_tree(root.path(), creator_owner, owned_by, own, folder);
                    let parent = tree.parent().to_path_buf();
                    let found = sddl(&parent);
                    assert!(
                        same_account(&owner(&found), owned_by) && names(&found, kept),
                        "{case}: found {found}"
                    );
                    fail_the_parents_dacl_write(false);
                    let took = take_machine_parent(&tree.config());
                    if the_parents_dacl_write_fails().is_some() {
                        wrong.push(format!("{case}: the take never reached its DACL write"));
                    }
                    let printed = stop_command(RESET_COMMAND, &parent);
                    match &took {
                        Err(Untaken::Stopped(why)) => {
                            for words in [
                                "Administrators own it now",
                                "could not be rewritten (Access is denied",
                                "rename or replace what it holds",
                                "so the install stops",
                                printed.as_str(),
                                "then run Setup again",
                            ] {
                                if !why.contains(words) {
                                    wrong.push(format!("{case}: the words lack {words:?}: {why}"));
                                }
                            }
                        }
                        other => wrong.push(format!("{case}: the take answered {other:?}")),
                    }
                    let taken = sddl(&parent);
                    if !same_account(&owner(&taken), "BA") || !names(&taken, kept) {
                        wrong.push(format!("{case}: after the take: {taken}"));
                    }
                    // Why: had Setup gone on, a start's check refuses the parent.
                    if goes_on {
                        match on_from_the_take(&tree) {
                            Ok(Err(Refusal::NotPrivate(refused)))
                                if refused.contains("rename or replace what it holds") => {}
                            other => wrong.push(format!("{case}: had Setup gone on: {other:?}")),
                        }
                    }
                    // The words' command, run as they print it, then Setup again.
                    let ran = std::process::Command::new(crate::appdirs::system32_tool("cmd.exe"))
                        .raw_arg(format!("/d /c {printed}"))
                        .output()
                        .expect("cmd runs");
                    if !ran.status.success() {
                        wrong.push(format!(
                            "{case}: `{printed}` failed: {}",
                            String::from_utf8_lossy(&ran.stdout).trim()
                        ));
                    }
                    let reset = sddl(&parent);
                    println!("SDDL P3b3-R15 {case}: found {found}; taken {taken}; reset {reset}");
                    if !same_account(&owner(&reset), "BA") || names(&reset, kept) {
                        wrong.push(format!("{case}: after the reset: {reset}"));
                    }
                    if let Err(e) = take_machine_parent(&tree.config()) {
                        wrong.push(format!("{case}: the take again: {e:?}"));
                    }
                    if let Err(e) = seal_machine_parent(&tree.config()) {
                        wrong.push(format!("{case}: the seal: {e:?}"));
                    }
                    match on_from_the_take(&tree) {
                        Ok(Ok(())) => {}
                        other => wrong.push(format!("{case}: Setup again: {other:?}")),
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        }

        /// FR-145 P3b-3 — a take of the parent whose owner write succeeds and
        /// whose DACL write fails, where the parent as the take and the save's
        /// close leave it passes a start's check: a warning, and Setup goes on,
        /// whoever owned the parent; after the save a start's check passes it.
        /// An administrator's own account below a stand-in `%ProgramData%`
        /// with no CREATOR OWNER entry, its DACL write refused, with and
        /// without a machine folder; the same account with an inherit-only
        /// entry of its own of a kind the take cannot write back, which fails
        /// the write itself; and a standard account left with a read entry
        /// only, with and without a machine folder. Each refusal but the
        /// second is stood in for at the one call
        /// (`fail_the_parents_dacl_write`).
        #[test]
        fn a_take_that_leaves_a_parent_a_start_accepts_warns_whoever_owned_it() {
            if !elevated_or_skip("a take that leaves a parent a start accepts") {
                return;
            }
            let me = me();
            let mut wrong = Vec::new();
            for (who, owned_by, own, stood_in, folders) in [
                (
                    "an administrator's own account",
                    me.as_str(),
                    "",
                    true,
                    &[false, true][..],
                ),
                (
                    "an administrator's own account, an entry the take cannot write back",
                    me.as_str(),
                    "(XA;OICIIO;FA;;;WD;(Member_of {SID(BA)}))",
                    false,
                    &[false][..],
                ),
                (
                    "a standard account left with a read entry",
                    GUESTS,
                    "(A;OICI;0x1200a9;;;BG)",
                    true,
                    &[false, true][..],
                ),
            ] {
                for &folder in folders {
                    let case = format!("{who}; a machine folder: {folder}");
                    let root = tempfile::tempdir().unwrap();
                    let tree = half_take_tree(root.path(), false, owned_by, own, folder);
                    if stood_in {
                        fail_the_parents_dacl_write(false);
                    }
                    let took = take_machine_parent(&tree.config());
                    if the_parents_dacl_write_fails().is_some() {
                        wrong.push(format!("{case}: the take never reached its DACL write"));
                    }
                    // The conditional entry (an allow-callback, type 9) fails the
                    // write itself, before anything is written.
                    let said = if stood_in {
                        "taking it for Administrators: Access is denied"
                    } else {
                        "taking it for Administrators: an ACE of type 9 cannot be written back"
                    };
                    match &took {
                        Err(Untaken::Failed(why)) if why.contains(said) => {}
                        other => wrong.push(format!("{case}: the take answered {other:?}")),
                    }
                    let taken = sddl(tree.parent());
                    if !same_account(&owner(&taken), "BA") {
                        wrong.push(format!("{case}: after the take: {taken}"));
                    }
                    match on_from_the_take(&tree) {
                        Ok(Ok(())) => {}
                        other => wrong.push(format!("{case}: Setup going on: {other:?}")),
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        }

        /// FR-145 P3b-3 — Setup's take of a parent Guests own whose protected
        /// DACL names only SYSTEM and Administrators, with no machine folder
        /// (nothing holds the parent), when the take's DACL write writes that
        /// same DACL and then answers an error: no entry gives Guests anything
        /// there, so it is a warning, and Setup goes on. Administrators own
        /// the parent, and no entry on it names Guests.
        #[test]
        fn a_take_whose_dacl_write_fails_warns_where_no_entry_names_the_account_that_owned_it() {
            if !elevated_or_skip("a take whose DACL write fails, no entry naming that account") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let pd = program_data(root.path());
            let parent = pd.join("roomler");
            std::fs::create_dir(&parent).unwrap();
            set_dacl(&parent, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
            assert!(icacls(&parent, &["/setowner", &format!("*{GUESTS}")]));
            let tree = MachineTree::under(&parent);
            stand_in(&tree);
            fail_the_parents_dacl_write(true);
            let took = take_machine_parent(&tree.config());
            assert!(
                the_parents_dacl_write_fails().is_none(),
                "the take reached its DACL write"
            );
            assert!(
                matches!(&took, Err(Untaken::Failed(why)) if why.contains("taking it for Administrators")),
                "a warning: {took:?}"
            );
            let taken = sddl(&parent);
            assert!(
                same_account(&owner(&taken), "BA") && !names(&taken, GUESTS),
                "{taken}"
            );
        }

        /// FR-145 P3b-3 — Setup's take of a parent another account made, below
        /// a `%ProgramData%` that hands the creator of what is made in it full
        /// control (its CREATOR OWNER entry), when the take's owner write
        /// succeeds and its DACL write is refused: Administrators own the
        /// parent, and its DACL reads as found, with the full control it
        /// inherited for that account. The look judges the owner alone and
        /// passes it, the save after the enroll writes nothing over an
        /// inherited entry, and a start's check refuses the parent. So the take
        /// stops Setup before the token, saying what to do. A DACL write that
        /// wrote and then answered an error leaves the parent as the take
        /// wrote it: a warning, and the start's check passes. Each with and
        /// without a machine folder, whose close holds the parent while the
        /// take runs. The refusal is stood in for at the one call
        /// (`fail_the_parents_dacl_write`).
        #[test]
        fn a_take_that_wrote_only_the_parents_owner_stops_setup_before_the_token() {
            use crate::machine_tree::{Refusal, private_machine_config};
            if !elevated_or_skip("a take that wrote only the parent's owner") {
                return;
            }
            let mut wrong = Vec::new();
            for folder in [false, true] {
                for written in [false, true] {
                    let case = format!("a machine folder: {folder}; the DACL written: {written}");
                    let root = tempfile::tempdir().unwrap();
                    let pd = program_data(root.path());
                    set_dacl(
                        &pd,
                        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICIIO;FA;;;CO)(A;OICI;0x1200a9;;;BU)\
                         (A;CI;0x116;;;BU)",
                    );
                    let parent = pd.join("roomler");
                    std::fs::create_dir(&parent).unwrap();
                    assert!(icacls(&parent, &["/setowner", &format!("*{GUESTS}")]));
                    assert!(icacls(&parent, &["/reset"]), "the parent inherits");
                    let tree = MachineTree::under(&parent);
                    if folder {
                        std::fs::create_dir(tree.folder()).unwrap();
                        assert!(icacls(tree.folder(), &["/reset"]), "the folder inherits");
                    }
                    let at = [parent.clone()];
                    let found = sddls("P3b3-HT-found", &at).remove(0);
                    assert!(
                        owner(&found) == "BG"
                            && aces(&found).iter().any(|ace| ace == "A;ID;FA;;;BG"),
                        "{case}: Guests own the parent, and inherit full control there: {found}"
                    );
                    stand_in(&tree);
                    fail_the_parents_dacl_write(written);
                    let took = take_machine_parent(&tree.config());
                    if the_parents_dacl_write_fails().is_some() {
                        wrong.push(format!("{case}: the take never reached its DACL write"));
                    }
                    let reset = stop_command(RESET_COMMAND, &parent);
                    let answered = match &took {
                        Err(Untaken::Stopped(why)) => {
                            !written && why.contains(&reset) && why.contains("the install stops")
                        }
                        Err(Untaken::Failed(_)) => written,
                        Ok(_) => false,
                    };
                    if !answered {
                        wrong.push(format!("{case}: the take answered {took:?}"));
                    }
                    let taken = sddls("P3b3-HT-taken", &at).remove(0);
                    if owner(&taken) != "BA" {
                        wrong.push(format!("{case}: Administrators do not own it: {taken}"));
                    }
                    if !written
                        && (aces(&taken) != aces(&found) || protected(&taken) != protected(&found))
                    {
                        wrong.push(format!("{case}: its DACL is not as found: {taken}"));
                    }
                    if written && names(&taken, GUESTS) {
                        wrong.push(format!("{case}: an entry for Guests is left: {taken}"));
                    }
                    let look = check_machine_folder_before_the_token(&tree.config());
                    if look.is_err() {
                        wrong.push(format!("{case}: the look answered {look:?}"));
                    }
                    if let Err(e) = take_machine_folder(&tree.config()) {
                        wrong.push(format!("{case}: the take after the enroll: {e}"));
                    }
                    if let Err(e) = save_fresh(&tree.config(), &test_fixture()) {
                        wrong.push(format!("{case}: the save after the enroll: {e:#}"));
                        continue;
                    }
                    let _host_tick = private_machine_config(&tree, Switches::ON);
                    let start = private_machine_config(&tree, Switches::ON);
                    let ends = if written {
                        start == Ok(())
                    } else {
                        matches!(start, Err(Refusal::NotPrivate(_)))
                    };
                    if !ends {
                        wrong.push(format!("{case}: a start's check answered {start:?}"));
                    }
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        }

        /// FR-145 P3b-3 (T85) — a DACL write that Setup's takes and seal make
        /// before the token, or the save makes after the enroll, changes
        /// nothing that a junction or a directory symbolic link inside the
        /// tree leads to. Below a stand-in `%ProgramData%`, Guests own the
        /// machine folder (`the machine folder`) or the parent (`the parent`),
        /// each inheriting, and it holds a junction and a directory symbolic
        /// link, each to a folder outside; the parent holds them beside the
        /// machine folder. Each target inherits its DACL from a folder outside
        /// that holds an entry of its own. The take of the parent, its seal,
        /// the take of the machine folder and the look run, then the save's
        /// take and the save; after each, every target keeps its owner and
        /// DACL, read through its own path. The links themselves may change.
        /// Controls: before the takes, each link reads as a reparse point,
        /// and a DACL written on each target directly is seen by the same
        /// comparison.
        #[test]
        fn setups_takes_seal_and_save_hand_nothing_down_through_a_junction_or_a_directory_symlink_inside()
         {
            use std::os::windows::fs::MetadataExt as _;
            const REPARSE_POINT: u32 = 0x400;
            const USERS: &str = "S-1-5-32-545";
            if !elevated_or_skip("Setup's takes, seal and save with links inside") {
                return;
            }
            let mut wrong = Vec::new();
            for at in ["the machine folder", "the parent"] {
                let root = tempfile::tempdir().unwrap();
                let tree = waiting_tree(root.path());
                let outside = root.path().join("outside");
                std::fs::create_dir(&outside).unwrap();
                set_own_entries(&outside, "D:(A;OICI;0x1301bf;;;BU)");
                let targets = [outside.join("junction"), outside.join("symlink")];
                for target in &targets {
                    std::fs::create_dir(target).unwrap();
                }
                let holder = if at == "the parent" {
                    tree.parent()
                } else {
                    tree.folder()
                };
                let links = [holder.join("junction"), holder.join("symlink")];
                junction(&links[0], &targets[0]);
                std::os::windows::fs::symlink_dir(&targets[1], &links[1]).unwrap();
                assert!(
                    icacls(holder, &["/setowner", &format!("*{GUESTS}")]),
                    "{at}"
                );
                stand_in(&tree);
                // Controls: each link is a reparse point, and each target
                // inherits the entry outside.
                for link in &links {
                    let attributes = std::fs::symlink_metadata(link).unwrap().file_attributes();
                    assert_ne!(attributes & REPARSE_POINT, 0, "{at}: {}", link.display());
                }
                let mut seen: Vec<String> = targets.iter().map(|t| sddl(t)).collect();
                for (target, found) in targets.iter().zip(&seen) {
                    assert!(names(found, USERS), "{at}: {}: {found}", target.display());
                }
                let first = seen.clone();
                type Step = fn(&std::path::Path) -> Result<(), String>;
                let steps: [(&str, Step); 6] = [
                    ("the take of the parent", |c| {
                        take_machine_parent(c)
                            .map(drop)
                            .map_err(|e| format!("{e:?}"))
                    }),
                    ("the seal", |c| {
                        seal_machine_parent(c).map_err(|e| format!("{e:?}"))
                    }),
                    ("the take of the machine folder", |c| {
                        take_existing_machine_folder(c)
                            .map(drop)
                            .map_err(|e| format!("{e:?}"))
                    }),
                    ("the look", |c| {
                        check_machine_folder_before_the_token(c).map_err(|e| format!("{e:?}"))
                    }),
                    ("the save's take", |c| take_machine_folder(c).map(drop)),
                    ("the save", |c| {
                        save_fresh(&c.to_path_buf(), &test_fixture()).map_err(|e| format!("{e:#}"))
                    }),
                ];
                for (step, run) in steps {
                    let said = run(&tree.config());
                    println!("T85 {at}: {step}: {said:?}");
                    // A step that stopped wrote nothing, and would pass the
                    // comparison below for no reason.
                    if let Err(e) = said {
                        wrong.push(format!("{at}: {step} answered {e}"));
                    }
                    let now: Vec<String> = targets.iter().map(|t| sddl(t)).collect();
                    for ((target, was), is) in targets.iter().zip(&seen).zip(&now) {
                        if was != is {
                            wrong.push(format!(
                                "{at}: {step} changed {}: {was} -> {is}",
                                target.display()
                            ));
                        }
                    }
                    seen = now;
                }
                let taken = sddl(holder);
                if !same_account(&owner(&taken), "BA") {
                    wrong.push(format!("{at}: not taken: {taken}"));
                }
                for (target, (was, is)) in targets.iter().zip(first.iter().zip(&seen)) {
                    println!("SDDL P3b3-T85 {at} {}: {was} -> {is}", target.display());
                }
                // Control: a DACL written on a target directly is seen.
                for (target, is) in targets.iter().zip(&seen) {
                    set_dacl(target, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
                    assert_ne!(&sddl(target), is, "{at}: written on {}", target.display());
                }
            }
            assert!(wrong.is_empty(), "{wrong:#?}");
        }
    }

    /// #4176 — a machine config that is missing is restored at a start only
    /// from a copy that SYSTEM would trust as much as the config itself: the
    /// machine tree's as-found rule and its check, with the copy in the
    /// config's place. On trees made by `machine_tree::test_support`, never
    /// the computer's own. They run on CI's elevated runner.
    #[cfg(windows)]
    mod machine_copy {
        use super::*;
        use crate::machine_tree::MachineTree;
        use crate::machine_tree::test_support::*;

        /// `tree` stands in for the computer's own machine tree on this
        /// test's thread, as in `machine_merge_base`.
        fn stand_in(tree: &MachineTree) {
            super::super::STAND_IN.with(|it| *it.borrow_mut() = Some(tree.clone()));
        }

        /// What a start finds in each case: an enrolled copy only in the trees
        /// that pass, and in every tree that fails a check, a copy it cannot
        /// run on.
        fn want(case: MissingConfig) -> PreviousCopy {
            match case {
                MissingConfig::NoCopy => PreviousCopy::Missing,
                MissingConfig::Restorable | MissingConfig::CopyAnAdministratorMayChange => {
                    PreviousCopy::Enrolled
                }
                MissingConfig::CopyWithNoEnrollment => PreviousCopy::NoEnrollment,
                MissingConfig::CopyInAnOpenFolder
                | MissingConfig::CopyUnderAnotherAccountsParent
                | MissingConfig::ReplaceRightOnTheParent
                | MissingConfig::CopyAnotherAccountOwns
                | MissingConfig::KeysAnotherAccountMayChange
                | MissingConfig::CopyThatDoesNotLoad
                | MissingConfig::InheritOnlyFullControlOnTheParent
                | MissingConfig::WriteOnTheParentWithoutReplace
                | MissingConfig::KeyFileInheritsWrite => PreviousCopy::Broken,
            }
        }

        /// One tick of a host that waits, as the service host and the SYSTEM
        /// worker's ladder run it on the machine config: the repair, then the
        /// check, which finds no config.
        fn tick(tree: &MachineTree) {
            use crate::machine_tree::{Refusal, Switches, private_machine_config};
            assert_eq!(
                private_machine_config(tree, Switches::ON),
                Err(Refusal::Absent)
            );
        }

        /// #4176 — the copy a start reads for a missing machine config
        /// ([`previous_copy`], which `config_at_start` asks) passes the same
        /// checks as the config would, at the first tick of a host that waits
        /// and at the next, and asking writes nothing.
        #[test]
        fn a_missing_machine_configs_copy_is_read_through_the_machines_checks() {
            if !elevated_or_skip("a missing machine config's copy") {
                return;
            }
            let mut wrong = Vec::new();
            for case in MissingConfig::ALL {
                let root = tempfile::tempdir().unwrap();
                let tree = missing_config(root.path(), case);
                stand_in(&tree);
                for at in 0..2 {
                    tick(&tree);
                    let got = previous_copy(&tree.config());
                    if got != want(case) {
                        wrong.push(format!(
                            "{case:?}, tick {at}: {got:?}, want {:?}",
                            want(case)
                        ));
                    }
                }
                assert!(!tree.config().exists(), "{case:?}: nothing written");
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// #4176 — [`load`] restores a missing machine config only from a
        /// copy that passes: the file is written, sealed, and the chain
        /// passes. From any other copy nothing is written, and the load fails
        /// on the live file's own read error. Each load follows a tick, as a
        /// worker's start follows its ladder.
        #[test]
        fn a_missing_machine_config_is_restored_only_from_a_copy_that_passes() {
            if !elevated_or_skip("a missing machine config's restore") {
                return;
            }
            let mut wrong = Vec::new();
            for case in MissingConfig::ALL {
                let root = tempfile::tempdir().unwrap();
                let tree = missing_config(root.path(), case);
                stand_in(&tree);
                tick(&tree);
                let loaded = load(&tree.config());
                if case.restorable() {
                    let cfg = loaded.expect("restored");
                    assert!(cfg.has_primary_enrollment());
                    assert!(tree.config().exists(), "reinstated");
                    assert_eq!(crate::machine_tree::check(&tree), Ok(()));
                    continue;
                }
                match loaded {
                    Ok(_) => wrong.push(format!("{case:?}: restored")),
                    Err(err) if !not_found(&err) => wrong.push(format!("{case:?}: {err:#}")),
                    Err(_) => {}
                }
                if tree.config().exists() {
                    wrong.push(format!("{case:?}: a config was written"));
                }
            }
            assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        }

        /// The plaintext-URL line [`parse_raw`] says for a config it reads as
        /// TLS.
        const PLAINTEXT_LINE: &str = "a plaintext server URL in the config is read as TLS";

        /// #4176 — a host that waits asks the copy at every tick, and that
        /// ask says nothing of what the copy holds: a copy whose server URL
        /// is plaintext is said once, by the restore, never once per tick.
        #[test]
        fn a_copy_with_a_plaintext_url_is_said_once_not_once_per_tick() {
            if !elevated_or_skip("a copy with a plaintext URL") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::Restorable);
            let mut cfg = test_fixture();
            cfg.server_url = "http://example.invalid".into();
            std::fs::write(tree.prev(), toml::to_string(&cfg).unwrap()).unwrap();
            stand_in(&tree);
            let (ticks, guard) = captured();
            for at in 0..4 {
                tick(&tree);
                assert_eq!(
                    previous_copy(&tree.config()),
                    PreviousCopy::Enrolled,
                    "tick {at}"
                );
            }
            let said = ticks.text();
            drop(guard);
            assert_eq!(said.matches(PLAINTEXT_LINE).count(), 0, "{said}");
            let (restore, _guard) = captured();
            load(&tree.config()).expect("restored");
            let said = restore.text();
            assert_eq!(said.matches(PLAINTEXT_LINE).count(), 1, "{said}");
        }

        /// #4176 — a config written after the restore read the copy, and
        /// before the restore puts its file in place, is never replaced: the
        /// restore is dropped, and the config that was written is loaded.
        #[test]
        fn a_config_written_while_its_copy_is_restored_is_kept() {
            if !elevated_or_skip("a config written during a restore") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::Restorable);
            stand_in(&tree);
            let mut newer = test_fixture();
            newer.machine_name = "written meanwhile".into();
            let text = toml::to_string_pretty(&newer).unwrap();
            let (path, written) = (tree.config(), text.clone());
            super::super::after_the_copy_is_read(move || {
                // As an elevated save leaves it: sealed.
                std::fs::write(&path, &written).unwrap();
                set_dacl(&path, "D:P(A;;FA;;;SY)(A;;FA;;;BA)");
            });
            let cfg = load(&tree.config()).expect("loaded");
            assert_eq!(cfg.machine_name, "written meanwhile");
            assert_eq!(
                std::fs::read_to_string(tree.config()).unwrap(),
                text,
                "never replaced"
            );
            let left: Vec<_> = std::fs::read_dir(tree.folder())
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".tmp."))
                .collect();
            assert!(left.is_empty(), "no temp file left: {left:?}");
        }

        /// #4176 — the keys this build does not know, which the restore
        /// writes, come from the bytes the check judged: a change to the copy
        /// after that read never reaches the restored config.
        #[test]
        fn the_restore_writes_the_unknown_keys_of_the_bytes_it_checked() {
            if !elevated_or_skip("the restore's unknown keys") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::Restorable);
            let enrolled = toml::to_string(&test_fixture()).unwrap();
            std::fs::write(tree.prev(), format!("future_key = \"checked\"\n{enrolled}")).unwrap();
            stand_in(&tree);
            let prev = tree.prev();
            super::super::after_the_copy_is_read(move || {
                std::fs::write(&prev, format!("future_key = \"later\"\n{enrolled}")).unwrap();
            });
            load(&tree.config()).expect("restored");
            let text = std::fs::read_to_string(tree.config()).unwrap();
            assert!(text.contains("future_key = \"checked\""), "{text}");
            assert!(!text.contains("later"), "{text}");
        }

        /// A start's restore of a missing machine config, from a copy that
        /// passes, keeps nothing aside: the key file stays at its name, and
        /// the tree passes the check.
        #[test]
        fn a_copy_a_start_restores_is_restored_and_nothing_is_kept_aside() {
            if !elevated_or_skip("a restore that keeps nothing aside") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::Restorable);
            stand_in(&tree);
            tick(&tree);
            let cfg = load(&tree.config()).expect("restored");
            assert!(cfg.has_primary_enrollment());
            assert_eq!(crate::machine_tree::check(&tree), Ok(()));
            let aside: Vec<String> = std::fs::read_dir(tree.folder())
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".set-aside"))
                .collect();
            assert!(aside.is_empty(), "nothing is kept aside: {aside:?}");
            assert!(
                tree.keys().join("66f0c0ffee00000000000a01.json").exists(),
                "the key file stays at its name"
            );
        }
    }

    /// #3116 — a read this process is refused is `Denied`, never `Unreadable`:
    /// the file is closed to the reader, not damaged, and the wizard that read
    /// it as damaged told the person their settings were lost.
    #[test]
    fn a_refused_read_is_denied_not_damaged() {
        let denied = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .context("reading config at C:\\ProgramData\\roomler\\roomler\\config.toml");
        assert!(permission_denied(&denied));
        let parse = anyhow::anyhow!("expected a value").context("parsing config");
        assert!(!permission_denied(&parse));
        let said = describe_denied(
            std::path::Path::new("C:/ProgramData/roomler/roomler/config.toml"),
            "Access is denied. (os error 5)",
        );
        assert!(said.contains("may not read it"), "{said}");
        assert!(said.contains("not damaged"), "{said}");
        assert!(
            !said.contains("do not carry over"),
            "never the damaged wording: {said}"
        );
    }

    /// [`load`]'s two recovery lines, as the log shows them (#4058).
    const MISSING_LINE: &str =
        "config missing — RESTORED from the previous good copy; the live file was not there";
    const UNREADABLE_LINE: &str = "config unreadable — RECOVERED from the previous good copy; \
                                   the live file was likely truncated by an unclean shutdown";

    /// [`load`]'s two lines when no previous copy can be used (#4102): the
    /// live file is not there, or it is there and does not load.
    const MISSING_NO_COPY_LINE: &str =
        "config missing and no usable previous copy — the host must be enrolled (again)";
    const UNREADABLE_NO_COPY_LINE: &str =
        "config unreadable and no usable previous copy — the host must be re-enrolled";

    /// A config saved twice, so its last good copy (`.prev`) is the first
    /// save, `machine_name = "first"`, and the live file the second.
    fn with_a_last_good_copy() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let mut cfg = test_fixture();
        cfg.machine_name = "first".into();
        save(&path, &cfg).expect("first save");
        cfg.machine_name = "second".into();
        save(&path, &cfg).expect("second save: rotates the first to .prev");
        (dir, path)
    }

    /// The one ERROR line of a capture: what [`load`] said about its recovery.
    fn the_error_line(log: &str) -> &str {
        let errors: Vec<&str> = log.lines().filter(|l| l.contains(" ERROR ")).collect();
        assert_eq!(errors.len(), 1, "one ERROR line: {log}");
        errors[0]
    }

    /// #4058 — what [`load`] reads a missing live file off: the read's own
    /// `NotFound`, which [`try_load`] gives for a file that is not there. A
    /// file that is there and does not load, or a refused read, is never
    /// missing.
    #[test]
    fn only_a_read_that_found_no_file_is_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        assert!(not_found(&try_load(&path).expect_err("nothing there")));
        std::fs::write(&path, "agent_token = \"broken\n").unwrap();
        assert!(!not_found(&try_load(&path).expect_err("does not parse")));
        std::fs::write(&path, vec![0u8; 64]).unwrap();
        assert!(!not_found(&try_load(&path).expect_err("all NUL")));
        let refused = Err::<(), _>(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .context("reading config at C:\\ProgramData\\roomler\\roomler\\config.toml")
            .unwrap_err();
        assert!(!not_found(&refused));
    }

    /// #4058 — a live config that is not there, with its last good copy beside
    /// it, is restored from the copy as an unreadable one is, and its line says
    /// what happened: missing, never "unreadable" or "truncated". Found in a
    /// lab, where a test removed a person's config and the line blamed an
    /// unclean shutdown that never happened.
    #[test]
    fn a_missing_config_is_restored_from_prev_and_logged_as_missing() {
        let (_dir, path) = with_a_last_good_copy();
        std::fs::remove_file(&path).unwrap();

        let (cap, _guard) = captured();
        let restored = load(&path).expect("restored from .prev");
        assert_eq!(restored.machine_name, "first");
        assert_eq!(
            try_load(&path)
                .expect("reinstated as the live file")
                .machine_name,
            "first"
        );
        let log = cap.text();
        let line = the_error_line(&log);
        assert!(line.contains(MISSING_LINE), "{log}");
        assert!(!line.contains("unreadable"), "{log}");
        assert!(!line.contains("truncated"), "{log}");
    }

    /// #4058 — a live config that is there and does not parse keeps the line it
    /// had: unreadable, recovered from the copy. A parse error is never read
    /// as missing.
    #[test]
    fn a_config_that_does_not_parse_keeps_the_unreadable_line() {
        let (_dir, path) = with_a_last_good_copy();
        std::fs::write(&path, "agent_token = \"broken\n").unwrap();

        let (cap, _guard) = captured();
        let recovered = load(&path).expect("recovered from .prev");
        assert_eq!(recovered.machine_name, "first");
        let log = cap.text();
        let line = the_error_line(&log);
        assert!(line.contains(UNREADABLE_LINE), "{log}");
        assert!(!line.contains("config missing"), "{log}");
    }

    /// #4058 — on Windows, a live config that is there and may not be read
    /// (`PermissionDenied`) is unreadable too, never missing. Its entry here
    /// refuses its data to everyone and allows the rest, so the rename that
    /// reinstates the copy may still replace it.
    #[cfg(windows)]
    #[test]
    fn a_config_whose_read_is_refused_keeps_the_unreadable_line() {
        let (_dir, path) = with_a_last_good_copy();
        crate::machine_tree::test_support::set_dacl(&path, "D:P(D;;0x1;;;WD)(A;;FA;;;WD)");
        assert_eq!(
            std::fs::read(&path)
                .expect_err("the premise: its read is refused")
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );

        let (cap, _guard) = captured();
        let recovered = load(&path).expect("recovered from .prev");
        assert_eq!(recovered.machine_name, "first");
        let log = cap.text();
        let line = the_error_line(&log);
        assert!(line.contains(UNREADABLE_LINE), "{log}");
        assert!(!line.contains("config missing"), "{log}");
    }

    /// #4102 — a live config that is not there, with no copy beside it, is
    /// named missing, never "unreadable": `roomlerd org` on a device with no
    /// config named a fault that did not happen. The line stays ERROR and
    /// keeps its advice (FR-66), in words that also fit a device that was
    /// never enrolled. `load` still fails with the live file's own error.
    #[test]
    fn a_missing_config_with_no_previous_copy_is_logged_as_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");

        let (cap, _guard) = captured();
        let err = load(&path).expect_err("nothing to load and no copy");
        assert!(not_found(&err), "the live file's read error: {err:#}");
        let log = cap.text();
        let line = the_error_line(&log);
        assert!(line.contains(MISSING_NO_COPY_LINE), "{log}");
        assert!(!line.contains("unreadable"), "{log}");
    }

    /// #4102 — a live config that is not there, beside a copy that does not
    /// parse, is missing too, and the line names why the copy could not be
    /// used: its own parse error, in `prev_error`.
    #[test]
    fn a_missing_config_with_a_previous_copy_that_does_not_parse_names_its_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let prev = prev_path(&path);
        std::fs::write(&prev, "agent_token = \"broken\n").unwrap();

        let (cap, _guard) = captured();
        let err = load(&path).expect_err("the copy does not parse");
        assert!(not_found(&err), "the live file's read error: {err:#}");
        let log = cap.text();
        let line = the_error_line(&log);
        assert!(line.contains(MISSING_NO_COPY_LINE), "{log}");
        assert!(!line.contains("unreadable"), "{log}");
        let copy_error = line
            .split_once("prev_error=")
            .map(|(_, value)| value)
            .unwrap_or_default();
        assert!(
            copy_error.starts_with(&format!(
                "parsing config at {}: TOML parse error",
                prev.display()
            )),
            "{log}"
        );
    }

    /// #4102 — a live config that is there and does not parse, with no copy
    /// beside it, keeps the line it had, word for word: unreadable, and the
    /// host must be re-enrolled. A parse error is never read as missing.
    #[test]
    fn a_config_that_does_not_parse_with_no_previous_copy_keeps_the_re_enrollment_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "agent_token = \"broken\n").unwrap();

        let (cap, _guard) = captured();
        let err = load(&path).expect_err("does not parse, and no copy");
        assert!(!not_found(&err), "a parse error: {err:#}");
        let log = cap.text();
        let line = the_error_line(&log);
        assert!(line.contains(UNREADABLE_NO_COPY_LINE), "{log}");
        assert!(!line.contains("config missing"), "{log}");
    }

    /// A device on 0.4.2 that has crashed twice: its last good copy (`.prev`) is
    /// the config its last start saved, marked as that start marks it (boot
    /// `7`), and the live file is a save made later in that run. `now` is a
    /// minute after the second crash.
    fn with_a_copy_a_run_marked() -> (tempfile::TempDir, PathBuf, u64) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let mut cfg = test_fixture();
        cfg.last_known_good_version = Some("0.4.1".into());
        cfg.crash_count = 2;
        cfg.last_crash_unix = 1_000_000;
        start_a_run(&mut cfg, Some("7"), false, 1_000_000);
        save(&path, &cfg).expect("the start's save");
        cfg.machine_name = "renamed".into();
        save(&path, &cfg).expect("a later save: rotates the marked config to .prev");
        (dir, path, 1_000_060)
    }

    /// FR-155 P3b (M68, this crate's part) — a read that writes nothing: a
    /// missing or unreadable live file is read from its copy, with the copy's
    /// run marks cleared, and neither file is written.
    #[test]
    fn a_read_of_roots_file_writes_nothing() {
        for unreadable in [false, true] {
            let (_dir, path, _now) = with_a_copy_a_run_marked();
            if unreadable {
                std::fs::write(&path, vec![0u8; 64]).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
            let live = std::fs::read(&path).ok();
            let copy = std::fs::read(prev_path(&path)).unwrap();
            let read = load_without_writing(&path).expect("read from the copy");
            assert_eq!(
                std::fs::read(&path).ok(),
                live,
                "unreadable={unreadable}: the live file as it was"
            );
            assert_eq!(
                std::fs::read(prev_path(&path)).unwrap(),
                copy,
                "the copy as it was"
            );
            assert_eq!(read.machine_name, "host", "the copy's values");
            assert!(!read.last_run_unhealthy, "the copy's run marks cleared");
            assert_eq!(read.last_run_boot, None);
        }
    }

    /// #4157 — a restore clears the run marks the copy carries, missing and
    /// unreadable live file alike, so the next start on the same boot counts no
    /// crash and, at two crashes already, does not roll the device back. The
    /// crash count is the copy's, and a crash of the run started on the
    /// restored config counts, as any crash does.
    #[test]
    fn a_restored_config_brings_no_crash_to_the_next_start() {
        for unreadable in [false, true] {
            let (_dir, path, now) = with_a_copy_a_run_marked();
            let copy = try_load(&prev_path(&path)).expect("the copy");
            assert!(copy.last_run_unhealthy, "the premise: the copy is marked");
            assert_eq!(previous_run(&copy, Some("7"), false), PreviousRun::Crashed);
            if unreadable {
                std::fs::write(&path, vec![0u8; 64]).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }

            let mut restored = load(&path).expect("restored from .prev");
            for cfg in [&restored, &try_load(&path).expect("reinstated")] {
                assert!(!cfg.last_run_unhealthy, "unreadable={unreadable}");
                assert_eq!(cfg.last_run_boot, None, "unreadable={unreadable}");
                assert_eq!(cfg.crash_count, 2, "the copy's count stays");
                assert_eq!(cfg.machine_name, "host", "the copy, not the live file");
            }
            assert_eq!(
                previous_run(&restored, Some("7"), false),
                PreviousRun::Clean
            );
            start_a_run(&mut restored, Some("7"), false, now);
            assert_eq!(restored.crash_count, 2, "unreadable={unreadable}");
            assert!(!should_rollback(&restored, "0.4.2", now));

            // The run on the restored config crashes: the start after it counts it.
            save(&path, &restored).expect("the restored start's save");
            let mut next = load(&path).expect("the live file");
            start_a_run(&mut next, Some("7"), false, now + 60);
            assert_eq!(next.crash_count, 3, "unreadable={unreadable}");
            assert!(should_rollback(&next, "0.4.2", now + 60));
        }
    }

    /// #4157 — a missing config beside a copy that does not load is not
    /// restored, and nothing is written: neither the live file nor the copy.
    #[test]
    fn a_missing_config_with_a_copy_that_does_not_load_leaves_nothing_written() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let prev = prev_path(&path);
        std::fs::write(&prev, "agent_token = \"broken\n").unwrap();

        let (_cap, _guard) = captured();
        assert!(not_found(&load(&path).expect_err("the copy does not load")));
        assert!(!path.exists(), "no live file was written");
        assert_eq!(
            std::fs::read_to_string(&prev).unwrap(),
            "agent_token = \"broken\n"
        );
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("config.toml.prev")]);
    }

    /// #4157 — what a start finds in the last good copy of a missing config,
    /// read as [`load`] would restore it. Asking writes nothing.
    #[test]
    fn previous_copy_reads_the_copy_and_writes_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let prev = prev_path(&path);
        let ask = |want: PreviousCopy| {
            assert_eq!(previous_copy(&path), want);
            assert!(!path.exists(), "{want:?}: no live file was written");
        };
        ask(PreviousCopy::Missing);
        std::fs::write(&prev, "agent_token = \"broken\n").unwrap();
        ask(PreviousCopy::Broken);
        std::fs::write(&prev, vec![0u8; 64]).unwrap();
        ask(PreviousCopy::Broken);
        let blank = AgentConfig::for_person_with_no_enrollment("host").unwrap();
        std::fs::write(&prev, toml::to_string(&blank).unwrap()).unwrap();
        ask(PreviousCopy::NoEnrollment);
        std::fs::write(&prev, toml::to_string(&test_fixture()).unwrap()).unwrap();
        ask(PreviousCopy::Enrolled);
        let copy = std::fs::read(&prev).unwrap();
        let _ = previous_copy(&path);
        assert_eq!(
            std::fs::read(&prev).unwrap(),
            copy,
            "the copy is not changed"
        );
    }

    /// #4379 — [`load_without_restore`] loads the config as it is, and only
    /// it. A config that does not parse, is all NUL or is missing is an error
    /// beside a last good copy [`load`] restores (each case ends with that
    /// restore, to show the copy is one): the copy is not read or written, no
    /// live file is written, and the folder holds what it held. A config that
    /// loads is what [`load`] gives.
    #[test]
    fn load_without_restore_never_reads_or_writes_the_prev() {
        let copy = toml::to_string(&test_fixture()).unwrap();
        let cases: [(&str, Option<Vec<u8>>); 3] = [
            ("not TOML", Some(b"agent_token = \"broken\n".to_vec())),
            ("all NUL", Some(vec![0u8; 64])),
            ("missing", None),
        ];
        for (case, live) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("config.toml");
            let prev = prev_path(&path);
            std::fs::write(&prev, &copy).unwrap();
            if let Some(bytes) = &live {
                std::fs::write(&path, bytes).unwrap();
            }
            let names = || {
                let mut names: Vec<_> = std::fs::read_dir(dir.path())
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect();
                names.sort();
                names
            };
            let before = names();
            let (_cap, _guard) = captured();
            let err = load_without_restore(&path).expect_err(case);
            assert_eq!(not_found(&err), live.is_none(), "{case}: {err:#}");
            assert_eq!(std::fs::read(&path).ok(), live, "{case}: the live file");
            assert_eq!(std::fs::read_to_string(&prev).unwrap(), copy, "{case}");
            assert_eq!(names(), before, "{case}");
            let restored = load(&path).expect("load restores the copy");
            assert_eq!(restored.agent_token, test_fixture().agent_token, "{case}");
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, &copy).unwrap();
        let loaded = load_without_restore(&path).expect("a config that loads");
        assert_eq!(
            toml::to_string(&loaded).unwrap(),
            toml::to_string(&load(&path).unwrap()).unwrap()
        );
    }

    /// #3116 — the same on a real file system: a config in a directory this
    /// process may not open is `Denied`, and a directory it may not write fails
    /// the probe that runs before an enrollment token is spent. Root reads and
    /// writes past any mode, so as root there is nothing to see.
    #[cfg(unix)]
    #[test]
    fn a_closed_directory_is_denied_and_fails_the_write_probe() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("roomler");
        let path = sub.join("config.toml");
        save(&path, &test_fixture()).expect("save");
        assert!(probe_writable(&path).is_ok(), "an open directory");

        let mode = |m: u32| std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(m));
        mode(0o000).unwrap();
        let root = std::fs::read(&path).is_ok();
        let base = read_merge_base(&path);
        mode(0o500).unwrap();
        let probe = probe_writable(&path);
        mode(0o700).unwrap();
        if root {
            return;
        }
        assert!(matches!(base, MergeBase::Denied { .. }), "{base:?}");
        assert_eq!(
            probe.expect_err("no write").kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            std::fs::read_dir(&sub).unwrap().count(),
            1,
            "the probe leaves nothing behind"
        );
    }

    /// #3116 — a startup save lands while the file is the daemon's own copy,
    /// and is refused once another process has written it. The setup wizard
    /// wrote the folded enrollment a second after the MSI restarted the
    /// service; the worker's first startup save put the copy it had loaded
    /// before the reinstall back over it.
    #[test]
    fn a_startup_save_never_writes_over_a_newer_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let mut before = test_fixture();
        before.agent_token = "OLD".into();
        save(&path, &before).expect("the install before the reinstall");

        // The daemon loads it and saves its own changes twice: both land.
        let mut cfg = load(&path).expect("load");
        let mut writes = StartupWrites::after_load(&path);
        mark_run_starting(&mut cfg);
        writes.save(&cfg).expect("the daemon's first save");
        cfg.overlay_wg_secret_key = Some("KEY".into());
        writes.save(&cfg).expect("its second, over its own first");
        assert_eq!(
            load(&path).unwrap().overlay_wg_secret_key.as_deref(),
            Some("KEY")
        );

        // The wizard writes the folded enrollment.
        let mut folded = load(&path).unwrap();
        folded.agent_token = "NEW".into();
        save(&path, &folded).expect("the wizard's write");
        let wizard = std::fs::read(&path).unwrap();

        // The daemon's next startup save is refused; the file stays the wizard's.
        let err = writes.save(&cfg).expect_err("refused");
        assert!(format!("{err:#}").contains("changed on disk"), "{err:#}");
        assert_eq!(std::fs::read(&path).unwrap(), wizard);
        assert_eq!(load(&path).unwrap().agent_token, "NEW");
    }

    /// #3116 — a config removed while the daemon starts (an unenroll, an
    /// uninstall) is not brought back by a startup save.
    #[test]
    fn a_startup_save_never_recreates_a_removed_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        save(&path, &test_fixture()).expect("save");
        let cfg = load(&path).expect("load");
        let mut writes = StartupWrites::after_load(&path);
        std::fs::remove_file(&path).unwrap();
        assert!(writes.save(&cfg).is_err());
        assert!(!path.exists());
    }

    /// FR-43 P3a — a GUI worker's view holds no enrollment and no host role,
    /// because the root holds them and a second one on the machine would be a
    /// defect, and it keeps the person's session knobs, which are why it reads
    /// the file at all.
    #[test]
    fn a_workers_view_drops_every_enrollment_and_keeps_the_persons_knobs() {
        let mut file = test_fixture();
        file.ephemeral = true;
        file.orgs = vec![OrgEntry {
            label: "acme".into(),
            server_url: "https://b.invalid".into(),
            ws_url: None,
            agent_token: "tok-acme".into(),
            agent_id: "aid-acme".into(),
            tenant_id: "t-acme".into(),
            enabled: true,
            overlay_mode: OrgOverlayMode::Off,
            overlay_wg_secret_key: None,
            overlay_wg_key_epoch: 0,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: Vec::new(),
            netstack_socks_port: None,
        }];
        file.overlay_enabled = true;
        file.overlay_wg_secret_key = Some("WG".into());
        file.ssh_enabled = true;
        file.exec_enabled = true;
        file.remote_config_enabled = true;
        file.external_access_enabled = true;
        file.auto_update = Some(true);
        file.crash_count = 3;
        file.rollback_attempted = true;
        file.auto_grant_session = false;
        file.keep_busy_enabled = true;
        file.record_remote_enabled = true;
        file.rc_clipboard = roomler_ai_remote_control::models::FeaturePolicy::Off;

        let view =
            file.for_unenrolled_worker("http://127.0.0.1:1", "ws://127.0.0.1:1/ws", "SECRET");

        // Its signalling loop dials the stand-in, with the stand-in's secret.
        assert_eq!(view.server_url, "http://127.0.0.1:1");
        assert_eq!(view.ws_url.as_deref(), Some("ws://127.0.0.1:1/ws"));
        assert_eq!(view.agent_token, "SECRET");
        // No enrollment of any kind.
        assert!(view.agent_id.is_empty());
        assert!(view.tenant_id.is_empty());
        assert!(!view.ephemeral);
        assert!(view.orgs.is_empty());
        assert!(!view.has_primary_enrollment());
        // No host role, and no updater: the root owns the package.
        assert!(!view.overlay_enabled);
        assert_eq!(view.overlay_wg_secret_key, None);
        assert!(!view.ssh_enabled);
        assert!(!view.exec_enabled);
        assert!(!view.remote_config_enabled);
        assert!(!view.external_access_enabled);
        assert_eq!(view.auto_update, Some(false));
        assert_eq!(view.crash_count, 0);
        assert!(!view.rollback_attempted);
        // The person's own.
        assert!(!view.auto_grant_session);
        assert!(view.keep_busy_enabled);
        assert!(view.record_remote_enabled);
        assert_eq!(view.rc_clipboard, file.rc_clipboard);
        assert_eq!(view.machine_name, file.machine_name);
    }

    /// FR-43 P3a — the file a person with no enrollment gets: it loads, in a
    /// directory that wasn't there, reads as not enrolled, and holds a setting.
    #[test]
    fn a_blank_persons_file_loads_and_reads_as_no_enrollment() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("first-run").join("config.toml");
        let mut blank = AgentConfig::for_person_with_no_enrollment("mac").expect("blank");
        blank.keep_busy_enabled = true;
        save(&path, &blank).expect("save");

        let loaded = load(&path).expect("load");
        assert_eq!(loaded.machine_name, "mac");
        assert!(loaded.keep_busy_enabled);
        assert!(!loaded.has_primary_enrollment());
        assert!(
            test_fixture().has_primary_enrollment(),
            "control: an enrolled file reads as one"
        );
    }

    /// FR-43 P3a — a worker's startup saves leave the person's file as it was,
    /// so their token survives for the switch's off. The control is the ordinary
    /// startup save, which would have put the view over it.
    #[test]
    fn a_read_only_startup_save_leaves_the_file_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        let mut file = test_fixture();
        file.agent_token = "THE-PERSONS".into();
        save(&path, &file).expect("save");
        let on_disk = std::fs::read(&path).unwrap();
        let view = load(&path).unwrap().for_unenrolled_worker(
            "http://127.0.0.1:1",
            "ws://127.0.0.1:1/ws",
            "SECRET",
        );

        let mut writes = StartupWrites::read_only(&path);
        writes.save(&view).expect("a save that writes nothing");
        assert_eq!(std::fs::read(&path).unwrap(), on_disk);

        let mut writes = StartupWrites::after_load(&path);
        writes.save(&view).expect("the ordinary save");
        assert_eq!(load(&path).unwrap().agent_token, "SECRET", "control");
    }
}
