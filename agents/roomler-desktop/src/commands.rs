// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Tauri `invoke` command handlers — thin glue between the SPA's
//! JavaScript and the agent's library / CLI.
//!
//! Each #[tauri::command] returns a JSON-serialisable result; tauri
//! marshals Result<T, String> into a promise that resolves to T on
//! Ok and rejects with the String on Err. The HTML/JS layer in
//! `src/front/` consumes these via `window.__TAURI__.core.invoke`.

use roomler_localapi::{self as localapi, ConsentRequest, FlowInfo, NodeStatus, PeerInfo};
use roomler_node_core::config::{self, AgentConfig};
use roomler_node_core::enrollment::{self, EnrollInputs};
use roomler_node_core::{logging, notify};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// What the SPA shows on the status page. Returned from
/// [`cmd_status`]. All fields are JSON-friendly primitives so the
/// front-end doesn't need to know about Rust types.
#[derive(Debug, Serialize)]
pub struct StatusReport {
    pub enrolled: bool,
    /// #4020 — whether this device is enrolled cannot be known: no config
    /// this person reads holds an enrollment, the device service's own config
    /// is there where they may not read it ([`ServiceConfig`]), and no
    /// service named one. `enrolled` is `false` then, and the pages read it
    /// as the service being offline, never as "Not enrolled": no set-up
    /// offer. Until #4020 an enrolled Linux system install with its service
    /// stopped, and a one-row Mac for a missed answer, offered set-up.
    pub enrollment_unknown: bool,
    pub agent_id: Option<String>,
    pub tenant_id: Option<String>,
    pub server_url: Option<String>,
    pub device_name: Option<String>,
    pub agent_version: String,
    pub config_schema_version: Option<String>,
    pub service_running: bool,
    /// `"scmService"` (Windows' SCM service) · `"scheduledTask"` (a per-user
    /// Scheduled Task, or a Mac's LaunchAgent) · `"systemDaemon"` (#2871: a
    /// Linux `roomlerd.service` or a Mac's `com.roomler.daemon` root daemon)
    /// · `"none"`.
    pub service_kind: String,
    pub attention: Option<String>,
    /// S1b — the sentinel's human message + machine reason, so the
    /// Overview can say WHAT needs attention (and offer a re-enroll
    /// action) instead of just printing a file path.
    pub attention_message: Option<String>,
    pub attention_reason: Option<String>,
    pub log_dir: String,
    pub config_dir: String,
    /// Both a machine-global AND a per-user config exist — a split-brain
    /// install (e.g. an old per-user enrollment left behind under an SCM
    /// service). The Settings view surfaces it so the stale copy gets
    /// cleaned up instead of silently shadowing.
    pub config_split: bool,
}

/// Read current agent config + probe service state for the status view. Never
/// errors — missing config = `enrolled: false`, and an enrollment that cannot
/// be read is `enrollment_unknown` (#4020).
///
/// ASYNC so the blocking service-state probe runs OFF the main (UI) thread:
/// Tauri runs synchronous commands on the main thread, and `status.js` polls
/// this every 10 s. `probe_service_state()` spawns + waits on the console-mode
/// agent CLI TWICE, so a synchronous `cmd_status` froze the whole webview for a
/// couple of seconds every 10 s (field-observed on rc.156). Off-loading it to
/// the blocking pool keeps the tray responsive.
#[tauri::command]
pub async fn cmd_status() -> StatusReport {
    let mut report = tokio::task::spawn_blocking(status_report)
        .await
        .unwrap_or_else(|_| status_report());
    // #1701 — the file said "not enrolled"; ask the daemon before believing it.
    if !report.enrolled {
        let answer = daemon_node_status().await;
        take_daemon_word(&mut report, answer.as_ref());
    }
    report
}

/// #1701 — `answer`, the daemon's `status`, settles a report whose files hold
/// no enrollment when it names one ([`daemon_identity`]). No answer, or one
/// that names none, leaves the report as the files left it: not enrolled, or,
/// #4020, `enrollment_unknown`. A one-row Mac's screen worker answers with no
/// name when the root half did not answer it (FR-43 P3a): a missed answer,
/// never an un-enrollment, because the worker lives only while its root
/// daemon does (#2987).
fn take_daemon_word(report: &mut StatusReport, answer: Option<&NodeStatus>) {
    if let Some(id) = answer.and_then(daemon_identity) {
        apply_daemon_identity(report, id);
    }
}

/// The blocking status-probe body — run on the blocking pool by [`cmd_status`],
/// and directly by the (already-async, user-triggered) enroll commands.
fn status_report() -> StatusReport {
    let service = probe_service_state();
    let own = load_optional_config(service.0 == "scmService");
    status_report_from(Platform::HERE, service, own, ServiceConfig::of_held)
}

/// [`status_report`] from what it read: the device service's kind and state
/// ([`probe_service_state`]), this person's own config (`own`, as
/// [`load_optional_config`] loaded it), and `stat`, which says whether the
/// device service's own config is there where this person may not read it
/// ([`ServiceConfig`]). It is asked only when `own` holds no enrollment and
/// [`enrollment_held_at`] names that config for `platform`.
fn status_report_from(
    platform: Platform,
    (service_kind, service_running): (String, bool),
    own: Option<AgentConfig>,
    stat: impl FnOnce(HeldAt) -> ServiceConfig,
) -> StatusReport {
    let is_scm = service_kind == "scmService";
    // FR-43 P3a — a person's file on a one-row Mac holds their settings and no
    // enrollment. That reads as no file, so `cmd_status` asks the daemon.
    let own_without_enrollment = own.as_ref().is_some_and(|c| !c.has_primary_enrollment());
    let cfg = own.filter(AgentConfig::has_primary_enrollment);
    // #4020 — and the device service's own config, which this person may not
    // read: is it there? Only whether it is; it is never read.
    let held = match enrollment_held_at(platform, &service_kind, own_without_enrollment) {
        Some(at) if cfg.is_none() => stat(at),
        _ => ServiceConfig::Absent,
    };
    // S1b — read BOTH sentinel locations (per-user + machine-global) and
    // parse message/reason; the old path-only read missed a SystemContext
    // host's machine-global sentinel entirely.
    let attention_info = notify::read_any_attention();
    let attention = attention_info
        .as_ref()
        .map(|i| i.path.to_string_lossy().into_owned());
    StatusReport {
        enrolled: cfg.is_some(),
        enrollment_unknown: cfg.is_none() && held.may_hold_an_enrollment(),
        agent_id: cfg.as_ref().map(|c| c.agent_id.clone()),
        tenant_id: cfg.as_ref().map(|c| c.tenant_id.clone()),
        server_url: cfg.as_ref().map(|c| c.server_url.clone()),
        device_name: cfg.as_ref().map(|c| c.machine_name.clone()),
        agent_version: env!("CARGO_PKG_VERSION").to_string(),
        config_schema_version: cfg.as_ref().and_then(|c| c.config_schema_version.clone()),
        service_running,
        service_kind,
        attention,
        attention_message: attention_info.as_ref().map(|i| i.message.clone()),
        attention_reason: attention_info.and_then(|i| i.reason),
        log_dir: resolve_log_dir_string(is_scm),
        config_dir: resolve_config_dir_string(is_scm),
        config_split: config_split_detected(),
    }
}

/// What the daemon says about its own enrollment (#1701).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DaemonIdentity {
    agent_id: String,
    tenant_id: String,
    server_url: Option<String>,
    device_name: String,
}

/// An enrolled daemon names its node and its tenant — it only serves the
/// LocalAPI once it has loaded an enrolled config — so both must be present.
/// The primary org carries the agent id and server the file would have.
fn daemon_identity(s: &NodeStatus) -> Option<DaemonIdentity> {
    let tenant_id = s.tenant_id.clone().filter(|t| !t.is_empty())?;
    if s.node_id.is_empty() {
        return None;
    }
    let primary = s.orgs.iter().find(|o| o.primary);
    Some(DaemonIdentity {
        agent_id: primary
            .and_then(|o| o.agent_id.clone())
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| s.node_id.clone()),
        tenant_id,
        server_url: primary
            .map(|o| o.server_url.clone())
            .filter(|u| !u.is_empty()),
        device_name: s.name.clone(),
    })
}

/// Fill a report the config FILE could not answer with the daemon's word.
///
/// ⚠️ #1701: on a SystemContext install the config sits in
/// `%PROGRAMDATA%\roomler\roomler\`, which W4(c) restricts to SYSTEM +
/// Administrators — rightly, it holds the agent token — so the companion,
/// the signed-in user on a filtered token, gets access denied, and
/// `enrolled` read `false` on an enrolled, connected device: the Welcome
/// said "Not enrolled yet" and disabled Enable. The file stays the first
/// source (the only one while the daemon is down); the daemon never
/// overrides it.
fn apply_daemon_identity(report: &mut StatusReport, id: DaemonIdentity) {
    if report.enrolled {
        return;
    }
    report.enrolled = true;
    // #4020 — the daemon named it, so it is known.
    report.enrollment_unknown = false;
    report.agent_id = Some(id.agent_id);
    report.tenant_id = Some(id.tenant_id);
    report.server_url = id.server_url;
    report.device_name = Some(id.device_name);
}

/// #4020 — the OS this build runs on, as the rule of where the device service
/// holds an enrollment reads it ([`enrollment_held_at`]). A value rather than
/// `cfg!` alone, so that every platform's rule is tested on every lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    Windows,
    Linux,
    Mac,
}

impl Platform {
    const HERE: Self = if cfg!(windows) {
        Self::Windows
    } else if cfg!(target_os = "macos") {
        Self::Mac
    } else {
        Self::Linux
    };
}

/// #4020 — the device service's own config, where its person may not read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldAt {
    /// Windows: the machine-wide service's machine-global config
    /// (`config::machine_global_config_path`). Its folder is SYSTEM's and the
    /// Administrators' alone (#3609).
    MachineGlobal,
    /// [`ROOT_CONFIG`]: a Linux system install's, or a Mac's root half's.
    RootConfig,
}

/// #4020 — the root daemon's config: the `--config` of the packaged
/// `roomlerd.service` on Linux (`appdirs::system_config_path`) and of
/// `com.roomler.daemon.plist` on a Mac (roomlerd's `one_row::ROOT_CONFIG`).
/// `roomlerd enroll` and `install.sh` make its folder `0755`, and the file
/// `0600`: its person can see that it is there, and cannot read it.
const ROOT_CONFIG: &str = "/etc/roomler/config.toml";

impl HeldAt {
    /// Where it is on this OS; `None` for the machine-global config off
    /// Windows, which names none.
    fn path(self) -> Option<PathBuf> {
        match self {
            #[cfg(windows)]
            HeldAt::MachineGlobal => Some(config::machine_global_config_path()),
            #[cfg(not(windows))]
            HeldAt::MachineGlobal => None,
            HeldAt::RootConfig => Some(PathBuf::from(ROOT_CONFIG)),
        }
    }
}

/// #4020 — where the device service holds this host's enrollment, when the
/// config this person reads holds none: the config to look for.
///
/// - **Windows**: the machine-global one, when the machine-wide service is
///   registered (`scmService`), as [`active_config`] looks for it. A
///   per-user install with a machine copy left behind is not asked.
/// - **Linux**: [`ROOT_CONFIG`], when the root unit is registered
///   (`systemDaemon`). A per-user install is not asked.
/// - **A Mac**: [`ROOT_CONFIG`], when the person's own file is there and holds
///   no enrollment: the one-row layout, where the root half holds the device's
///   (FR-43 P3a). A two-row Mac whose per-user half is not enrolled has no
///   such file, and is still offered set-up.
///
/// ⚠️ A registered service that is not running is no sign of an enrollment:
/// a daemon with no config exits ("no config found … Run 'roomlerd enroll'
/// first"), so a fresh system install's service is registered and stopped.
/// Only the config being there is, so the service's state never decides it.
fn enrollment_held_at(
    platform: Platform,
    service_kind: &str,
    own_without_enrollment: bool,
) -> Option<HeldAt> {
    match platform {
        Platform::Windows => (service_kind == "scmService").then_some(HeldAt::MachineGlobal),
        Platform::Linux => (service_kind == "systemDaemon").then_some(HeldAt::RootConfig),
        Platform::Mac => own_without_enrollment.then_some(HeldAt::RootConfig),
    }
}

/// #4020 — what a `stat` of the device service's own config ([`HeldAt`])
/// answers its person. Never a read: the file is the service's, and it holds
/// the agent token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceConfig {
    /// Not there (`NotFound`, or any answer that is not a yes): the service
    /// holds no enrollment, and a host not enrolled yet reads "Not enrolled".
    Absent,
    /// There. On Linux and a Mac its folder (`0755`) lets the person see it,
    /// and its mode (`0600`, root's) does not let them read it.
    There,
    /// The folder does not say (`PermissionDenied`). On Windows that is the
    /// answer for a file that is there: the machine-global folder answers
    /// `NotFound` for one that is not (measured with a basic-user token). On
    /// Linux or a Mac it is a folder closed to the person (`0700`, as the
    /// legacy-config migration makes it, or under a restrictive umask), which
    /// answers it whatever is inside. Counted as there: every path that
    /// closes the folder comes with a config.
    Closed,
}

impl ServiceConfig {
    /// A `stat` of `path`, logging nothing: it runs on every status poll.
    fn of(path: &Path) -> Self {
        match std::fs::metadata(path) {
            Ok(_) => Self::There,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Self::Closed,
            Err(_) => Self::Absent,
        }
    }

    /// [`Self::of`] the config `at` names on this OS.
    fn of_held(at: HeldAt) -> Self {
        at.path().map_or(Self::Absent, |path| Self::of(&path))
    }

    /// Whether the service may hold an enrollment that its person cannot read.
    fn may_hold_an_enrollment(self) -> bool {
        self != Self::Absent
    }
}

/// The daemon's `status`, best-effort: a daemon that is down simply leaves
/// the file's answer standing.
async fn daemon_node_status() -> Option<NodeStatus> {
    let mut client = localapi::connect().await.ok()?;
    client.status().await.ok()
}

/// [`daemon_node_status`], for code on the blocking pool.
fn daemon_node_status_blocking() -> Option<NodeStatus> {
    tauri::async_runtime::block_on(daemon_node_status())
}

/// The daemon log directory to show / open. `logging::log_dir()` only works IN
/// the agent process (its `LOG_DIR` OnceLock); the desktop app never runs that
/// setup, so it computes the path directly. An SCM/SYSTEM service writes to the
/// deterministic machine-global dir (`appdirs::service_log_dir` =
/// `%PROGRAMDATA%\...\service-logs`) — used exactly when an SCM service is the
/// registered flavour. Keyed on the flavour, NOT dir-existence: a
/// flavour-switched box can carry a stale (SYSTEM-ACL'd, undeletable) service
/// dir forever, which must not shadow the per-user daemon's real logs.
fn resolve_log_dir_path(is_scm: bool) -> Option<PathBuf> {
    #[cfg(windows)]
    if is_scm {
        return Some(roomler_node_core::appdirs::service_log_dir());
    }
    #[cfg(not(windows))]
    let _ = is_scm;
    logging::log_dir().or_else(logging::resolve_log_dir)
}

fn resolve_log_dir_string(is_scm: bool) -> String {
    resolve_log_dir_path(is_scm)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "(unknown)".to_string())
}

/// The config the companion reads ([`active_config`]): where it is, and what
/// it holds.
#[derive(Debug)]
enum ActiveConfig {
    /// The person's own per-user config, read and written by its path.
    /// `machine_not_used`: why the machine config, which is there, is not
    /// used.
    PerUser {
        path: PathBuf,
        machine_not_used: Option<String>,
    },
    /// The machine config, judged the machine's as found, and what the open
    /// that was judged held.
    #[cfg_attr(not(windows), allow(dead_code))]
    Machine {
        path: PathBuf,
        held: Result<Box<AgentConfig>, String>,
    },
}

impl ActiveConfig {
    /// The person's own per-user config at `path`.
    fn persons(path: PathBuf) -> Self {
        Self::PerUser {
            path,
            machine_not_used: None,
        }
    }

    /// Where it is: what a save writes, and the folder the page shows.
    fn path(&self) -> &PathBuf {
        match self {
            Self::PerUser { path, .. } | Self::Machine { path, .. } => path,
        }
    }

    /// What it holds. No file there is `Ok(None)` ([`load_if_there`]). The
    /// machine config is what its judged open held: it is not read again, and
    /// nothing is recovered or written.
    fn load(&self) -> Result<Option<AgentConfig>, String> {
        match self {
            Self::PerUser { path, .. } => load_if_there(path),
            Self::Machine { held, .. } => held
                .as_ref()
                .map(|cfg| Some(AgentConfig::clone(cfg)))
                .map_err(|e| format!("Loading config: {e}")),
        }
    }
}

/// The config file the daemon on this host actually reads. Mirrors the role
/// rung of the daemon's own `pick_config_path` ladder: only a machine-wide
/// (SCM/SystemContext) service reads the machine-global `%PROGRAMDATA%` config
/// — a per-user daemon reads the per-user default ALWAYS, so a stale
/// machine-global file left behind by an old perMachine install must never
/// shadow it. The choice is [`active_config_in`], over a machine tree a test
/// can make.
fn active_config(is_scm: bool) -> Result<ActiveConfig, String> {
    let default = config::default_config_path().map_err(|e| format!("Config path: {e}"))?;
    #[cfg(windows)]
    {
        active_config_in(
            is_scm,
            &roomler_node_core::machine_tree::MachineTree::here(),
            default,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = is_scm;
        Ok(ActiveConfig::persons(default))
    }
}

/// [`active_config`] with the machine config under `tree` and the person's
/// own at `per_user`. A per-user install never looks at the machine config.
/// A machine-wide service's companion uses the machine config only when this
/// process judged it the machine's as found, by the rule `roomlerd re-enroll`
/// loads it with, through the one open it reads it by
/// ([`config::read_machine_config`]), with the check always on, whatever
/// `ROOMLERD_MACHINE_TREE_CHECK` reads (that switch is the service's).
/// Choosing and reading it repairs nothing, reads no copy and writes nothing.
///
/// With no machine config the person's own is used: the service runs on it
/// until a machine enrollment is written (#3387). With one this process may
/// not read, the person's own as well; where that holds no enrollment, the
/// status takes the device service's word. With one that was not the
/// machine's as found, the person's own too, as the service runs on such a
/// host, and one WARN says so. One that does not open for another reason is
/// an error that says to try again.
#[cfg(windows)]
fn active_config_in(
    is_scm: bool,
    tree: &roomler_node_core::machine_tree::MachineTree,
    per_user: PathBuf,
) -> Result<ActiveConfig, String> {
    use config::MachineConfig;
    if !is_scm {
        return Ok(ActiveConfig::persons(per_user));
    }
    match config::read_machine_config(tree, roomler_node_core::machine_tree::Switches::ON) {
        MachineConfig::TheMachines(held) => Ok(ActiveConfig::Machine {
            path: tree.config(),
            held,
        }),
        MachineConfig::Absent | MachineConfig::Denied(_) => Ok(ActiveConfig::persons(per_user)),
        MachineConfig::NotTheMachines(why) => {
            note_machine_config_not_used(&tree.config(), &why, &per_user);
            Ok(ActiveConfig::PerUser {
                path: per_user,
                machine_not_used: Some(why),
            })
        }
        MachineConfig::Failed(why) => Err(format!(
            "The machine-wide configuration at {} could not be opened ({why}). Try again.",
            tree.config().display()
        )),
    }
}

/// The WARN of a machine config at `path` that is not used (`why`), with the
/// person's own config at `per_user` used instead: once a path and reason per
/// process, as the status chooses the config at every poll.
#[cfg(windows)]
fn note_machine_config_not_used(path: &Path, why: &str, per_user: &Path) {
    static NOTED: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let seen = (path.to_path_buf(), why.to_string());
    if noted.contains(&seen) {
        return;
    }
    noted.push(seen);
    tracing::warn!(
        path = %path.display(),
        reason = %why,
        config = %per_user.display(),
        "machine config: not the machine's as found, so this person's own config is used"
    );
}

/// Is `path` the machine-global config? (`machine_global_config_path` is
/// Windows-only — a `cfg!(windows) &&` runtime check would still fail to
/// COMPILE the call on Linux CI.)
fn is_machine_global(path: &Path) -> bool {
    #[cfg(windows)]
    {
        path == config::machine_global_config_path()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Both configs present ⇒ split-brain (see `StatusReport::config_split`).
fn config_split_detected() -> bool {
    #[cfg(windows)]
    {
        let per_user = config::default_config_path()
            .map(|p| p.exists())
            .unwrap_or(false);
        per_user && config::machine_global_config_path().exists()
    }
    #[cfg(not(windows))]
    false
}

/// The config directory to show / open — the parent of [`active_config`]'s.
fn resolve_config_dir_path(is_scm: bool) -> Option<PathBuf> {
    active_config(is_scm)
        .ok()
        .and_then(|active| active.path().parent().map(Path::to_path_buf))
}

fn resolve_config_dir_string(is_scm: bool) -> String {
    resolve_config_dir_path(is_scm)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "(unknown)".to_string())
}

/// Contextualise a config-save failure: writing the machine-global config from
/// a non-elevated desktop app is expected to be denied — say so instead of
/// leaving a bare os-error.
fn explain_save_error(err: impl std::fmt::Display, path: &Path, machine_global: bool) -> String {
    if machine_global {
        format!(
            "Saving config at {}: {err}. This is the machine-wide configuration — \
             administrator rights are required (run the desktop app elevated, or \
             use the `roomlerd` CLI from an elevated shell).",
            path.display()
        )
    } else {
        format!("Saving config at {}: {err}", path.display())
    }
}

/// What the "Devices" page renders (unification P2). Read from the running
/// daemon over the LocalAPI. `available` = the daemon's local control endpoint
/// was reachable; the nested `status.connected` is the SEPARATE daemon↔server
/// link. All JSON-friendly (the `localapi` wire types are `Serialize`).
#[derive(Debug, Serialize)]
pub struct DeviceView {
    /// The daemon's LocalAPI pipe/socket was reachable.
    pub available: bool,
    /// Why not, when `available` is false: `"daemon_unreachable"` (pipe absent —
    /// the agent isn't running) or `"connect_error"` (other I/O).
    pub reason: Option<String>,
    /// This node's status, when reachable.
    pub status: Option<NodeStatus>,
    /// Peers with their current connection type (empty when the overlay is off
    /// or the daemon is disconnected from the server).
    pub peers: Vec<PeerInfo>,
    /// #1363 — MagicDNS's state in words, from `DnsStatus::health`: the same
    /// words `roomler status` prints, so the two can never disagree. `None`
    /// when the daemon publishes no DNS status.
    pub dns_health: Option<String>,
}

impl DeviceView {
    fn unavailable(reason: &str) -> Self {
        Self {
            available: false,
            reason: Some(reason.to_string()),
            status: None,
            peers: Vec::new(),
            dns_health: None,
        }
    }
}

/// #1363 — the DNS section's line for `status`, read at this moment.
fn dns_health_line(status: &NodeStatus) -> Option<String> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    status.dns.as_ref().map(|d| d.health(now_ms).one_line())
}

/// Read the live device view from the daemon over the LocalAPI. NEVER errors
/// (mirrors [`cmd_status`]): if the agent isn't running the pipe/socket is
/// absent, and this returns `available:false` + a `reason` so the SPA renders a
/// clean "device service not running" state instead of a rejected promise. On
/// success it issues `status` then `peers` on ONE connection.
///
/// #4020 — through [`connect_service`], so a stopped service on a Linux system
/// install or a Mac reads `daemon_unreachable`, not `connect_error`.
#[tauri::command]
pub async fn cmd_device_view() -> DeviceView {
    device_view(connect_service().await).await
}

/// [`cmd_device_view`] after its connect: `connected` is the connect's
/// result.
async fn device_view(connected: std::io::Result<localapi::Client>) -> DeviceView {
    const SURFACE: &str = "device_view";
    let mut client = match connected {
        Ok(c) => c,
        Err(e) => {
            let reason = if e.kind() == std::io::ErrorKind::NotFound {
                "daemon_unreachable"
            } else {
                "connect_error"
            };
            refresh_failed(SURFACE, describe_io("connect", &e));
            return DeviceView::unavailable(reason);
        }
    };
    let status = match client.status().await {
        Ok(s) => s,
        // Reached the endpoint but the exchange failed (daemon shutting down,
        // protocol error) — treat as unreachable for the UI.
        Err(e) => {
            refresh_failed(SURFACE, describe_io("status", &e));
            return DeviceView::unavailable("daemon_unreachable");
        }
    };
    // Peers are best-effort: a status-ok / peers-fail shouldn't blank the view.
    let peers = match client.peers().await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %describe_io("peers", &e), "device view: peers unavailable");
            Vec::new()
        }
    };
    refresh_ok(SURFACE);
    DeviceView {
        available: true,
        reason: None,
        dns_health: dns_health_line(&status),
        status: Some(status),
        peers,
    }
}

/// A live ICMP-ping result over the netstack — returned from [`cmd_ping`] for the
/// SPA's per-peer Ping button. `rtt_ms` is the userspace round-trip time.
#[derive(Debug, Serialize)]
pub struct PingResult {
    pub overlay_ip: String,
    pub rtt_ms: f64,
}

/// `cmd_ping(target, timeoutMs?, preferV6?)` — ICMP-ping an overlay peer (by
/// name or IP) over the userspace netstack via the daemon's LocalAPI. Mirrors
/// [`cmd_device_view`]'s connect pattern; a missing daemon or a daemon-side error
/// (unknown peer / timeout / "not a netstack node") rejects with a user-facing
/// string the SPA shows on the button. `preferV6` resolves a name target to the
/// peer's derived overlay IPv6.
#[tauri::command]
pub async fn cmd_ping(
    target: String,
    timeout_ms: Option<u64>,
    prefer_v6: Option<bool>,
) -> Result<PingResult, String> {
    let mut client = connect_service().await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            "device service not running".to_string()
        } else {
            format!("connecting to the device service: {e}")
        }
    })?;
    let (overlay_ip, rtt_ms) = client
        .ping(
            &target,
            timeout_ms.unwrap_or(3000),
            prefer_v6.unwrap_or(false),
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(PingResult { overlay_ip, rtt_ms })
}

/// First-time enrollment flow. Args mirror the CLI's `roomlerd
/// enroll --server --token --name`. On success writes config.toml +
/// returns a redacted `StatusReport` (no agent_token).
#[tauri::command]
pub async fn cmd_enroll(
    server: String,
    token: String,
    device_name: String,
) -> Result<StatusReport, String> {
    let trimmed_token = token.trim().to_string();
    let trimmed_name = device_name.trim().to_string();
    if trimmed_token.is_empty() {
        return Err("Enrollment token is empty".to_string());
    }
    if trimmed_name.is_empty() {
        return Err("Device name is empty".to_string());
    }
    // S1b — target the config the daemon actually READS. The old
    // unconditional per-user write meant "re-enroll" via Onboarding on an
    // SCM install landed in a file the daemon ignores — manufacturing the
    // exact split-brain the Settings banner warns about.
    let is_scm = tokio::task::spawn_blocking(|| probe_service_state().0 == "scmService")
        .await
        .unwrap_or(false);
    let path = active_config(is_scm)?.path().clone();
    let machine_id = roomler_node_core::machine::derive_machine_id(&path);
    let cfg = enrollment::enroll(EnrollInputs {
        server_url: &server,
        enrollment_token: &trimmed_token,
        machine_id: &machine_id,
        machine_name: &trimmed_name,
        // FR-102 P3 — a person pasted a token into the companion's form: the
        // package got here some other way, and this enroll is by hand.
        install: Some(enrollment::InstallInfo::new(
            enrollment::InstallMethod::Manual,
            enrollment::InstallScope::Unknown,
        )),
        // #3565 — the companion names itself, with its own version, which
        // need not be the daemon's.
        program: companion_program(),
    })
    .await
    // #4865 — a request that ran out of its bound says so, and what to do.
    // The page puts "Enrollment failed: " before what this returns
    // (`front/onboarding.js`), so it is not said here a second time.
    .map_err(|e| {
        format!(
            "{:#}",
            enrollment::explained(e, enrollment::Asked::CompanionEnroll)
        )
    })?;
    config::save(&path, &cfg).map_err(|e| format!("Saving config: {e}"))?;
    Ok(status_report())
}

/// #3565 — the companion's enroll and re-enroll name the companion, with the
/// version it was built as. The server keeps it as how the device was
/// enrolled; the device's version is its daemon's own, from its hello.
fn companion_program() -> enrollment::EnrollingProgram {
    enrollment::EnrollingProgram::new(
        enrollment::EnrollingProgramName::RoomlerDesktop,
        env!("CARGO_PKG_VERSION"),
    )
}

/// FR-43 P3a, #3996 — what a re-enroll says when this account's config holds
/// no enrollment, or is not there: the device service holds it. A one-row
/// Mac's person has a file with no enrollment in it, which the screen worker
/// writes at its first start; a Windows background-service install's person
/// has no file, and the machine-wide one only administrators read.
fn enrollment_elsewhere() -> String {
    if cfg!(target_os = "macos") {
        "The root daemon holds this Mac's enrollment. Refresh it with \
         `sudo roomlerd re-enroll --token <token>`."
    } else if cfg!(windows) {
        "The device service holds this device's enrollment, in its machine-wide \
         configuration. Refresh it from an elevated shell with \
         `roomlerd re-enroll --token <token>`."
    } else {
        "The device service holds this device's enrollment, in its system \
         configuration. Refresh it with `sudo roomlerd re-enroll --token <token>`."
    }
    .to_string()
}

/// Refresh the token using an existing config. Mirrors the CLI's
/// `re-enroll --token` subcommand. Targets the config the daemon
/// actually reads (machine-global first) — writing the per-user copy
/// under an SCM install would silently change nothing.
#[tauri::command]
pub async fn cmd_re_enroll(token: String) -> Result<StatusReport, String> {
    let trimmed = token.trim().to_string();
    if trimmed.is_empty() {
        return Err("Enrollment token is empty".to_string());
    }
    // The flavour probe shells out to the agent CLI — keep it off the async
    // runtime's worker thread.
    let is_scm = tokio::task::spawn_blocking(|| probe_service_state().0 == "scmService")
        .await
        .unwrap_or(false);
    let active = active_config(is_scm)?;
    let path = active.path().clone();
    let machine_global = is_machine_global(&path);
    let existing = re_enroll_base(&active)?;
    let fresh = enrollment::enroll(EnrollInputs {
        server_url: &existing.server_url,
        enrollment_token: &trimmed,
        machine_id: &existing.machine_id,
        machine_name: &existing.machine_name,
        // A token refresh says nothing about how the binary got here; the
        // server keeps the row's recorded install.
        install: None,
        program: companion_program(),
    })
    .await
    // #4865 — a request that ran out of its bound says so, and what to do.
    // The page puts "Re-enrollment failed: " before what this returns
    // (`front/onboarding.js`), so it is not said here a second time.
    .map_err(|e| {
        format!(
            "{:#}",
            enrollment::explained(e, enrollment::Asked::CompanionReEnroll)
        )
    })?;
    // As `roomlerd re-enroll`: a token for another org is an ADD, which is
    // the Enroll flow's job, not a refresh of this one.
    if fresh.tenant_id != existing.tenant_id {
        return Err(
            "That enrollment token belongs to a different organization. Use Enroll to add \
             this device to another organization."
                .to_string(),
        );
    }
    // FR-103 — fold the fresh identity into the EXISTING config, as
    // `roomlerd re-enroll` does. Saving the fresh, default-everything config
    // wholesale dropped every operator setting and every `[[orgs]]`
    // enrollment on the machine.
    // #4352 — a refused fold writes nothing and removes the row the
    // enrollment made, as every caller of the fold does.
    let (merged, _outcome) = match enrollment::apply_enrollment(Some(existing), fresh, None, false)
    {
        Ok(folded) => folded,
        Err(e) => {
            let e = enrollment::remove_refused_row(e).await;
            return Err(format!("{e:#}"));
        }
    };
    config::save(&path, &merged).map_err(|e| explain_save_error(e, &path, machine_global))?;
    Ok(status_report())
}

/// The enrollment a re-enroll refreshes: the one the config in use holds.
/// FR-43 P3a — a file with no enrollment has nothing to refresh. #3996 — nor
/// has a file that is not there: the device service holds the enrollment.
/// Where the machine config is there and not used (`active_config_in`), a
/// fresh one is written by Setup, and the answer says so.
fn re_enroll_base(active: &ActiveConfig) -> Result<AgentConfig, String> {
    if let Some(cfg) = active.load()?.filter(AgentConfig::has_primary_enrollment) {
        return Ok(cfg);
    }
    match active {
        ActiveConfig::PerUser {
            machine_not_used: Some(why),
            ..
        } => Err(format!(
            "This device's machine-wide configuration is not used: {why}. Run Setup, or \
             `roomlerd enroll --machine-global` from an elevated prompt, to write a fresh one."
        )),
        _ => Err(enrollment_elsewhere()),
    }
}

/// S1b — ask the RUNNING daemon to archive the stale config copy (the
/// split-config banner's button). Daemon-only by design: it knows which
/// copy it loaded, guards on matching identity, and has the rights an
/// unelevated desktop app lacks for `%PROGRAMDATA%`. Ok carries the
/// human detail ("archived … -> …"); Err carries why nothing was done.
#[tauri::command]
pub async fn cmd_config_cleanup() -> Result<String, String> {
    let mut client = connect_service()
        .await
        .map_err(|e| format!("daemon unreachable: {e}"))?;
    match client.config_cleanup_stale().await {
        Ok((true, detail)) => Ok(detail),
        Ok((false, detail)) => Err(detail),
        Err(e) => Err(e.to_string()),
    }
}

/// #2871 — what [`cmd_config_entries`] answers: the rows, and whether a
/// two-half Mac's root half contributed its machine-side rows over the person
/// socket it serves this account ([`merge_two_halves`]), so the page's banner
/// can say what changes here and what an administrator changes.
#[derive(Debug, Serialize, Default)]
pub struct ConfigListing {
    pub entries: Vec<localapi::ConfigEntry>,
    pub machine_merged: bool,
}

/// S2 — the editable config surface (key + current value + editor
/// metadata). Daemon-verb first (the daemon reads its OWN config, which
/// is profile-correct under SCM/SystemContext); direct-file fallback
/// reads the tray's active config so the editor still renders when the
/// daemon is down.
///
/// #2871 (design A) — on a two-half Mac (FR-43 through P2) the daemon
/// `connect()` reaches is the per-user half, whose listing is the SESSION's
/// truth; the machine-side rows (`config_surface::owner_for`) are taken from
/// the root half over the person socket it serves this account, which lists
/// every key, marks the ones it will not set `read_only`
/// (`localapi::person_view`) and sets the ones that are the person's own
/// call. On a Mac with a root half alone (#2891) that socket serves the whole
/// listing. A root half older than design A refuses the listing; the per-user
/// rows then stand alone, as before, and the banner says so.
#[tauri::command]
pub async fn cmd_config_entries() -> Result<ConfigListing, String> {
    match localapi::connect().await {
        Ok(mut client) => match client.config_entries().await {
            Ok(entries) => {
                return Ok(match machine_half_rows(&mut client).await {
                    Some(machine) => ConfigListing {
                        entries: merge_two_halves(entries, machine),
                        machine_merged: true,
                    },
                    None => ConfigListing {
                        entries,
                        machine_merged: false,
                    },
                });
            }
            // #2891 — a refusal from a ROOT daemon this unprivileged app
            // reached (a Linux system install's person socket, from a daemon
            // older than design A) is an answer, not an outage: the file the
            // fallback below reads is not that daemon's — a per-user path a
            // system install does not have, or a stale per-user copy no daemon
            // reads — so the daemon's words stand, and the page explains them
            // (`cmd_config_target`).
            Err(e) => {
                if refused_by_root_daemon(&mut client).await {
                    return Err(daemon_message(&e.to_string()));
                }
            }
        },
        // #2871 — nothing per-user answers: a Mac with a root half alone
        // (#2891) serves this person its person socket, and the listing over
        // it. A refusal there is an older root half's, and final: the per-user
        // file below is not its.
        Err(_) => {
            if let Some(answer) = root_half_alone_entries().await {
                return answer.map(|entries| ConfigListing {
                    entries,
                    machine_merged: false,
                });
            }
        }
    }
    tokio::task::spawn_blocking(|| {
        let is_scm = probe_service_state().0 == "scmService";
        entries_from_file(&active_config(is_scm)?)
    })
    .await
    .map_err(|e| format!("task join: {e}"))?
}

/// The configuration page's rows from the config in use (`active`), when no
/// device service answered the listing. #3996 — no file there is said so,
/// with nothing in the log: the Welcome reads this listing as it opens, and a
/// start with no service answering logged "the host must be re-enrolled"
/// for a one-row Mac's person or a host not enrolled yet.
fn entries_from_file(active: &ActiveConfig) -> Result<ConfigListing, String> {
    let cfg = active
        .load()?
        .ok_or_else(|| no_config_here(active.path()))?;
    Ok(ConfigListing {
        entries: roomler_node_core::config_surface::entries(&cfg),
        machine_merged: false,
    })
}

/// #3996 — what a page reads when no device service answered and no config
/// file is there to fall back on.
fn no_config_here(path: &Path) -> String {
    format!(
        "There is no configuration file at {} yet, and the device service did not answer.",
        path.display()
    )
}

/// #2871 — is `key` the root half's on a two-half Mac
/// (`config_surface::owner_for`)? By this build's registry — the companion
/// and the daemon move together (FR-117) — else by `group`, the group the
/// daemon listed the row with, else the session half's, as the page always
/// treated every key. ONE decision for both directions (#2871's review): the
/// listing takes a row from the half this names ([`merge_two_halves`]), and
/// [`cmd_config_set`] sends its change to the same half, by the same group —
/// a key a newer root half lists that this build does not know would
/// otherwise be shown from the root half and written to the per-user file,
/// #2871's own failure.
fn is_machine_side(key: &str, group: &str) -> bool {
    use roomler_node_core::config_surface::{Owner, owner_for};
    owner_for(key, group) == Owner::Machine
}

/// #2871 — pure: a two-half Mac's rows. The per-user (session) half's
/// listing, with every MACHINE-side key's row taken from the root half's —
/// which carries the root half's value and its `read_only` mark — in the
/// per-user listing's order; a machine-side key only the root half lists is
/// appended, in the root half's order; a session-side key only the root half
/// lists is dropped, because the session half's listing is the session's
/// truth. Which side a key is on: `config_surface::owner_for`, by the key,
/// else by the group the daemon sent with it.
fn merge_two_halves(
    reached: Vec<localapi::ConfigEntry>,
    machine: Vec<localapi::ConfigEntry>,
) -> Vec<localapi::ConfigEntry> {
    use std::collections::{HashMap, HashSet};
    let machine_side = |e: &localapi::ConfigEntry| is_machine_side(&e.key, &e.group);
    let by_key: HashMap<&str, &localapi::ConfigEntry> = machine
        .iter()
        .filter(|e| machine_side(e))
        .map(|e| (e.key.as_str(), e))
        .collect();
    let reached_keys: HashSet<String> = reached.iter().map(|e| e.key.clone()).collect();
    let mut out: Vec<localapi::ConfigEntry> = reached
        .into_iter()
        .map(|e| {
            if machine_side(&e) {
                by_key
                    .get(e.key.as_str())
                    .map(|m| (*m).clone())
                    .unwrap_or(e)
            } else {
                e
            }
        })
        .collect();
    out.extend(
        machine
            .iter()
            .filter(|e| machine_side(e) && !reached_keys.contains(&e.key))
            .cloned(),
    );
    out
}

/// How long the root half has for an answer over its person socket: as the
/// per-user half's own reads of it (FR-97 P2h). A slow root half leaves the
/// per-user rows standing for this load.
#[cfg(target_os = "macos")]
const ROOT_HALF_READ: Duration = Duration::from_millis(1500);

/// …and for a `ConfigSet`, which the person clicked for: long enough for a
/// config load → validate → save on the root half, short enough that a
/// wedged root half answers the click with an error, not a hang. FR-155 P3b
/// — and long enough for the root half's wait for the one-row lock (up to
/// 10 s, then a refusal that says why), so that refusal reaches the person.
#[cfg(target_os = "macos")]
const ROOT_HALF_WRITE: Duration = Duration::from_secs(20);

/// #2871 — a client on the root half's person socket for this account
/// (`/var/run/roomler-person/<uid>.sock`, FR-97 P2g), kept only when ROOT
/// serves it (`connect_unix_served_by_root`). `None` when no root half serves
/// this person one.
#[cfg(target_os = "macos")]
async fn root_half_client() -> Option<localapi::Client> {
    let path = localapi::own_person_socket_path()?;
    if !path.exists() {
        return None;
    }
    tokio::time::timeout(ROOT_HALF_READ, localapi::connect_unix_served_by_root(path))
        .await
        .ok()?
        .ok()
}

/// #2871 — the root half's listing, when `reached` is the per-user half of a
/// two-half Mac ([`two_halves`], from both halves' `Status`) and the root half
/// serves it over its person socket (design A). `None` keeps the per-user rows
/// alone: no root half, a root half older than design A (it refuses the
/// listing), or one that does not answer in time.
#[cfg(target_os = "macos")]
async fn machine_half_rows(reached: &mut localapi::Client) -> Option<Vec<localapi::ConfigEntry>> {
    let mut root = root_half_client().await?;
    let ask = async {
        let reached_brief = DaemonBrief::from(&reached.status().await.ok()?);
        let machine_brief = DaemonBrief::from(&root.status().await.ok()?);
        if !two_halves(&reached_brief, Some(&machine_brief)) {
            return None;
        }
        root.config_entries().await.ok()
    };
    tokio::time::timeout(ROOT_HALF_READ, ask)
        .await
        .ok()
        .flatten()
}

/// Off macOS one daemon lists every key: Windows runs one, and a Linux
/// system install's companion reaches the root daemon itself (its person
/// socket is the first path `connect()` tries), whose listing arrives marked.
#[cfg(not(target_os = "macos"))]
async fn machine_half_rows(_reached: &mut localapi::Client) -> Option<Vec<localapi::ConfigEntry>> {
    None
}

/// #2871 — a Mac with a root half alone (#2891): the listing over its person
/// socket. `Some(Err)` is that half's refusal — a root half older than design
/// A — and final; `None` = no root half serves this person one, or it did not
/// answer in time.
#[cfg(target_os = "macos")]
async fn root_half_alone_entries() -> Option<Result<Vec<localapi::ConfigEntry>, String>> {
    let mut root = root_half_client().await?;
    match tokio::time::timeout(ROOT_HALF_READ, root.config_entries()).await {
        Ok(Ok(entries)) => Some(Ok(entries)),
        Ok(Err(e)) => Some(Err(daemon_message(&e.to_string()))),
        Err(_) => None,
    }
}

#[cfg(not(target_os = "macos"))]
async fn root_half_alone_entries() -> Option<Result<Vec<localapi::ConfigEntry>, String>> {
    None
}

/// #2871 — on a two-half Mac, a `ConfigSet` of a machine-side key, answered
/// by the root half over its person socket: it sets the keys that are the
/// person's own call (`external_*`) and refuses the rest by name with the
/// administrator's command. Either answer is FINAL — the per-user half's copy
/// is a file the Mac's device never reads. `None` = not that layout: the
/// caller's own path.
#[cfg(target_os = "macos")]
async fn root_half_config_set_beside(
    reached: &mut localapi::Client,
    key: &str,
    value: Option<&str>,
) -> Option<Result<localapi::ConfigEntry, String>> {
    let mut root = root_half_client().await?;
    let reached_brief = DaemonBrief::from(&reached.status().await.ok()?);
    let machine_brief = DaemonBrief::from(&root.status().await.ok()?);
    if !two_halves(&reached_brief, Some(&machine_brief)) {
        return None;
    }
    Some(root_half_set(&mut root, key, value).await)
}

#[cfg(not(target_os = "macos"))]
async fn root_half_config_set_beside(
    _reached: &mut localapi::Client,
    _key: &str,
    _value: Option<&str>,
) -> Option<Result<localapi::ConfigEntry, String>> {
    None
}

/// #2871 — a Mac with a root half alone (#2891): a `ConfigSet` over its
/// person socket, for any key; its answer is final. `None` = no root half
/// serves this person one.
#[cfg(target_os = "macos")]
async fn root_half_config_set_alone(
    key: &str,
    value: Option<&str>,
) -> Option<Result<localapi::ConfigEntry, String>> {
    let mut root = root_half_client().await?;
    Some(root_half_set(&mut root, key, value).await)
}

#[cfg(not(target_os = "macos"))]
async fn root_half_config_set_alone(
    _key: &str,
    _value: Option<&str>,
) -> Option<Result<localapi::ConfigEntry, String>> {
    None
}

/// #2871 — the `ConfigSet` itself, bounded: the root half's answer in its
/// own words, or a timeout the person can read.
#[cfg(target_os = "macos")]
async fn root_half_set(
    root: &mut localapi::Client,
    key: &str,
    value: Option<&str>,
) -> Result<localapi::ConfigEntry, String> {
    match tokio::time::timeout(ROOT_HALF_WRITE, root.config_set(key, value)).await {
        Ok(Ok(entry)) => Ok(entry),
        Ok(Err(e)) => Err(daemon_message(&e.to_string())),
        Err(_) => Err(format!(
            "the root daemon did not answer within {} s; nothing was changed here",
            ROOT_HALF_WRITE.as_secs()
        )),
    }
}

/// S2 — set (`value` present) or clear (`value` null) one editable
/// config key. Daemon-verb first, same rationale as
/// [`cmd_set_device_name`]; the direct-file fallback runs the SAME
/// per-key validator (`config_surface::apply`), so a validation error
/// reads identically on both paths and nothing skips validation.
/// The echoed entry's `restart_required` says whether the change is live
/// or waits for the next daemon restart (FR-84 D2) — the front renders
/// that, never a list of its own.
///
/// `group` is the group the row was LISTED with (`ConfigEntry::group`;
/// the Settings page sends it, the pages that set a key of this build's
/// own do not need to), so a change goes to the half its row came from
/// ([`is_machine_side`]).
#[tauri::command]
pub async fn cmd_config_set(
    key: String,
    value: Option<String>,
    group: Option<String>,
) -> Result<localapi::ConfigEntry, String> {
    let mut daemon_err: Option<String> = None;
    match localapi::connect().await {
        Ok(mut client) => {
            // #2871 (design A) — on a two-half Mac a machine-side key is the
            // root half's (`is_machine_side`, by the group its row was listed
            // with): it goes to the root half over the person socket, whose
            // answer is final — set, or refused by name with the
            // administrator's command. The per-user half's copy of such a key
            // is a file the Mac's device never reads (#2871's failure), so it
            // is not written.
            if is_machine_side(&key, group.as_deref().unwrap_or(""))
                && let Some(answer) =
                    root_half_config_set_beside(&mut client, &key, value.as_deref()).await
            {
                return answer;
            }
            match client.config_set(&key, value.as_deref()).await {
                Ok(entry) => return Ok(entry),
                // FR-85 — where recordings go is the DAEMON's to accept: its
                // listener refuses a `record_*` change from anyone but the
                // console user. When it answered, its answer stands; writing
                // the file behind its back would report a success it refused.
                // FR-84 D4 — the same for `files_dir` (see
                // `is_daemon_owned_key`).
                Err(e) if is_daemon_owned_key(&key) => {
                    return Err(explain_daemon_owned_error(&key, &e.to_string()));
                }
                Err(e) => {
                    // #2891 — the same for EVERY key when a ROOT daemon
                    // refused this unprivileged app (a Linux system install's
                    // person socket): the per-user file below is not its, and
                    // writing it would report a success the daemon refused.
                    if refused_by_root_daemon(&mut client).await {
                        return Err(daemon_message(&e.to_string()));
                    }
                    daemon_err = Some(e.to_string());
                }
            }
        }
        // #2871 — nothing per-user answers: a Mac with a root half alone
        // (#2891) takes the change over its person socket, for any key, and
        // its answer is final.
        Err(_) => {
            if let Some(answer) = root_half_config_set_alone(&key, value.as_deref()).await {
                return answer;
            }
        }
    }
    let direct = tokio::task::spawn_blocking(move || config_set_blocking(key, value))
        .await
        .map_err(|e| format!("task join: {e}"))?;
    // Prefer the daemon's message when the direct path ALSO failed — it
    // names the real gate (validation text, or why the verb refused).
    match (direct, daemon_err) {
        (Ok(entry), _) => Ok(entry),
        (Err(_), Some(de)) => Err(de),
        (Err(fe), None) => Err(fe),
    }
}

fn config_set_blocking(
    key: String,
    value: Option<String>,
) -> Result<localapi::ConfigEntry, String> {
    let is_scm = probe_service_state().0 == "scmService";
    let active = active_config(is_scm)?;
    let path = active.path();
    let machine_global = is_machine_global(path);
    let mut cfg = active.load()?.ok_or_else(|| no_config_here(path))?;
    roomler_node_core::config_surface::apply(&mut cfg, &key, value.as_deref())?;
    config::save(path, &cfg).map_err(|e| explain_save_error(e, path, machine_global))?;
    roomler_node_core::config_surface::entry_for(&cfg, &key)
        .ok_or_else(|| format!("unknown config key {key:?}"))
}

// ─── #2871 — which daemon the Device configuration page edits ──────────

/// #2871 — the daemon the Device configuration page reads and writes, as it
/// names itself, and, on a Mac running both halves (FR-43), the ROOT half it
/// does NOT edit. Returned from [`cmd_config_target`]. Never rejects: with no
/// daemon reachable `reached` is empty, and the page already says so.
///
/// Why the page needs this at all: `localapi::connect()` prefers the per-user
/// socket, so on a supervised Mac the companion edits the GUI worker's own
/// `config.toml` — a second enrollment with a config of its own (FR-43 keeps
/// it through P2) — while the Overview shows the ROOT half's overlay address
/// (FR-97 P2h lends it). A person flipping `ssh_enabled` or `exec_enabled`
/// here changed a file the mesh node never reads, and nothing said so
/// (measured on 0.4.169: the worker's file read `ssh_enabled = false` while
/// the root half served SSH).
#[derive(Debug, Serialize, Default)]
pub struct ConfigTarget {
    /// The daemon [`cmd_config_entries`] / [`cmd_config_set`] reach — the one
    /// `localapi::connect()` resolves, which on a Mac is the per-user half.
    pub reached: Option<DaemonBrief>,
    /// macOS only: the root half, read over the person socket it serves this
    /// account. `Status` is on that socket's allowlist; since design A
    /// (#2871) so are the listing and `ConfigSet` of the keys that are the
    /// person's own call (`localapi::person_may`), so [`cmd_config_entries`]
    /// takes the machine-side rows from it and [`cmd_config_set`] sends them
    /// there. `None` on every other OS, when the reached daemon is itself
    /// privileged, and when no root half answers. Asked for beside a
    /// per-user daemon (a two-half Mac) and when nothing was reached (#2891:
    /// a Mac with a root half alone).
    pub machine: Option<DaemonBrief>,
    /// `reached` is an unprivileged daemon and `machine` a root one of another
    /// identity: the page shows both halves and must say so ([`two_halves`]).
    pub two_halves: bool,
    /// #2891 — the daemon whose configuration this page shows runs as root
    /// and this app does not: a Linux system install's root daemon, reached
    /// over its person socket, or a Mac with a root half alone
    /// ([`root_daemon_only`]). Since design A that socket serves the listing,
    /// marked per key; a daemon older than it refuses, and the page shows the
    /// administrator's path in place of rows. Never on Windows, whose pipe
    /// admits every interactive user to those verbs.
    pub root_only: bool,
    /// What the banner says when `two_halves` ([`two_halves_note`]) or
    /// `root_only` ([`root_only_note`]) and the root daemon served its rows:
    /// what changes here, what an administrator changes.
    pub note: Option<String>,
    /// What it says instead when the root daemon predates design A and
    /// refused its listing ([`two_halves_legacy_note`],
    /// [`root_only_legacy_note`]): the rows are the per-user half's alone, or
    /// there are none, and the root daemon's switches are an administrator's.
    pub legacy_note: Option<String>,
}

/// How a daemon names itself for [`ConfigTarget`]: the fields of its `Status`
/// the page renders. No token, no address.
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct DaemonBrief {
    pub name: String,
    pub node_id: String,
    pub version: String,
    /// The config file it loaded (S1b); `None` from an older daemon.
    pub config_path: Option<String>,
    /// `Some(true)` = root or SYSTEM, `Some(false)` = the signed-in user,
    /// `None` = a daemon too old to say.
    pub privileged: Option<bool>,
}

impl From<&NodeStatus> for DaemonBrief {
    fn from(s: &NodeStatus) -> Self {
        Self {
            name: s.name.clone(),
            node_id: s.node_id.clone(),
            version: s.version.clone(),
            config_path: s.config_path.clone(),
            privileged: s.privileged,
        }
    }
}

/// #2871 — pure: is this the two-half Mac the banner is for? The reached
/// daemon must SAY it runs unprivileged (an older daemon says nothing, and
/// nothing is claimed for it), and the machine daemon must be root AND another
/// node: a root daemon's legacy per-user bind answers for the SAME process
/// (`localapi::serve_unix`), and one daemon is not two halves.
fn two_halves(reached: &DaemonBrief, machine: Option<&DaemonBrief>) -> bool {
    reached.privileged == Some(false)
        && machine.is_some_and(|m| m.privileged == Some(true) && m.node_id != reached.node_id)
}

/// The file a daemon names for itself, or a stand-in from an older one.
fn config_file_of(d: &DaemonBrief) -> String {
    d.config_path
        .clone()
        .unwrap_or_else(|| "its own config.toml".to_string())
}

/// #2871 (design A) — the banner's text on a two-half Mac whose root half
/// serves its listing over the person socket: which half each kind of row
/// comes from and goes to ([`merge_two_halves`]), both files, so a person can
/// tell which one a `roomler config ls` printed, and the administrator's
/// command for the rows marked.
fn two_halves_note(reached: &DaemonBrief, machine: &DaemonBrief) -> String {
    format!(
        "This Mac runs two Roomler daemons, and this page shows both. Remote desktop, capture, \
         video and file settings are the per-user half's ({}, {}), which serves the session, \
         and change there. The private network, Roomler SSH, remote commands, access and the \
         service itself are the root half's ({}, {}) — the device that `roomler ssh` and \
         `roomler exec` reach — and are shown from its file: the ones that are the person at \
         this Mac's own call (external access) change here; the rest, marked administrator's \
         (overlay_enabled, ssh_enabled, exec_enabled, remote_config_enabled, …), are changed in \
         a terminal: `sudo roomler config set <key> <value>`.",
        reached.name,
        config_file_of(reached),
        machine.name,
        config_file_of(machine)
    )
}

/// #2871 — the banner's text on a two-half Mac whose root half predates
/// design A and refuses the listing over its person socket: the rows are the
/// per-user half's alone, and the root half's switches are an administrator's
/// — the words the banner carried from #2879.
fn two_halves_legacy_note(reached: &DaemonBrief, machine: &DaemonBrief) -> String {
    format!(
        "This Mac runs two Roomler daemons. The switches on this page change the per-user half \
         ({}, {}), which captures the screen for remote desktop. The private network, Roomler SSH \
         and remote commands are served by the root half ({}, {}) — the device that `roomler ssh` \
         and `roomler exec` reach — and its switches (overlay_enabled, ssh_enabled, exec_enabled, \
         remote_config_enabled, …) are changed by an administrator in a terminal: \
         `sudo roomler config set <key> <value>`.",
        reached.name,
        config_file_of(reached),
        machine.name,
        config_file_of(machine)
    )
}

/// #2891 — pure: the ROOT daemon whose configuration this app may neither
/// read nor change, if the layout has one. Two layouts have: a root daemon
/// REACHED by an unprivileged companion — a Linux system install, whose person
/// socket is the first path `connect()` tries and whose `person_may` refuses
/// every config verb — and a Mac with a root half and no per-user half, where
/// nothing is reached and the root half answers its person socket alone.
/// `None` when the companion itself runs as root (it reaches the daemon's own
/// socket), on Windows (`pipe_admits_users`: the pipe's `IU` ace lets every
/// interactive user at those verbs), for a per-user daemon, and for a daemon
/// too old to say which account it runs as — nothing is claimed for it.
fn root_daemon_only<'a>(
    reached: Option<&'a DaemonBrief>,
    machine: Option<&'a DaemonBrief>,
    companion_is_root: bool,
    pipe_admits_users: bool,
) -> Option<&'a DaemonBrief> {
    if companion_is_root || pipe_admits_users {
        return None;
    }
    match reached {
        Some(r) => (r.privileged == Some(true)).then_some(r),
        None => machine.filter(|m| m.privileged == Some(true)),
    }
}

/// The file a root daemon names for itself, or the packaged install's.
fn root_config_file_of(daemon: &DaemonBrief) -> String {
    daemon.config_path.clone().unwrap_or_else(|| {
        "its own config.toml (/etc/roomler/config.toml on a packaged install)".to_string()
    })
}

/// #2871 (design A) — the banner's text when [`root_daemon_only`] names a
/// daemon and it served its listing over the person socket (a Linux system
/// install; a Mac with a root half alone, #2891): which file, which rows
/// change here — the keys that are the person at the device's own call — and
/// the administrator's command for the rows marked.
fn root_only_note(daemon: &DaemonBrief) -> String {
    format!(
        "This computer's Roomler service runs as root ({}, {}) — a machine-wide install — and \
         its settings are read from {}. The ones that are the person at this computer's own \
         call change here: where incoming files land, whether a controller may record, what a \
         remote session may use (clipboard, files, audio), privacy mode, lock on end, display \
         match, the browser check, external access. The rest — the device-owned switches \
         (exec_enabled, ssh_enabled, remote_config_enabled), the private network, Roomler SSH, \
         the updater, the recordings folder — are marked administrator's and are changed in a \
         terminal: `sudo roomler config set <key> <value>`.",
        daemon.name,
        daemon.version,
        root_config_file_of(daemon)
    )
}

/// #2891 — the card's text when [`root_daemon_only`] names a daemon that
/// REFUSED its listing over the person socket (one older than design A on
/// #2871): which daemon runs, which file its settings are read from, and the
/// administrator's commands — in place of the "Could not load the
/// configuration" the page showed when the fallback read a per-user file a
/// system install does not have.
fn root_only_legacy_note(daemon: &DaemonBrief) -> String {
    format!(
        "This computer's Roomler service runs as root ({}, {}) — a machine-wide install — and \
         its settings are read from {}. They are an administrator's to change, in a terminal: \
         `sudo roomler config ls` lists them, `sudo roomler config set <key> <value>` changes \
         one. This app reaches that service through the person-at-the-device socket, which \
         shows who is viewing this screen, ends a session, answers consent prompts and lists \
         the devices this machine's private network reaches; this version of the service serves \
         no configuration over it, so the device-owned switches (exec_enabled, ssh_enabled, \
         remote_config_enabled, …) have no in-app path here.",
        daemon.name,
        daemon.version,
        root_config_file_of(daemon)
    )
}

/// #2891 — does this companion run as root? Only then does `connect()` reach
/// a root daemon's own socket; otherwise a root daemon it reaches is behind
/// its person socket, which sets only the console person's own keys (#2871,
/// design A) and, on a daemon older than that, serves no config verb at all.
fn process_is_root() -> bool {
    #[cfg(unix)]
    {
        localapi::process_is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// #2891 — did a config verb's refusal come from a ROOT daemon this
/// unprivileged companion reached — a Linux system install's person socket,
/// which serves `Status` and refuses a config verb it does not serve (every
/// one, on a daemon older than #2871's design A)? Then the per-user file
/// the callers would fall back to is not that daemon's, and may be a stale
/// copy no daemon reads: writing it reports a success the daemon refused
/// (#2871's failure, on Linux). One `Status` on the same connection.
/// #3831 — the encoding card asks it too, of a daemon that refused
/// `encoder_caps` there (one older than #3831).
async fn refused_by_root_daemon(client: &mut localapi::Client) -> bool {
    let Ok(status) = client.status().await else {
        return false;
    };
    let reached = DaemonBrief::from(&status);
    root_daemon_only(Some(&reached), None, process_is_root(), cfg!(windows)).is_some()
}

/// #2871 — the root half's `Status`, over the person socket it serves this
/// account (`/var/run/roomler-person/<uid>.sock`, FR-97 P2g). macOS only.
/// Kept only when ROOT serves the socket (`connect_unix_served_by_root`), and
/// bounded like the per-user half's own reads of it: a root half that does
/// not answer in 1.5 s is not named.
#[cfg(target_os = "macos")]
async fn machine_half_brief() -> Option<DaemonBrief> {
    let path = localapi::own_person_socket_path()?;
    if !path.exists() {
        return None;
    }
    let ask = async {
        let mut client = localapi::connect_unix_served_by_root(path).await.ok()?;
        client.status().await.ok()
    };
    tokio::time::timeout(Duration::from_millis(1500), ask)
        .await
        .ok()
        .flatten()
        .map(|s| DaemonBrief::from(&s))
}

/// Off macOS there is no second half to name: Windows runs one daemon, and a
/// Linux system install's companion reaches the root daemon itself (its
/// person socket is the first path `connect()` tries).
#[cfg(not(target_os = "macos"))]
async fn machine_half_brief() -> Option<DaemonBrief> {
    None
}

/// #2871 — which daemon the Settings page's Device configuration edits, for
/// the banner it shows on a two-half Mac; #2891 — and whether that daemon's
/// configuration is root's alone (a Linux system install, a Mac with a root
/// half alone), for the explanation it shows in place of rows. Read-only: one
/// `Status` from the daemon the page edits, and on a Mac one from the root
/// half's person socket, which admits nothing else this needs.
#[tauri::command]
pub async fn cmd_config_target() -> ConfigTarget {
    let reached = daemon_node_status().await.map(|s| DaemonBrief::from(&s));
    let machine = match &reached {
        // A per-user daemon: is a root half beside it (a two-half Mac)?
        Some(r) if r.privileged == Some(false) => machine_half_brief().await,
        // #2891 — nothing reached: a Mac with a root half alone still serves
        // this person its person socket, and that half is the one to name.
        None => machine_half_brief().await,
        Some(_) => None,
    };
    let two = reached
        .as_ref()
        .is_some_and(|r| two_halves(r, machine.as_ref()));
    let root = root_daemon_only(
        reached.as_ref(),
        machine.as_ref(),
        process_is_root(),
        cfg!(windows),
    );
    let (note, legacy_note) = match (&reached, &machine, root) {
        (Some(r), Some(m), _) if two => (
            Some(two_halves_note(r, m)),
            Some(two_halves_legacy_note(r, m)),
        ),
        (_, _, Some(d)) => (Some(root_only_note(d)), Some(root_only_legacy_note(d))),
        _ => (None, None),
    };
    ConfigTarget {
        root_only: root.is_some(),
        reached,
        machine,
        two_halves: two,
        note,
        legacy_note,
    }
}

/// The LocalAPI client wraps a daemon's own `Error { message }` as
/// `localapi error: <message>`; the person reads the daemon's words.
fn daemon_message(message: &str) -> String {
    message
        .strip_prefix("localapi error: ")
        .unwrap_or(message)
        .to_string()
}

// ─── FR-84 D4 — the Overview: encoder matrix, incoming-files folder ────

/// What the "Hardware video encoding" card renders. Never rejects: a
/// failure is a state the card words (`reason`).
#[derive(Debug, Serialize)]
pub struct EncoderCapsView {
    /// The daemon answered the verb.
    pub available: bool,
    /// Why not: `daemon_unreachable`, `old_daemon` (predates the verb),
    /// `root_only` (#3831: a root daemon's person socket that refuses the
    /// verb), or the failing stage and error.
    pub reason: Option<String>,
    /// The daemon's answer, verbatim (`state`, `cells`, `denied`, …).
    pub caps: Option<localapi::EncoderCapsSummary>,
    /// The `denied` entries this app can place in the matrix.
    pub denied_cells: Vec<DeniedCell>,
}

/// One `encoder_cells_deny` entry, in the matrix's vocabulary.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct DeniedCell {
    /// `h264` · `hevc` · `av1` · `vp9` — the cell codec wire names.
    pub codec: String,
    /// A `VideoBackend` wire name (`d3d12`, not FFmpeg's `d3d12va`).
    pub backend: String,
    /// `yuv420` | `yuv444`.
    pub chroma: String,
    /// The entry as the denylist spells it (`hevc_qsv:yuv444`).
    pub entry: String,
}

/// Place a denylist entry (`<ffmpeg name>:<chroma>`) in the matrix — the
/// same split `VideoBackend::from_ffmpeg_name` makes in the daemon
/// (crates/remote_control/src/models.rs): codec before the first `_`, the
/// FFmpeg backend suffix after it, `d3d12va` meaning the `d3d12` column.
/// `None` for anything else (a backend newer than this app, a typo in
/// the key) — the card still lists those, verbatim, under the matrix.
fn place_denied(entry: &str) -> Option<DeniedCell> {
    let (name, chroma) = entry.trim().split_once(':')?;
    let (codec, suffix) = name.split_once('_')?;
    if !matches!(codec, "h264" | "hevc" | "av1" | "vp9") || !matches!(chroma, "yuv420" | "yuv444") {
        return None;
    }
    let backend = match suffix {
        "nvenc" | "qsv" | "amf" | "videotoolbox" | "vaapi" | "vulkan" => suffix,
        "d3d12va" => "d3d12",
        _ => return None,
    };
    Some(DeniedCell {
        codec: codec.to_string(),
        backend: backend.to_string(),
        chroma: chroma.to_string(),
        entry: entry.trim().to_string(),
    })
}

impl EncoderCapsView {
    fn unavailable(reason: String) -> Self {
        Self {
            available: false,
            reason: Some(reason),
            caps: None,
            denied_cells: Vec::new(),
        }
    }

    fn from_summary(caps: localapi::EncoderCapsSummary) -> Self {
        let denied_cells = caps.denied.iter().filter_map(|d| place_denied(d)).collect();
        Self {
            available: true,
            reason: None,
            caps: Some(caps),
            denied_cells,
        }
    }
}

/// The encoding card's name in the refresh ledger.
const ENCODER_CAPS_SURFACE: &str = "encoder_caps";

/// FR-84 D4 — what this device can encode, from the daemon's CACHED probe
/// (the verb never starts one). The card polls this only while the answer
/// is `not_probed`, and re-reads it when the daemon comes back or changes.
///
/// #4020 — through [`connect_service`]: a stopped service on a Linux system
/// install or a Mac is `daemon_unreachable`, which the card words "Offline",
/// not the system socket's `PermissionDenied` under its `Error` chip.
#[tauri::command]
pub async fn cmd_encoder_caps() -> EncoderCapsView {
    encoder_caps_from(connect_service().await).await
}

/// [`cmd_encoder_caps`] after its connect: `connected` is the connect's
/// result.
async fn encoder_caps_from(connected: std::io::Result<localapi::Client>) -> EncoderCapsView {
    let mut client = match connected {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return EncoderCapsView::unavailable("daemon_unreachable".into());
        }
        Err(e) => {
            return EncoderCapsView::unavailable(refresh_failed(
                ENCODER_CAPS_SURFACE,
                describe_io("connect", &e),
            ));
        }
    };
    let reply = client.request(&localapi::Request::EncoderCaps).await;
    // #3831 — only an ANSWER that refuses is asked about, and the way the
    // config verbs ask it (#2891): one `Status` on the same connection. A
    // reply that never came is a failure whatever the daemon is.
    let refused_by_root = match &reply {
        Ok(localapi::Response::Error { message }) if !older_than_the_verb(message) => {
            refused_by_root_daemon(&mut client).await
        }
        _ => false,
    };
    encoder_caps_view(reply, refused_by_root)
}

/// Pure: what the encoding card shows for the daemon's reply to
/// `encoder_caps`. `Ok` is an answer the daemon gave; `Err` is no answer at
/// all, the transport's failure (a write, a read, a closed connection).
/// `refused_by_root`: [`refused_by_root_daemon`], asked on the same
/// connection after an answer that refuses.
fn encoder_caps_view(
    reply: std::io::Result<localapi::Response>,
    refused_by_root: bool,
) -> EncoderCapsView {
    match reply {
        Ok(localapi::Response::EncoderCaps(caps)) => {
            refresh_ok(ENCODER_CAPS_SURFACE);
            EncoderCapsView::from_summary(caps)
        }
        // A daemon older than the verb: not a failure, a version.
        Ok(localapi::Response::Error { message }) if older_than_the_verb(&message) => {
            EncoderCapsView::unavailable("old_daemon".into())
        }
        // #3831 — refused by a ROOT daemon this unprivileged app reached
        // over its person socket: a Linux system install whose daemon
        // predates #3831, when that socket served no `encoder_caps`. An
        // answer, not a failure: the card says whose the encoders are.
        Ok(localapi::Response::Error { .. }) if refused_by_root => {
            EncoderCapsView::unavailable("root_only".into())
        }
        Ok(other) => encoder_caps_failed(&not_the_summary(other)),
        Err(e) => encoder_caps_failed(&e),
    }
}

/// A daemon that predates a verb cannot parse the request, and says so in
/// its `bad request` answer.
fn older_than_the_verb(message: &str) -> bool {
    message.contains("unknown variant")
}

/// The card's `Error`: a failure, said with its stage and logged once a
/// streak.
fn encoder_caps_failed(e: &std::io::Error) -> EncoderCapsView {
    EncoderCapsView::unavailable(refresh_failed(
        ENCODER_CAPS_SURFACE,
        describe_io("encoder_caps", e),
    ))
}

/// A reply that is not the summary, in the words the client's typed helper
/// gives it: the daemon's own `Error` as `localapi error: <message>`
/// ([`daemon_message`]), anything else as an unexpected response.
fn not_the_summary(reply: localapi::Response) -> std::io::Error {
    match reply {
        localapi::Response::Error { message } => {
            std::io::Error::other(format!("localapi error: {message}"))
        }
        other => std::io::Error::other(format!("localapi: unexpected response: {other:?}")),
    }
}

/// What the "Incoming files" card renders.
#[derive(Debug, Serialize)]
pub struct FilesDirView {
    /// The daemon answered.
    pub available: bool,
    /// Why not (`daemon_unreachable`, or the failing stage and error).
    pub reason: Option<String>,
    /// The daemon knows `files_dir` (its config surface lists the key). An
    /// older one does not: the card says "update the service" and offers
    /// no controls.
    pub supported: bool,
    /// Where a drop would land right now, as the daemon reports it.
    pub effective: Option<String>,
    /// The configured value, as stored (`~\Drops`, `D:\In`), or `None` for
    /// the default.
    pub configured: Option<String>,
    /// `configured` resolved for THIS user (`~` expanded), so the card can
    /// tell "in use" from "set, but refused right now".
    pub configured_resolved: Option<String>,
}

impl FilesDirView {
    fn unavailable(reason: String) -> Self {
        Self {
            available: false,
            reason: Some(reason),
            supported: false,
            effective: None,
            configured: None,
            configured_resolved: None,
        }
    }
}

/// This app's own user's home — the profile a machine-wide daemon treats
/// as "active" while this person is the one signed in.
fn own_home() -> Option<String> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(var).ok().filter(|h| !h.trim().is_empty())
}

/// FR-84 D4 — the card's data: the daemon's effective folder (status) and
/// the configured value (its config surface), on ONE connection.
///
/// #4020 — through [`connect_service`], as [`cmd_encoder_caps`]: a stopped
/// service reads "Offline" on the card, on every OS.
#[tauri::command]
pub async fn cmd_files_dir_view() -> FilesDirView {
    files_dir_view_from(connect_service().await).await
}

/// [`cmd_files_dir_view`] after its connect: `connected` is the connect's
/// result.
async fn files_dir_view_from(connected: std::io::Result<localapi::Client>) -> FilesDirView {
    const SURFACE: &str = "files_dir";
    let mut client = match connected {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return FilesDirView::unavailable("daemon_unreachable".into());
        }
        Err(e) => {
            return FilesDirView::unavailable(refresh_failed(SURFACE, describe_io("connect", &e)));
        }
    };
    let status = match client.status().await {
        Ok(s) => s,
        Err(e) => {
            return FilesDirView::unavailable(refresh_failed(SURFACE, describe_io("status", &e)));
        }
    };
    let entries = match client.config_entries().await {
        Ok(e) => e,
        Err(e) => {
            return FilesDirView::unavailable(refresh_failed(
                SURFACE,
                describe_io("config_entries", &e),
            ));
        }
    };
    refresh_ok(SURFACE);
    let entry = entries.into_iter().find(|e| e.key == "files_dir");
    let configured = entry.as_ref().and_then(|e| e.value.clone());
    let configured_resolved = configured.as_deref().and_then(|raw| {
        use roomler_node_core::files_dir::{Rules, Writer, resolve};
        resolve(raw, &Writer::unprivileged(own_home()), &Rules::from_env())
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    });
    FilesDirView {
        available: true,
        reason: None,
        supported: entry.is_some(),
        effective: status.files_dir,
        configured,
        configured_resolved,
    }
}

/// The result of "Change…".
#[derive(Debug, Serialize)]
pub struct FilesDirChange {
    /// The picker was closed without choosing — nothing was sent.
    pub cancelled: bool,
    /// What was sent: a folder inside this user's own profile goes as
    /// `~\…` (see [`files_dir_value_for`]).
    pub value: Option<String>,
    /// The daemon's echo of the saved key.
    pub entry: Option<localapi::ConfigEntry>,
}

/// The config value for a picked folder: `~`-relative when it sits inside
/// `home` (by the daemon's own component rules), else the path as picked.
/// On a machine-wide install the config is one file for every user, and
/// an absolute folder inside one user's profile is refused for every other
/// user by the SYSTEM rule; `~` lands each of them in their own.
fn files_dir_value_for(picked: &Path, home: Option<&str>) -> String {
    let spelled = picked.to_string_lossy().into_owned();
    home.and_then(|h| {
        roomler_node_core::files_dir::tilde_form(
            &spelled,
            h,
            &roomler_node_core::files_dir::Rules::from_env(),
        )
    })
    .unwrap_or(spelled)
}

/// `files_dir` through the DAEMON only. It is the one that knows who will
/// write, as whom, into which profile; its refusal is the answer, shown in
/// its own words — never a cue to write the file directly.
async fn set_files_dir_via_daemon(value: Option<&str>) -> Result<localapi::ConfigEntry, String> {
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    client
        .config_set("files_dir", value)
        .await
        .map_err(|e| explain_files_dir_error(&e.to_string()))
}

fn explain_files_dir_error(message: &str) -> String {
    if message.contains("unknown or non-editable config key") || message.contains("unknown variant")
    {
        "The device service predates this setting — update it, then try again.".to_string()
    } else {
        daemon_message(message)
    }
}

/// FR-84 D4 — "Change…": the native folder picker (it can create a new
/// folder), then `ConfigSet files_dir` through the daemon.
///
/// The picker is driven from Rust: the dialog plugin is initialised but the
/// app grants the webview no plugin capabilities, so the JS dialog API is
/// not reachable — and should not need to be for one folder choice.
/// `blocking_pick_folder` runs the dialog on the main thread and blocks the
/// CALLER until it closes, so it is called on a blocking-pool thread.
#[tauri::command]
pub async fn cmd_pick_files_dir(app: tauri::AppHandle) -> Result<FilesDirChange, String> {
    // Start where drops land now — best effort; the picker opens anyway.
    let start = match localapi::connect().await {
        Ok(mut c) => c.status().await.ok().and_then(|s| s.files_dir),
        Err(_) => None,
    };
    let picked = tauri::async_runtime::spawn_blocking(move || {
        use tauri::Manager;
        use tauri_plugin_dialog::DialogExt;
        let mut dialog = app
            .dialog()
            .file()
            .set_title("Where should files dropped onto this device land?")
            .set_can_create_directories(true);
        if let Some(dir) = start.filter(|d| Path::new(d).is_dir()) {
            dialog = dialog.set_directory(dir);
        }
        if let Some(window) = app.get_webview_window("main") {
            dialog = dialog.set_parent(&window);
        }
        dialog.blocking_pick_folder()
    })
    .await
    .map_err(|e| format!("folder picker: {e}"))?;
    let Some(picked) = picked else {
        return Ok(FilesDirChange {
            cancelled: true,
            value: None,
            entry: None,
        });
    };
    let path = picked
        .into_path()
        .map_err(|e| format!("folder picker: {e}"))?;
    let value = files_dir_value_for(&path, own_home().as_deref());
    let entry = set_files_dir_via_daemon(Some(&value)).await?;
    Ok(FilesDirChange {
        cancelled: false,
        value: Some(value),
        entry: Some(entry),
    })
}

/// FR-84 D4 — "Use default": clear `files_dir` (the active user's
/// Downloads), through the daemon like every change to this key.
#[tauri::command]
pub async fn cmd_files_dir_default() -> Result<localapi::ConfigEntry, String> {
    set_files_dir_via_daemon(None).await
}

/// FR-84 D4 — "Open folder": the folder the DAEMON says drops land in, or —
/// before the first drop has created it — its nearest existing parent.
/// Takes no path from the page, and opens only a DIRECTORY: `explorer
/// <file>` / `open <file>` would launch a file rather than show it.
#[tauri::command]
pub async fn cmd_open_files_dir() -> Result<(), String> {
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    let status = client
        .status()
        .await
        .map_err(|e| daemon_message(&e.to_string()))?;
    let dir = status.files_dir.ok_or_else(|| {
        "The device service does not report where files land — update it, then try again."
            .to_string()
    })?;
    tokio::task::spawn_blocking(move || {
        let target = Path::new(&dir)
            .ancestors()
            .find(|a| a.is_dir())
            .map(Path::to_path_buf)
            .ok_or_else(|| format!("{dir} does not exist, nor does any folder above it"))?;
        open_path_in_explorer(&target)
    })
    .await
    .map_err(|e| format!("task join: {e}"))?
}

/// S7 — the embedded web window's label. The main tray window keeps its
/// close-to-hide behavior; a window with THIS label is destroyed on
/// close (see `main.rs`) so it never lingers as a hidden WebView2
/// process holding memory. Windows-only, like [`open_web_window`] — the
/// other platforms open the default browser instead.
#[cfg(windows)]
pub const WEB_WINDOW_LABEL: &str = "roomler-web";

/// S7 — open (or focus + navigate) the embedded WebView2 window on the
/// Roomler web app. The URL is an EXTERNAL origin, which Tauri keeps
/// outside the app's capability set — the page gets no `__TAURI__` IPC,
/// it's a plain Chromium view; sign-in persists in the webview profile
/// between opens.
#[cfg(windows)]
pub fn open_web_window<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    url: &str,
) -> Result<(), String> {
    use tauri::Manager;
    let parsed: tauri::Url = url.parse().map_err(|e| format!("invalid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("only http(s) URLs can be opened".to_string());
    }
    if let Some(existing) = app.get_webview_window(WEB_WINDOW_LABEL) {
        // Reuse the window (and its signed-in session): navigate in place.
        existing
            .navigate(parsed)
            .map_err(|e| format!("navigating the Roomler window: {e}"))?;
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(());
    }
    tauri::WebviewWindowBuilder::new(app, WEB_WINDOW_LABEL, tauri::WebviewUrl::External(parsed))
        .title("Roomler")
        .inner_size(1280.0, 800.0)
        .build()
        .map_err(|e| format!("opening the Roomler window: {e}"))?;
    Ok(())
}

/// S7 — hybrid open policy: the in-app WebView2 window on Windows
/// (Chromium: the full WebRTC/WebCodecs viewer works), the default
/// browser elsewhere (WebKitGTK has no usable WebRTC; macOS WKWebView
/// loses the Chrome-tuned worker paths) and as the fallback when the
/// webview can't start (e.g. WebView2 runtime missing).
pub fn open_web_or_browser<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    url: &str,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        match open_web_window(app, url) {
            Ok(()) => return Ok(()),
            Err(e) => tracing::warn!(%e, "webview window failed — falling back to the browser"),
        }
    }
    open_in_browser(app, url)
}

/// The default browser, for everything but Linux. shell::open is deprecated
/// in favour of tauri-plugin-opener, but the shell plugin is already shipped
/// + initialised here; not worth a new plugin dependency for this path.
#[cfg(not(target_os = "linux"))]
fn open_in_browser<R: tauri::Runtime>(app: &tauri::AppHandle<R>, url: &str) -> Result<(), String> {
    #[allow(deprecated)]
    {
        use tauri_plugin_shell::ShellExt;
        app.shell()
            .open(url, None)
            .map_err(|e| format!("opening browser: {e}"))
    }
}

/// #2713 — Linux opens a link ONLY with the app registered for its scheme,
/// which for `https` is the person's web browser, and otherwise says there is
/// none, in the page and in a dialog.
///
/// ⚠️ Not `xdg-open` (what `shell::open` runs). When no app claims the
/// scheme, xdg-open (GNOME: `gio open`) falls back to the URL's CONTENT
/// type: it fetches the page, sees `text/html` and hands the URL to the
/// `text/html` default. Measured 2026-10-22 on a Fedora Asahi GNOME box with
/// no browser installed: View screen opened the viewer's URL in GNOME Text
/// Editor, which showed the page's HTML. A missing browser has to be an
/// error the person can act on, never a text editor.
///
/// ⚠️ The lookup reads the desktop's defaults through `XDG_CURRENT_DESKTOP`
/// (`gnome-mimeapps.list`, `kde-mimeapps.list`) and `XDG_DATA_DIRS` (where a
/// per-user Flatpak browser is exported). A companion the daemon started
/// had neither until the daemon began passing the session's environment on
/// (`roomlerd`'s `systemd_run_command`, same issue).
///
/// ⚠️ #2729 — the launch runs on the GTK main thread, because the activation
/// token that brings the browser forward comes from GDK
/// ([`launch_default_handler`]).
#[cfg(target_os = "linux")]
fn open_in_browser<R: tauri::Runtime>(app: &tauri::AppHandle<R>, url: &str) -> Result<(), String> {
    let link = url.to_string();
    let result = on_main_thread(app, move || launch_default_handler(&link)).and_then(|r| r);
    if let Err(e) = &result {
        tracing::warn!(%e, "opening a link failed");
        use tauri_plugin_dialog::{DialogExt as _, MessageDialogKind};
        app.dialog()
            .message(e.as_str())
            .title("Roomler")
            .kind(MessageDialogKind::Warning)
            .show(|_| {});
    }
    result
}

/// The app registered for the link's scheme, launched with an activation
/// token. ⚠️ GTK main thread only: the token comes from GDK.
///
/// ⚠️ #2729 — without a token, a browser that is ALREADY running opens the
/// tab and stays behind the companion: GNOME's focus-stealing prevention
/// will not raise a window for a request that names no user action, so to
/// the person View screen did nothing. The token (Wayland's
/// `xdg_activation_v1`, X11's startup id) ties the request to the click that
/// made it; the launched browser hands it to its running instance, which may
/// then come forward. It goes in the environment EXPLICITLY, in a plain GIO
/// context: GLib asks a launch context for one only when the app's desktop
/// file says `StartupNotify=true`, and Fedora's Chromium's does not.
/// Measured 2026-10-22 on the lab's Fedora Asahi GNOME box (GTK 3.24.52,
/// GLib 2.84, mutter 48, Chromium 148, the browser behind another window):
/// no context and GDK's own context both left it behind; the explicit
/// token brought it forward.
///
/// ⚠️ A PLAIN context, never GDK's own with the token set on it: on Wayland
/// GDK's answers `get_display` with the compositor socket's name
/// (`wayland-0`), and GIO writes that into the launched program's `DISPLAY`,
/// where an X11 client the browser starts would look for an X server that
/// does not exist. Measured on the same box: GDK's `'wayland-0'`, a plain
/// context's `None`.
#[cfg(target_os = "linux")]
fn launch_default_handler(url: &str) -> Result<(), String> {
    use gio::prelude::*;
    let scheme = url_scheme(url).ok_or_else(|| format!("not a link that can be opened: {url}"))?;
    let handler =
        gio::AppInfo::default_for_uri_scheme(scheme).ok_or_else(|| no_handler_message(scheme))?;
    let context = gio::AppLaunchContext::new();
    if let Some(token) = activation_token(&handler) {
        context.setenv("XDG_ACTIVATION_TOKEN", token.as_str());
        context.setenv("DESKTOP_STARTUP_ID", token.as_str());
    }
    handler
        .launch_uris(&[url], Some(&context))
        .map_err(|e| format!("{} could not open the link: {e}", handler.name()))
}

/// A token from the display server for launching `handler`, or `None` where
/// there is none to ask (no GDK display, or not on its thread). Best-effort:
/// the link opens either way.
#[cfg(target_os = "linux")]
fn activation_token(handler: &gio::AppInfo) -> Option<gio::glib::GString> {
    use gio::prelude::*;
    if !gtk::is_initialized_main_thread() {
        return None;
    }
    gtk::gdk::Display::default()?
        .app_launch_context()?
        .startup_notify_id(handler, &[])
}

/// Run `f` on the app's main thread and return its answer. Tauri runs the
/// task in place when the caller IS the main thread (the tray's Open
/// Roomler) and queues it otherwise (a command), so the wait cannot deadlock.
#[cfg(target_os = "linux")]
fn on_main_thread<R: tauri::Runtime, T: Send + 'static>(
    app: &tauri::AppHandle<R>,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(f());
    })
    .map_err(|e| format!("could not reach the app's main thread: {e}"))?;
    rx.recv_timeout(std::time::Duration::from_secs(10))
        .map_err(|_| "the app's main thread did not answer within 10 s".to_string())
}

/// A link's scheme (`https` of `https://…`), when it has a valid one: per
/// RFC 3986, a letter followed by letters, digits, `+`, `-` or `.`.
#[cfg(any(target_os = "linux", test))]
fn url_scheme(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once(':')?;
    let mut bytes = scheme.bytes();
    let valid = bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    (valid && !rest.is_empty()).then_some(scheme)
}

/// What the person reads when nothing on this computer opens `scheme` links.
#[cfg(any(target_os = "linux", test))]
fn no_handler_message(scheme: &str) -> String {
    if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        "No web browser is set up on this computer, so the link cannot open. Install one \
         (Firefox, for example) or choose a default web browser in your desktop's settings, \
         then try again."
            .to_string()
    } else {
        format!("Nothing on this computer opens {scheme}: links.")
    }
}

/// The configured server origin (normalised, validated) — the target for
/// the S7 "Open Roomler" entry points. Blocking (config load + service
/// probe): call from the blocking pool.
pub fn server_origin_blocking() -> Result<String, String> {
    let is_scm = probe_service_state().0 == "scmService";
    server_origin_from(&active_config(is_scm)?, daemon_node_status_blocking)
}

/// [`server_origin_blocking`] for the config in use (`active`), asking the
/// daemon (`daemon`) when it holds no enrollment. #3996 — or is not there. A
/// one-row Mac's screen worker (`run --supervised --unenrolled`) writes the
/// person's `config.toml` at its first start, with no enrollment in it, so
/// the file is missing only in the install's first seconds or on a device not
/// enrolled yet. Until #3996 a missing file ended here as "not enrolled", with
/// `config::load`'s "must be re-enrolled" in the log, and the daemon was never
/// asked.
fn server_origin_from(
    active: &ActiveConfig,
    daemon: impl FnOnce() -> Option<NodeStatus>,
) -> Result<String, String> {
    let not_enrolled = || "This device isn't enrolled yet — no server to open.".to_string();
    let cfg = active.load().map_err(|_| not_enrolled())?;
    // FR-43 P3a — on a one-row Mac the server is in the root daemon's enrollment,
    // not in the person's file.
    let server = match cfg.filter(AgentConfig::has_primary_enrollment) {
        Some(cfg) => cfg.server_url,
        None => daemon()
            .as_ref()
            .and_then(daemon_identity)
            .and_then(|id| id.server_url)
            .ok_or_else(not_enrolled)?,
    };
    let server = server.trim().trim_end_matches('/').to_string();
    if !server.starts_with("https://") && !server.starts_with("http://") {
        return Err("this device's config has no valid server URL".to_string());
    }
    Ok(server)
}

/// S7 — open the Roomler web app (this device's configured server) in
/// the embedded window / browser.
#[tauri::command]
pub async fn cmd_open_roomler(app: tauri::AppHandle) -> Result<(), String> {
    let url = tokio::task::spawn_blocking(server_origin_blocking)
        .await
        .map_err(|e| format!("task join: {e}"))??;
    open_web_or_browser(&app, &url)
}

/// S2/S7 — open the remote-control viewer for one of the agent-backed
/// devices this one can see (`{server}/tenant/{tid}/agent/{aid}/remote`) —
/// in-app on Windows, default browser elsewhere. The URL is constructed
/// ONLY from this device's own configured server origin + hex-validated
/// ids — never from peer-supplied strings — so a hostile device name
/// can't steer the view to a foreign site.
///
/// FR-84 D5c — `org` names the enrollment the device belongs to (the Devices
/// page lists one org at a time). A secondary org's device lives on THAT
/// org's server and tenant, which are read from this device's own
/// `[[orgs]]` entry — still never from anything the page or a peer supplied.
/// Absent / empty / `primary` = the primary enrollment, as before.
///
/// FR-43 P3a — a person's file on a one-row Mac holds no enrollment, so the same
/// fields come from this machine's root daemon ([`daemon_remote_target`]).
#[tauri::command]
pub async fn cmd_open_remote(
    app: tauri::AppHandle,
    agent_id: String,
    org: Option<String>,
) -> Result<(), String> {
    let aid = agent_id.trim().to_ascii_lowercase();
    if aid.len() != 24 || !aid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid device id".to_string());
    }
    let url = tokio::task::spawn_blocking(move || {
        let is_scm = probe_service_state().0 == "scmService";
        let (server, tid) = view_screen_target(
            &active_config(is_scm)?,
            org.as_deref(),
            daemon_node_status_blocking,
        )?;
        Ok::<String, String>(format!("{server}/tenant/{tid}/agent/{aid}/remote"))
    })
    .await
    .map_err(|e| format!("task join: {e}"))??;
    open_web_or_browser(&app, &url)
}

/// The `(server origin, tenant id)` a "View screen" for a device in `org`
/// opens against: from the config in use (`active`), or, when it holds no
/// enrollment, from the daemon's own `orgs` (`daemon`). #3996 — no file is a
/// file with no enrollment: ask the daemon.
fn view_screen_target(
    active: &ActiveConfig,
    org: Option<&str>,
    daemon: impl FnOnce() -> Option<NodeStatus>,
) -> Result<(String, String), String> {
    match active.load()?.filter(AgentConfig::has_primary_enrollment) {
        Some(cfg) => remote_target(&cfg, org),
        None => {
            let status =
                daemon().ok_or_else(|| "The Roomler service isn't answering.".to_string())?;
            daemon_remote_target(&status, org)
        }
    }
}

/// The `(server origin, tenant id)` a "View screen" for a device in `org`
/// opens against — the primary's scalar identity, or the named `[[orgs]]`
/// entry's. Both validated: an http(s) origin and a 24-hex tenant id. Pure
/// over the loaded config, so the resolution is unit-tested.
fn remote_target(cfg: &AgentConfig, org: Option<&str>) -> Result<(String, String), String> {
    let (server, tid) = match secondary_label(org) {
        None => (cfg.server_url.as_str(), cfg.tenant_id.as_str()),
        Some(label) => {
            let entry = cfg
                .orgs
                .iter()
                .find(|o| o.label == label)
                .ok_or_else(|| format!("this device has no enrollment labelled {label:?}"))?;
            (entry.server_url.as_str(), entry.tenant_id.as_str())
        }
    };
    checked_target(server, tid)
}

/// FR-43 P3a — [`remote_target`] from the daemon's own `orgs`, for a person's file
/// that holds no enrollment. Still this machine's word, and validated the same.
fn daemon_remote_target(
    status: &NodeStatus,
    org: Option<&str>,
) -> Result<(String, String), String> {
    let entry = match secondary_label(org) {
        None => status
            .orgs
            .iter()
            .find(|o| o.primary)
            .ok_or_else(|| "this device has no primary enrollment".to_string())?,
        Some(label) => status
            .orgs
            .iter()
            .find(|o| o.label == label)
            .ok_or_else(|| format!("this device has no enrollment labelled {label:?}"))?,
    };
    checked_target(&entry.server_url, entry.tenant_id.as_deref().unwrap_or(""))
}

/// The `[[orgs]]` label `org` names, if it names one and not the primary.
fn secondary_label(org: Option<&str>) -> Option<&str> {
    org.map(str::trim)
        .filter(|o| !o.is_empty() && *o != config::PRIMARY_ORG_LABEL)
}

/// An http(s) origin and a 24-hex tenant id, or a refusal: what a "View screen"
/// may open.
fn checked_target(server: &str, tid: &str) -> Result<(String, String), String> {
    let tid = tid.trim().to_ascii_lowercase();
    if tid.len() != 24 || !tid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("this device's config has no valid tenant id for that organization".into());
    }
    let server = server.trim().trim_end_matches('/').to_string();
    if !server.starts_with("https://") && !server.starts_with("http://") {
        return Err("this device's config has no valid server URL for that organization".into());
    }
    Ok((server, tid))
}

/// S2 — what [`cmd_tail_log`] returns to the log-viewer card.
#[derive(Debug, Serialize)]
pub struct LogTailReport {
    pub path: String,
    pub size: u64,
    pub content: String,
}

/// S2 — bounded tail of a daemon log (`daemon` / `service` / `panic`).
/// Daemon-verb first (role-correct paths, incl. SYSTEM-profile files
/// this app can't read); direct-file fallback covers a stopped daemon
/// for the files that ARE readable (per-user + `service-logs`).
#[tauri::command]
pub async fn cmd_tail_log(source: String, max_bytes: Option<u64>) -> Result<LogTailReport, String> {
    if let Ok(mut client) = localapi::connect().await
        && let Ok((path, size, content)) = client.tail_log(&source, max_bytes).await
    {
        return Ok(LogTailReport {
            path,
            size,
            content,
        });
    }
    tokio::task::spawn_blocking(move || {
        let path = roomler_node_core::logging::tail_source_path(&source)
            .ok_or_else(|| format!("no log file found for source {source:?}"))?;
        let cap = max_bytes.unwrap_or(32 * 1024).clamp(512, 64 * 1024);
        let (size, content) = roomler_node_core::logging::read_tail(&path, cap)
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        Ok(LogTailReport {
            path: path.display().to_string(),
            size,
            content,
        })
    })
    .await
    .map_err(|e| format!("task join: {e}"))?
}

/// Update the device name. Effective on next WS reconnect — the agent
/// re-sends `rc:agent.hello` with the new name.
///
/// Prefers the RUNNING daemon's `SetDeviceName` LocalAPI verb: the daemon
/// writes ITS OWN config, which is profile-correct AND needs no elevation
/// even for a machine-global SCM install (the split-brain fix's final
/// piece — an unelevated desktop app can't write `%PROGRAMDATA%` itself).
/// Falls back to the direct file write when no daemon is listening or it
/// predates the verb.
#[tauri::command]
pub async fn cmd_set_device_name(name: String) -> Result<StatusReport, String> {
    let trimmed = name.trim().to_string();
    if trimmed.is_empty() {
        return Err("Device name is empty".to_string());
    }
    // Daemon not running ⇒ skip to the direct write (the only path left).
    if let Ok(mut client) = localapi::connect().await {
        match client.set_device_name(&trimmed).await {
            Ok(_) => {
                return tokio::task::spawn_blocking(status_report)
                    .await
                    .map_err(|e| format!("task join: {e}"));
            }
            Err(e) => {
                // #2891 — a ROOT daemon that refused this unprivileged app (a
                // Linux system install's person socket): its words stand. The
                // per-user file below is not its, and may be a stale copy
                // whose rename no daemon would ever read.
                if refused_by_root_daemon(&mut client).await {
                    return Err(daemon_message(&e.to_string()));
                }
                // Old daemon without the verb (or a daemon-side failure) —
                // fall back to the direct write so a legacy install still
                // renames; the write path reports its own honest errors.
                tracing::warn!(%e, "daemon rename verb unavailable — using direct config write");
            }
        }
    }
    tokio::task::spawn_blocking(move || set_device_name_blocking(trimmed))
        .await
        .map_err(|e| format!("task join: {e}"))?
}

fn set_device_name_blocking(name: String) -> Result<StatusReport, String> {
    let trimmed = name.trim().to_string();
    if trimmed.is_empty() {
        return Err("Device name is empty".to_string());
    }
    let is_scm = probe_service_state().0 == "scmService";
    let active = active_config(is_scm)?;
    let path = active.path();
    let machine_global = is_machine_global(path);
    let mut cfg = active.load()?.ok_or_else(|| no_config_here(path))?;
    cfg.machine_name = trimmed;
    config::save(path, &cfg).map_err(|e| explain_save_error(e, path, machine_global))?;
    Ok(status_report())
}

/// Default device name for first enrollment — the local hostname.
/// The SPA pre-fills the device-name field with this so the operator
/// usually accepts it as-is. Falls back to "my-device" if the OS
/// hostname call fails.
#[tauri::command]
pub fn cmd_default_device_name() -> String {
    gethostname::gethostname()
        .into_string()
        .unwrap_or_else(|_| "my-device".to_string())
}

/// Spawn `roomlerd self-update --check-only` and parse the
/// stdout — looks for the "Update available" sentinel line and
/// extracts the version pair.
///
/// #2936 — `async`, the wait on a blocking thread: a synchronous command runs
/// on the app's main thread, and this one spawns `roomlerd` and waits for a
/// network round-trip, which froze the window for the whole check.
#[tauri::command]
pub async fn cmd_check_update() -> Result<String, String> {
    tokio::task::spawn_blocking(check_update_blocking)
        .await
        .map_err(|e| format!("task join: {e}"))?
}

fn check_update_blocking() -> Result<String, String> {
    let exe = agent_exe_path()?;
    let output = no_window_command(&exe)
        .args(["self-update", "--check-only"])
        .output()
        .map_err(|e| format!("Spawning self-update: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "self-update --check-only exited {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Trigger the actual self-update. On perMachine installs this
/// surfaces UAC (Feature 1 from the rc.18 plan). The agent exits
/// after spawning msiexec so subsequent status polls show "service
/// not running" briefly while the installer runs.
///
/// FR-27 — returns what the daemon said, instead of nothing.
///
/// On Windows the daemon spawns msiexec and exits, so there is nothing to wait
/// for and the detached spawn is right. Everywhere else the command RETURNS,
/// and on macOS what it returns is the part that matters: a non-root
/// invocation queues the root update helper (`com.roomler.update`) and prints
/// where to watch. Discarding that left the button looking like it had done
/// nothing — on the one platform where it had in fact done the right thing.
#[tauri::command]
pub fn cmd_apply_update() -> Result<String, String> {
    let exe = agent_exe_path()?;
    #[cfg(windows)]
    {
        // Detached — the daemon hands off to msiexec and exits; blocking the
        // tray's event loop on that would freeze the UI mid-install.
        no_window_command(&exe)
            .arg("self-update")
            .spawn()
            .map_err(|e| format!("Spawning self-update: {e}"))?;
        Ok("Update started. The device service will restart when it finishes.".to_string())
    }
    #[cfg(not(windows))]
    {
        let out = no_window_command(&exe)
            .arg("self-update")
            .output()
            .map_err(|e| format!("Spawning self-update ({}): {e}", exe.display()))?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if stderr.is_empty() { stdout } else { stderr });
        }
        Ok(stdout)
    }
}

/// Register the agent for auto-start via either Scheduled Task
/// (perUser flavour) or SCM service (perMachine flavour). The CLI
/// figures out which one based on its own install flavour.
#[tauri::command]
pub fn cmd_service_install(as_service: bool) -> Result<(), String> {
    let exe = agent_exe_path()?;
    let mut cmd = no_window_command(&exe);
    cmd.arg("service").arg("install");
    if as_service {
        cmd.arg("--as-service");
    }
    let status = cmd
        .status()
        .map_err(|e| format!("Spawning service install: {e}"))?;
    if !status.success() {
        return Err(format!("service install exited {:?}", status.code()));
    }
    Ok(())
}

/// Symmetric uninstall.
#[tauri::command]
pub fn cmd_service_uninstall(as_service: bool) -> Result<(), String> {
    let exe = agent_exe_path()?;
    let mut cmd = no_window_command(&exe);
    cmd.arg("service").arg("uninstall");
    if as_service {
        cmd.arg("--as-service");
    }
    let status = cmd
        .status()
        .map_err(|e| format!("Spawning service uninstall: {e}"))?;
    if !status.success() {
        return Err(format!("service uninstall exited {:?}", status.code()));
    }
    Ok(())
}

/// Report the service's current state (Running / Stopped /
/// NotInstalled). Returns stdout verbatim — the SPA renders it as
/// a one-line status badge.
#[tauri::command]
pub fn cmd_service_status(as_service: bool) -> Result<String, String> {
    let exe = agent_exe_path()?;
    let mut cmd = no_window_command(&exe);
    cmd.arg("service").arg("status");
    if as_service {
        cmd.arg("--as-service");
    }
    let out = cmd
        .output()
        .map_err(|e| format!("Spawning service status: {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// FR-84 D3 — what the daemon said to "Apply now".
#[derive(Debug, Serialize)]
pub struct RestartReport {
    /// Accepted: the daemon is on its way out.
    pub started: bool,
    /// `scm` | `task` | `systemd` | `launchd` | `macos-supervisor`.
    pub supervisor: String,
    /// `supervisor` | `caller` — see [`cmd_restart_wait`].
    pub restart_by: String,
    pub exit_code: i32,
    /// The process that is leaving (pid + start time, `0` = not reported);
    /// [`cmd_restart_wait`] waits for another.
    pub pid: u32,
    pub started_at_ms: u64,
    /// #1684 — how long the supervisor says the relaunch may take, in seconds
    /// (systemd: `TimeoutStopSec + RestartSec`); `None` for a non-systemd or
    /// older daemon. [`cmd_restart_wait`] waits at least this long.
    pub restart_within_s: Option<u64>,
    /// Refused: the daemon's own reason, shown verbatim.
    pub refusal: Option<String>,
    /// The daemon predates the verb.
    pub predates: bool,
}

/// FR-84 D3 — ask the daemon to restart itself through its supervisor. The
/// daemon decides: a refusal (no supervisor it can prove, the device's
/// `local_restart_enabled` off, a recording running, a restart moments ago)
/// comes back as `refusal`, never as an error; `Err` means the service could
/// not be asked at all.
#[tauri::command]
pub async fn cmd_restart_daemon(reason: String) -> Result<RestartReport, String> {
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    let answer = client
        .restart_daemon(&reason)
        .await
        .map_err(|e| format!("asking the device service to restart: {e}"))?;
    let mut report = RestartReport {
        started: false,
        supervisor: String::new(),
        restart_by: String::new(),
        exit_code: 0,
        pid: 0,
        started_at_ms: 0,
        restart_within_s: None,
        refusal: None,
        predates: false,
    };
    match answer {
        localapi::RestartAnswer::Accepted {
            supervisor,
            restart_by,
            exit_code,
            leaving,
            restart_within_s,
        } => {
            tracing::info!(%supervisor, %restart_by, exit_code, pid = ?leaving.pid, restart_within_s, %reason,
                "restart accepted by the device service");
            report.started = true;
            report.supervisor = supervisor;
            report.restart_by = restart_by;
            report.exit_code = exit_code;
            report.pid = leaving.pid.unwrap_or(0);
            report.started_at_ms = leaving.started_at_ms.unwrap_or(0);
            report.restart_within_s = restart_within_s;
        }
        localapi::RestartAnswer::Refused(why) => {
            tracing::info!(refusal = %why, "restart refused by the device service");
            report.refusal = Some(why);
        }
        localapi::RestartAnswer::Unsupported(_) => report.predates = true,
    }
    Ok(report)
}

/// FR-84 D3 — wait (≤ 60 s) until a daemon process other than the one that
/// accepted (`old_pid` + `old_started_at_ms`, from [`RestartReport`]) answers,
/// returning its pid. When the relaunch is ours (`restart_by = "caller"`, the
/// Windows Scheduled Task), run `roomlerd service start` whenever nothing
/// answers, again every few seconds until something does — the task's
/// `IgnoreNew` drops a start that lands while the old instance is still
/// exiting (`localapi::wait_for_restart`).
#[tauri::command]
pub async fn cmd_restart_wait(
    old_pid: u32,
    old_started_at_ms: u64,
    restart_by: String,
    // #1684 — the supervisor's stop+relaunch bound from `cmd_restart_daemon`'s
    // report (`None` for a non-systemd/older daemon). Optional so an older
    // front that omits it still behaves as before. The wait never shortens
    // below the 60 s floor.
    restart_within_s: Option<u64>,
) -> Result<Option<u32>, String> {
    let start = || async {
        tokio::task::spawn_blocking(run_service_start)
            .await
            .map_err(|e| format!("service start task: {e}"))?
    };
    let wait = localapi::restart_wait(restart_within_s, std::time::Duration::from_secs(60));
    localapi::wait_for_restart(
        localapi::DaemonInstance::leaving(old_pid, old_started_at_ms),
        restart_by == "caller",
        start,
        wait,
    )
    .await
    .inspect_err(|why| tracing::warn!(%why, "restart: the device service did not come back"))
}

/// `roomlerd service start`, the caller half of a restart under the Scheduled
/// Task. Blocking; bounded at 20 s.
fn run_service_start() -> Result<(), String> {
    let exe = agent_exe_path()?;
    #[cfg(windows)]
    {
        match spawn_no_inherit_and_wait(&exe, "service start", std::time::Duration::from_secs(20))?
        {
            0 => Ok(()),
            code => Err(format!("`roomlerd service start` exited {code}")),
        }
    }
    #[cfg(not(windows))]
    {
        let out = no_window_command(&exe)
            .args(["service", "start"])
            .output()
            .map_err(|e| format!("Spawning service start ({}): {e}", exe.display()))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
}

/// Run `exe args` with NO handle inheritance and no console window, and wait
/// for it (killing it past `timeout`). Returns its exit code.
///
/// `std::process::Command` on Windows always passes `bInheritHandles = TRUE`,
/// so a child gets every inheritable handle this process holds — the class of
/// leak #1035 found (a companion holding a daemon's route ports). The child
/// here is short-lived and the daemon it starts is the Task Scheduler's child,
/// not ours; this makes "nothing of ours travels" true by construction rather
/// than by that argument.
#[cfg(windows)]
fn spawn_no_inherit_and_wait(
    exe: &std::path::Path,
    args: &str,
    timeout: std::time::Duration,
) -> Result<u32, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CreateProcessW, GetExitCodeProcess, PROCESS_INFORMATION, STARTUPINFOW,
        TerminateProcess, WaitForSingleObject,
    };
    let app: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    // CreateProcessW may write into the command-line buffer, so it is ours
    // and mutable. The executable is quoted (a path with spaces), the
    // arguments are fixed words.
    let mut cmdline: Vec<u16> = format!("\"{}\" {args}", exe.display())
        .encode_utf16()
        .chain(Some(0))
        .collect();
    // SAFETY: plain-old-data structs, all-zero is their documented initial
    // state (with `cb` set below).
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    // SAFETY: as above.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is valid for the call — `app` and `cmdline` are
    // NUL-terminated UTF-16 buffers that outlive it, the optional ones are
    // null, and `si` / `pi` are live locals.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            cmdline.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0, // bInheritHandles = FALSE
            CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(format!(
            "starting {}: {}",
            exe.display(),
            std::io::Error::last_os_error()
        ));
    }
    let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: `pi` holds live handles CreateProcessW just returned; each is
    // closed exactly once below.
    unsafe {
        CloseHandle(pi.hThread);
        let result = if WaitForSingleObject(pi.hProcess, millis) == WAIT_OBJECT_0 {
            let mut code = 0u32;
            if GetExitCodeProcess(pi.hProcess, &mut code) != 0 {
                Ok(code)
            } else {
                Err(format!(
                    "reading the exit code: {}",
                    std::io::Error::last_os_error()
                ))
            }
        } else {
            TerminateProcess(pi.hProcess, 1);
            Err(format!(
                "`{} {args}` did not finish within {} s",
                exe.display(),
                timeout.as_secs()
            ))
        };
        CloseHandle(pi.hProcess);
        result
    }
}

/// The host permissions the agent needs, and whether the OS has granted them.
///
/// Only macOS gates these, and it does so SILENTLY: without Screen Recording
/// the remote screen is wallpaper-only, and without Accessibility every
/// injected key and click is dropped — neither reports an error to anyone.
/// That is the entire reason this panel exists.
#[derive(serde::Serialize)]
pub struct PermissionState {
    /// False where there is nothing to show: a platform with no permission
    /// model, and (#3164) a Mac whose agent did not say what it holds.
    pub applicable: bool,
    pub screen_recording: bool,
    pub accessibility: bool,
}

/// #3164 — the AGENT's grants, as its own status reports them
/// (`NodeStatus::macos_grants`). This used to ask TCC about THIS process,
/// `ai.roomler.agent-tray`, which never holds either grant and never needs to,
/// so the card asked for both after the person had granted them to `roomlerd`.
/// No answer (an agent that predates the field, one not running, a root half
/// with no GUI session) shows no card: this app's own grants say nothing about
/// the agent's, and "Service offline" already says the rest.
pub(crate) fn permission_state(grants: Option<roomler_localapi::MacosGrants>) -> PermissionState {
    match grants {
        Some(g) => PermissionState {
            applicable: true,
            screen_recording: g.screen_recording,
            accessibility: g.accessibility,
        },
        None => PermissionState {
            applicable: false,
            screen_recording: true,
            accessibility: true,
        },
    }
}

/// ASYNC: it asks the agent over the LocalAPI, which must stay off the UI
/// thread (`cmd_status`'s reason).
#[tauri::command]
pub async fn cmd_permissions() -> PermissionState {
    let grants = if cfg!(target_os = "macos") {
        daemon_node_status().await.and_then(|s| s.macos_grants)
    } else {
        None
    };
    permission_state(grants)
}

/// Open the Settings pane where the agent's permission is switched on.
///
/// #3164 — only the pane. This used to ask for the permission first, FROM THIS
/// APP: that registered the menu-bar app itself in the pane (the "Roomler"
/// entry, whose grant changes nothing), beside the agent's own `roomlerd`
/// entry, which the agent registers itself when it starts
/// (`macos_permission_preflight`). One entry to switch on is the whole point.
///
/// `which` is `"screen"` or `"input"`.
#[tauri::command]
pub fn cmd_request_permission(which: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use roomler_node_core::tcc;
        match which.as_str() {
            "screen" => {
                tcc::open_settings_pane(tcc::PANE_SCREEN_RECORDING);
                Ok(())
            }
            "input" => {
                tcc::open_settings_pane(tcc::PANE_ACCESSIBILITY);
                Ok(())
            }
            other => Err(format!("unknown permission {other:?}")),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = which;
        Err("this platform does not gate capture or input permissions".into())
    }
}

/// Open the daemon's log directory in the OS file manager. ASYNC because
/// resolving the directory probes the service flavour (shells out to the
/// daemon CLI) — that must stay off the UI thread.
#[tauri::command]
pub async fn cmd_open_log_dir() -> Result<(), String> {
    tokio::task::spawn_blocking(open_log_dir_blocking)
        .await
        .map_err(|e| format!("task join: {e}"))?
}

/// The blocking body — also called from the tray menu (via its own
/// blocking-pool spawn in `tray.rs`).
pub fn open_log_dir_blocking() -> Result<(), String> {
    let is_scm = probe_service_state().0 == "scmService";
    let path = resolve_log_dir_path(is_scm).ok_or_else(|| "log dir not resolvable".to_string())?;
    // Create it if the daemon hasn't written a log here yet, so the folder
    // opens instead of failing. Best-effort: an SCM service-logs dir is
    // SYSTEM-created and already exists on a live install.
    let _ = std::fs::create_dir_all(&path);
    open_path_in_explorer(&path)
}

/// Open the daemon's config directory in the OS file manager. ASYNC for the
/// same flavour-probe reason as [`cmd_open_log_dir`].
#[tauri::command]
pub async fn cmd_open_config_dir() -> Result<(), String> {
    tokio::task::spawn_blocking(|| {
        let is_scm = probe_service_state().0 == "scmService";
        let dir = resolve_config_dir_path(is_scm)
            .ok_or_else(|| "config dir not resolvable".to_string())?;
        open_path_in_explorer(&dir)
    })
    .await
    .map_err(|e| format!("task join: {e}"))?
}

/// Approve a pending operator-consent prompt over the LocalAPI (P2b). The daemon
/// owns the profile-correct sentinel dir, so this works even when the agent runs
/// as SYSTEM — where the tray writing the sentinel itself would land in the
/// wrong profile and the agent would never see it.
///
/// #3873 — `session` is the question the page shows, `None` when it shows
/// none: that click is logged too ([`answer_click`]). #3987 — `shown` is how
/// long, in ms, the page has shown that question.
#[tauri::command]
pub async fn cmd_consent_approve(
    session: Option<String>,
    shown: Option<f64>,
) -> Result<String, String> {
    consent_decide(session.as_deref(), true, shown).await
}

/// Deny a pending operator-consent prompt over the LocalAPI.
#[tauri::command]
pub async fn cmd_consent_deny(
    session: Option<String>,
    shown: Option<f64>,
) -> Result<String, String> {
    consent_decide(session.as_deref(), false, shown).await
}

/// Send an Approve/Deny decision to the daemon over the LocalAPI.
async fn consent_decide(
    session: Option<&str>,
    allow: bool,
    shown: Option<f64>,
) -> Result<String, String> {
    // #3987 — how long the click's question has been in front of the person.
    let in_front = crate::panels::in_front_for(
        crate::panels::consent_raised_ago(std::time::Instant::now()),
        shown_for(shown),
    );
    answer_click(
        session,
        allow,
        in_front,
        CONSENT_ANSWER_WITHIN,
        |session, allow| async move {
            let mut client = connect_service().await.map_err(AskError::Connect)?;
            client
                .consent_decide(&session, allow)
                .await
                .map_err(AskError::Request)
        },
    )
    .await
}

/// #3873 — how long a click's answer may take, from the connect to the
/// daemon's reply: above the daemon's own bounds on an answer, who is at the
/// seat (1.5 s, `files::SEAT_LOOKUP_WAIT`) and a one-row Mac's relay to its
/// root half (5 s, `consent_relay::DECIDE_WITHIN`). Until #3873 nothing
/// bounded it: an answer that never came kept the page "sending" for good,
/// and it dropped every later click on the question without a word.
const CONSENT_ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// #3873 — what the page shows for a click with no question on it.
const NO_QUESTION: &str = "No question is waiting for an answer here, so nothing was sent.";

/// #3987 — the page's `shown`, in ms, as a time. Anything but a finite
/// number at or above zero is not known.
fn shown_for(ms: Option<f64>) -> Option<Duration> {
    ms.filter(|m| m.is_finite() && *m >= 0.0)
        .and_then(|m| Duration::try_from_secs_f64(m / 1000.0).ok())
}

/// #3873 — the consent read's name in the refresh ledger.
const CONSENT_PENDING_SURFACE: &str = "consent_pending";

/// Why a click's answer did not come back from the daemon.
#[derive(Debug)]
enum AskError {
    /// The LocalAPI endpoint could not be reached.
    Connect(std::io::Error),
    /// Reached, and the request failed: the daemon's own refusal
    /// (`localapi error: …`), or the connection.
    Request(std::io::Error),
}

/// #3873 — one click on Approve or Deny, from the page to the daemon: in the
/// log when it arrives and again with its outcome, and given `within` for the
/// daemon's answer. `ask` is the round trip ([`consent_decide`]'s LocalAPI
/// call). Returns what the page shows: `approved` / `denied`, or the reason.
/// #3987 — `in_front` is how long the click's question has been in front of
/// the person ([`crate::panels::in_front_for`]).
///
/// Until #3873 no step of a click logged anything and none had a bound: on a
/// Linux system install two clicks on a question the prompt window showed
/// left no line in this app's log or the daemon's, and the question timed
/// out (0.4.221 release lab).
async fn answer_click<F, Fut>(
    session: Option<&str>,
    allow: bool,
    in_front: Option<Duration>,
    within: Duration,
    ask: F,
) -> Result<String, String>
where
    F: FnOnce(String, bool) -> Fut,
    Fut: std::future::Future<Output = Result<bool, AskError>>,
{
    let verb = if allow { "Approve" } else { "Deny" };
    let Some(session) = session.filter(|s| !s.is_empty()) else {
        tracing::warn!(
            verb,
            "consent: a click with no question on the page; nothing was sent"
        );
        return Err(NO_QUESTION.into());
    };
    // #3987 — a click this soon after its question came to the front may
    // have been aimed at what was under the pointer before it: in the log
    // with why, and never sent. The page shows why, and the next click goes.
    if !crate::panels::click_armed(in_front) {
        let after = in_front.unwrap_or_default();
        tracing::warn!(
            verb,
            session,
            ?after,
            arming = ?crate::panels::CONSENT_ARMING,
            "consent: a click arrived too soon after the question came to the front; nothing was sent"
        );
        return Err(format!(
            "Nothing was sent: this click came {:.1} s after the question came up, too soon to \
             be sure it was meant for it. Click again to answer.",
            after.as_secs_f64()
        ));
    }
    tracing::info!(
        verb,
        session,
        "consent: a click arrived; asking the device service"
    );
    let (shown, why) = match tokio::time::timeout(within, ask(session.to_string(), allow)).await {
        Ok(Ok(true)) => {
            tracing::info!(verb, session, "consent: the device service took the answer");
            return Ok(if allow { "approved" } else { "denied" }.into());
        }
        Ok(Ok(false)) => (
            "The device service did not take the answer: this question is no longer waiting for \
             one (answered, withdrawn or expired)."
                .to_string(),
            "the device service has no such question waiting (answered, withdrawn or expired)"
                .to_string(),
        ),
        // #3998 — no service at all, said plainly.
        Ok(Err(AskError::Connect(e))) if crate::tray::no_service(&e) => (
            "Could not reach the device service: it is not running.".to_string(),
            describe_io("connect", &e),
        ),
        Ok(Err(AskError::Connect(e))) => (
            format!("Could not reach the device service: {e}"),
            describe_io("connect", &e),
        ),
        Ok(Err(AskError::Request(e))) => match e.to_string().strip_prefix("localapi error: ") {
            // The daemon's own refusal: its words, as they are (#3845's seat
            // check, a one-row Mac's relay, an id it does not know).
            Some(words) => (words.to_string(), words.to_string()),
            None => (
                format!("No answer from the device service: {e}"),
                describe_io("consent_decide", &e),
            ),
        },
        Err(_) => {
            tracing::warn!(
                verb,
                session,
                ?within,
                "consent: no answer from the device service in time; the click is not taken"
            );
            return Err(format!(
                "No answer from the device service within {within:?}. Try again."
            ));
        }
    };
    tracing::warn!(verb, session, reason = %why, "consent: the answer was not taken");
    Err(shown)
}

/// List consent requests currently awaiting a decision — asked of the daemon
/// over the LocalAPI (it reads its own, profile-correct sentinel dir). The
/// prompt window and the main window's fallback modal poll this. `ConsentRequest`
/// serialises to the same `{session_id, controller_name, permissions,
/// timeout_secs}` shape the pages already consume.
///
/// #3873 — a read that fails is an `Err`, not an empty list
/// ([`pending_answer`]): both pages stay quiet on it and keep what they show.
#[tauri::command]
pub async fn cmd_get_pending_consents() -> Result<Vec<ConsentRequest>, String> {
    let read = match connect_service().await {
        Ok(mut c) => c
            .consent_pending()
            .await
            .map_err(|e| ("consent_pending", e)),
        Err(e) => Err(("connect", e)),
    };
    pending_answer(read)
}

/// #3873 — what the pages get for their read of the questions: the list, or,
/// for a read that failed, an error. An empty list clears the question a
/// page shows; a failed read keeps it, since the daemon may still be asking
/// it, and a click on it reaches [`answer_click`], which logs what becomes of
/// it. Until #3873 a failed read was an empty list: the prompt window let go
/// of the question while it stayed on screen, and dropped a click on it. The
/// failure is in the log through the refresh ledger, once a streak; a daemon
/// that is not running is quiet, as on every other surface.
fn pending_answer(
    read: Result<Vec<ConsentRequest>, (&'static str, std::io::Error)>,
) -> Result<Vec<ConsentRequest>, String> {
    match read {
        Ok(list) => {
            refresh_ok(CONSENT_PENDING_SURFACE);
            Ok(list)
        }
        Err((stage, e)) if stage == "connect" && e.kind() == std::io::ErrorKind::NotFound => {
            Err(describe_io(stage, &e))
        }
        Err((stage, e)) => Err(refresh_failed(
            CONSENT_PENDING_SURFACE,
            describe_io(stage, &e),
        )),
    }
}

/// #2815 — must the main window's modal ask the question itself? Only when
/// the prompt window could not be opened. Otherwise that window is asking,
/// and a modal under it would put two Approve buttons on one decision.
#[tauri::command]
pub fn cmd_consent_modal_needed() -> bool {
    crate::panels::consent_modal_needed()
}

/// FR-27 — remote-control sessions currently LIVE on this device, for the
/// "Being viewed by …" banner.
///
/// #3998 — a read that fails is an `Err`, not an empty list
/// ([`sessions_answer`]): the banner keeps its words on it, and the session
/// watch in `main.rs` decides whether the banner stays up.
#[tauri::command]
pub async fn cmd_rc_sessions() -> Result<Vec<roomler_localapi::RcSessionInfo>, String> {
    let read = match connect_service().await {
        Ok(mut c) => c.rc_sessions().await.map_err(|e| ("rc_sessions", e)),
        Err(e) => Err(("connect", e)),
    };
    sessions_answer(read)
}

/// #3998 — what the banner page gets for its read of the sessions: the list,
/// or, for a read that failed, why. Until #3998 a failed read was an empty
/// list, and the banner said "Being viewed" with no name and offered a
/// Disconnect that ended nothing.
fn sessions_answer(
    read: Result<Vec<roomler_localapi::RcSessionInfo>, (&'static str, std::io::Error)>,
) -> Result<Vec<roomler_localapi::RcSessionInfo>, String> {
    read.map_err(|(stage, e)| describe_io(stage, &e))
}

/// #3998 — [`localapi::connect`] for the consent prompt, the session banner
/// and the tray's red: a connect that failed while this person's own
/// endpoint is gone comes back as no service ([`proven`]).
///
/// #4020 — and for every other connect of this app whose error is read: a
/// read that tells "not running" apart from another failure (the Overview's
/// encoders and files cards, the device view, the Routes, Recordings and
/// Devices pages), and an action whose error is shown as text, which keeps
/// its words. Until #4020 those used the plain connect, so on a Linux system
/// install or a Mac with the service stopped the Overview's cards said
/// `Error` with the system socket's `PermissionDenied` (the 0.4.225 lab). A
/// connect whose error nothing reads stays plain: a best-effort read with a
/// fallback of its own, where the proof would probe the person's own
/// endpoint for nothing. The test `only_a_connect_nobody_reads_stays_plain`
/// holds that list.
pub(crate) async fn connect_service() -> std::io::Result<localapi::Client> {
    match localapi::connect().await {
        Ok(client) => Ok(client),
        Err(e) => Err(proven(e, localapi::own_endpoint_gone().await)),
    }
}

/// #3998 — a failed connect's error, or, when this person's own endpoint is
/// gone (`own_endpoint_gone`), `NotFound`: no device service is there for
/// them, which the tray reads as an answer ([`crate::tray::no_service`]).
/// On a Linux system install and on a Mac, `connect`'s error is its last
/// endpoint's, the system socket in a folder only root may enter, so a
/// stopped daemon read there as `PermissionDenied` (os error 13), the words
/// a click's status line showed in the 0.4.224 Linux lab.
pub(crate) fn proven(e: std::io::Error, own_endpoint_gone: bool) -> std::io::Error {
    if own_endpoint_gone && !crate::tray::no_service(&e) {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "the device service is not running: this account's own LocalAPI endpoint is gone",
        )
    } else {
        e
    }
}

/// FR-27 — the banner's Disconnect. Ends a live session from the DEVICE side;
/// the daemon closes the peer and tells the server, exactly as the Windows
/// overlay's own button does.
#[tauri::command]
pub async fn cmd_rc_disconnect(session: String) -> Result<(), String> {
    let mut client = connect_service()
        .await
        .map_err(|e| format!("Device service unreachable: {e}"))?;
    let ok = client
        .rc_disconnect(&session)
        .await
        .map_err(|e| format!("LocalAPI error: {e}"))?;
    if ok {
        Ok(())
    } else {
        Err("That session is no longer active.".into())
    }
}

// ─── declared routes (P6 — the Tunnels pane) ───────────────────────

/// FR-84 D1 — what the Routes view renders: the declared routes AND the live
/// flows, read on ONE LocalAPI connection, or `available: false` with a
/// `reason` the page shows verbatim.
///
/// Never rejects. Before FR-84 the view issued `cmd_route_list` and
/// `cmd_flows` as two parallel calls (two more pipe opens in the same
/// millisecond as the device-view poll), and each turned ANY error into
/// `[]` — which the page painted as "no routes yet". A failure is a STATE
/// here: the page keeps its last good data and says since when and why.
#[derive(Debug, Serialize)]
pub struct TunnelsView {
    /// Both reads succeeded on one connection.
    pub available: bool,
    /// Why not, when `available` is false — the stage that failed, the io
    /// error kind and the raw OS error (231 = `ERROR_PIPE_BUSY`).
    pub reason: Option<String>,
    pub routes: Vec<roomler_localapi::RouteInfo>,
    pub flows: Vec<FlowInfo>,
}

impl TunnelsView {
    fn unavailable(reason: String) -> Self {
        Self {
            available: false,
            reason: Some(reason),
            routes: Vec::new(),
            flows: Vec::new(),
        }
    }
}

#[tauri::command]
pub async fn cmd_tunnels_view() -> TunnelsView {
    const SURFACE: &str = "tunnels";
    let mut client = match connect_service().await {
        Ok(c) => c,
        Err(e) => {
            return TunnelsView::unavailable(refresh_failed(SURFACE, describe_io("connect", &e)));
        }
    };
    let routes = match client.route_list().await {
        Ok(r) => r,
        Err(e) => {
            return TunnelsView::unavailable(refresh_failed(
                SURFACE,
                describe_io("route_list", &e),
            ));
        }
    };
    let flows = match client.flows().await {
        Ok(f) => f,
        Err(e) => {
            return TunnelsView::unavailable(refresh_failed(SURFACE, describe_io("flows", &e)));
        }
    };
    refresh_ok(SURFACE);
    TunnelsView {
        available: true,
        reason: None,
        routes,
        flows,
    }
}

/// FR-84 D1 — replace a declared route in ONE step (`RouteUpdate`). The
/// daemon validates the replacement exactly like an add and refuses it
/// without touching the running route; its messages surface verbatim on the
/// form. A daemon older than the verb answers "unknown variant", which is
/// rendered as "predates route editing" rather than as a stack of JSON.
#[tauri::command]
pub async fn cmd_route_update(
    route: roomler_localapi::RouteDescriptor,
) -> Result<roomler_localapi::RouteDescriptor, String> {
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    client
        .route_update(route)
        .await
        .map_err(|e| explain_route_edit_error(&e.to_string()))
}

/// The one reply an old daemon gives to a verb it has never heard of.
fn explain_route_edit_error(message: &str) -> String {
    if message.contains("unknown variant") {
        "The device service predates route editing — update it, then try again.".to_string()
    } else {
        message.to_string()
    }
}

/// Declare a daemon-supervised route. The daemon validates + persists it
/// (its config `[[tunnel_routes]]`) and reconciles it into a live flow;
/// its error strings (bad node, duplicate port, config write failure)
/// surface verbatim on the form. Returns the effective descriptor (id
/// generated when the form left it blank).
#[tauri::command]
pub async fn cmd_route_add(
    route: roomler_localapi::RouteDescriptor,
) -> Result<roomler_localapi::RouteDescriptor, String> {
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    client.route_add(route).await.map_err(|e| e.to_string())
}

/// Remove a declared route (kills its live flow, deletes it from the
/// daemon config). `Ok(false)` when the id was unknown.
#[tauri::command]
pub async fn cmd_route_remove(id: String) -> Result<bool, String> {
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    client.route_remove(&id).await.map_err(|e| e.to_string())
}

/// Enable/disable a declared route (enabling clears a terminal `failed`).
#[tauri::command]
pub async fn cmd_route_set_enabled(id: String, enabled: bool) -> Result<bool, String> {
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    client
        .route_set_enabled(&id, enabled)
        .await
        .map_err(|e| e.to_string())
}

/// The shared connect-error mapping for the mutating route commands
/// (mirrors [`cmd_ping`]'s wording so the two surfaces read the same).
/// #4020 — its callers connect through [`connect_service`], so a stopped
/// service is `NotFound` here on a Linux system install and a Mac too.
pub(crate) fn daemon_unreachable(e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        "device service not running".to_string()
    } else {
        format!("connecting to the device service: {e}")
    }
}

// ─── FR-85 — screen recording (the Recordings view) ────────────────

/// What the Recordings view renders: the recorder's state, the folder with
/// its recordings, and the configured `record_dir`, read on ONE LocalAPI
/// connection (the FR-84 D1 lesson), or `available: false` with a reason
/// the page shows verbatim. Never rejects.
#[derive(Debug, Serialize)]
pub struct RecordingsView {
    pub available: bool,
    pub reason: Option<String>,
    /// The device service answers, but has no recorder: it predates the
    /// recording verbs or was built without them. The view says so instead
    /// of painting an empty list.
    pub unsupported: bool,
    pub state: Option<localapi::RecordingState>,
    pub listing: Option<localapi::RecordingsListing>,
    /// `record_dir` as configured; `None` = the default folder.
    pub record_dir: Option<String>,
    /// FR-85 P3b — the owner's remote-recording gates, `None` against a
    /// service that predates them (the view then offers no toggle).
    pub remote: Option<RemoteRecordingGates>,
}

/// FR-85 P3b — `record_remote_enabled` / `record_remote_audio`, as the
/// service reports them.
#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
pub struct RemoteRecordingGates {
    pub enabled: bool,
    pub audio: bool,
}

/// The remote gates out of a config listing; `None` unless the service
/// knows the enabling key.
fn remote_gates(entries: &[localapi::ConfigEntry]) -> Option<RemoteRecordingGates> {
    let flag = |key: &str| {
        entries
            .iter()
            .find(|e| e.key == key)
            .map(|e| e.value.as_deref() == Some("true"))
    };
    Some(RemoteRecordingGates {
        enabled: flag("record_remote_enabled")?,
        audio: flag("record_remote_audio").unwrap_or(false),
    })
}

impl RecordingsView {
    fn unavailable(reason: String) -> Self {
        Self {
            available: false,
            reason: Some(reason),
            unsupported: false,
            state: None,
            listing: None,
            record_dir: None,
            remote: None,
        }
    }

    fn unsupported() -> Self {
        Self {
            available: true,
            reason: None,
            unsupported: true,
            state: None,
            listing: None,
            record_dir: None,
            remote: None,
        }
    }
}

/// A service without a recorder: one that has never heard of the verb, or
/// one built without it (the trait default and the daemon both say "not
/// available").
fn recording_unsupported(message: &str) -> bool {
    message.contains("unknown variant") || message.contains("not available")
}

/// The daemon's words, minus the transport prefix; an old service's
/// "unknown variant" becomes a sentence a person can act on.
pub(crate) fn explain_recording_error(message: &str) -> String {
    if message.contains("unknown variant") {
        return "The device service predates screen recording — update it, then try again."
            .to_string();
    }
    message
        .strip_prefix("localapi error: ")
        .unwrap_or(message)
        .to_string()
}

#[tauri::command]
pub async fn cmd_recordings_view() -> RecordingsView {
    const SURFACE: &str = "recordings";
    let mut client = match connect_service().await {
        Ok(c) => c,
        Err(e) => {
            return RecordingsView::unavailable(refresh_failed(
                SURFACE,
                describe_io("connect", &e),
            ));
        }
    };
    let state = match client.record_status().await {
        Ok(s) => s,
        Err(e) if recording_unsupported(&e.to_string()) => {
            refresh_ok(SURFACE);
            return RecordingsView::unsupported();
        }
        Err(e) => {
            return RecordingsView::unavailable(refresh_failed(
                SURFACE,
                describe_io("record_status", &e),
            ));
        }
    };
    let listing = match client.recordings_list().await {
        Ok(l) => l,
        Err(e) if recording_unsupported(&e.to_string()) => {
            refresh_ok(SURFACE);
            return RecordingsView::unsupported();
        }
        Err(e) => {
            return RecordingsView::unavailable(refresh_failed(
                SURFACE,
                describe_io("recordings_list", &e),
            ));
        }
    };
    // The folder row shows whether a folder was CHOSEN; the listing says
    // which one is in use (and why, when it is not the chosen one).
    let entries = client.config_entries().await.unwrap_or_default();
    let record_dir = entries
        .iter()
        .find(|e| e.key == "record_dir")
        .and_then(|e| e.value.clone())
        .filter(|v| !v.is_empty());
    refresh_ok(SURFACE);
    RecordingsView {
        available: true,
        reason: None,
        unsupported: false,
        state: Some(state),
        listing: Some(listing),
        record_dir,
        remote: remote_gates(&entries),
    }
}

/// Keys whose change the daemon must accept itself: a refusal it ANSWERED
/// is final, never retried as a direct file write (`cmd_config_set`).
///
/// FR-84 D4 — `files_dir` too, matched EXACTLY: the daemon checks it against
/// what this app cannot see (the identity it writes as — SYSTEM on a machine
/// install — the console user, its own disk), while the direct-file path can
/// check only the shape. Falling back after a refusal would save, wherever
/// the user can write the config, exactly the value the daemon refused and
/// hide why; and a daemon too old to know the key would ignore the file and
/// be reported "in effect now".
///
/// FR-52 — and every `external_*` key, by prefix like `record_`: who may open
/// this device to people OUTSIDE its organization is the console person's
/// call, which only the daemon can check (the pipe admits RDP guests too).
/// Writing the file after it refused would open gate 3 — or set how strangers
/// are let in — against the daemon's word.
fn is_daemon_owned_key(key: &str) -> bool {
    key.starts_with("record_") || key == "files_dir" || key.starts_with("external_")
}

/// The words for a daemon-owned key's refusal.
fn explain_daemon_owned_error(key: &str, message: &str) -> String {
    if key == "files_dir" {
        explain_files_dir_error(message)
    } else if key.starts_with("external_") {
        // The daemon's refusal already says who may change it.
        message.to_string()
    } else {
        explain_recording_error(message)
    }
}

/// Start recording this device's screen. Resolves once the recorder is
/// encoding, with the file and encoder named; rejects with the daemon's
/// reason otherwise (not the console user, a SYSTEM/root service, no
/// encoder, no disk).
///
/// FR-85 P1c — `system_audio` / `microphone` (JS `systemAudio` /
/// `microphone`) are OFF unless the page passes `true`.
#[tauri::command]
pub async fn cmd_record_start(
    fps: Option<u32>,
    encoder: Option<String>,
    system_audio: Option<bool>,
    microphone: Option<bool>,
) -> Result<localapi::RecordingState, String> {
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    client
        .record_start(localapi::RecordStartOpts {
            fps,
            encoder,
            system_audio: system_audio.unwrap_or(false),
            microphone: microphone.unwrap_or(false),
            ..Default::default()
        })
        .await
        .map_err(|e| explain_recording_error(&e.to_string()))
}

/// Stop the recording. Resolves once the file is final.
#[tauri::command]
pub async fn cmd_record_stop() -> Result<localapi::RecordingState, String> {
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    client
        .record_stop()
        .await
        .map_err(|e| explain_recording_error(&e.to_string()))
}

/// Delete a recording (and its sidecar) by file name.
#[tauri::command]
pub async fn cmd_recording_delete(name: String) -> Result<(), String> {
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    client
        .recording_delete(&name)
        .await
        .map_err(|e| explain_recording_error(&e.to_string()))
}

/// A recording's file name from the page: a bare `*.mp4` name, nothing
/// that could leave the folder. The daemon checks the same rule before a
/// delete; opening a file is the companion's own act, so it checks here.
pub(crate) fn check_recording_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.contains(['/', '\\', ':'])
        || name.contains("..")
        || !name.to_ascii_lowercase().ends_with(".mp4")
    {
        return Err(format!("{name:?} is not a recording's file name"));
    }
    Ok(())
}

/// Open the recordings folder (`name` = None), play a recording in the OS's
/// default player, or (`reveal`) show it selected in the file manager. The
/// path is always the DAEMON's folder joined with a checked bare name —
/// never a path the page supplies.
#[tauri::command]
pub async fn cmd_recording_open(name: Option<String>, reveal: bool) -> Result<(), String> {
    if let Some(n) = &name {
        check_recording_name(n)?;
    }
    let mut client = connect_service().await.map_err(daemon_unreachable)?;
    let listing = client
        .recordings_list()
        .await
        .map_err(|e| explain_recording_error(&e.to_string()))?;
    let dir = PathBuf::from(listing.dir);
    tokio::task::spawn_blocking(move || {
        let Some(name) = name else {
            return open_path_in_explorer(&dir);
        };
        let path = dir.join(name);
        let meta =
            std::fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!("{} is not a recording file", path.display()));
        }
        if reveal {
            reveal_in_file_manager(&path)
        } else {
            open_path_in_explorer(&path)
        }
    })
    .await
    .map_err(|e| format!("task join: {e}"))?
}

/// Show `path` selected in the OS file manager (Linux has no portable
/// "select": its folder opens instead).
fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // Recording names contain spaces, and explorer parses `/select,`
        // itself: the path must be quoted INSIDE the argument, which the
        // standard quoting (the whole argument in quotes) breaks.
        Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map_err(|e| format!("explorer.exe: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map_err(|e| format!("open -R: {e}"))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let dir = path.parent().unwrap_or(path);
        open_path_in_explorer(dir)
    }
}

/// The native folder picker for `record_dir`. Resolves to the chosen folder,
/// or `None` when the person cancelled; the page then saves it through
/// `cmd_config_set`, where the daemon validates it.
#[tauri::command]
pub async fn cmd_pick_record_dir(
    app: tauri::AppHandle,
    current: Option<String>,
) -> Result<Option<String>, String> {
    use tauri::Manager as _;
    use tauri_plugin_dialog::DialogExt as _;
    tokio::task::spawn_blocking(move || {
        let mut dialog = app
            .dialog()
            .file()
            .set_title("Where Roomler saves screen recordings");
        if let Some(dir) = current.as_deref().filter(|d| Path::new(d).is_dir()) {
            dialog = dialog.set_directory(dir);
        }
        if let Some(window) = app.get_webview_window("main") {
            dialog = dialog.set_parent(&window);
        }
        Ok(dialog
            .blocking_pick_folder()
            .and_then(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().into_owned()))
    })
    .await
    .map_err(|e| format!("task join: {e}"))?
}

// ─── the Devices page (FR-84 D5c) ──────────────────────────────────

/// What a rejected [`cmd_devices`] / [`cmd_mesh`] carries: a JSON string
/// `{code, message, status?}`, so the page picks its fallback by CAUSE — an
/// old service or an old server falls back to the peers table with an
/// "update" note; anything else keeps the last good page and says why —
/// instead of sniffing prose.
#[derive(Debug, Serialize)]
struct DirectoryFailure<'a> {
    code: &'a str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<u16>,
}

/// Shape a [`localapi::DirectoryError`] for the page, and record it in the
/// refresh ledger so a failing list is in the desktop log (rate-limited).
fn directory_failure(surface: &'static str, stage: &str, e: localapi::DirectoryError) -> String {
    let message = match &e {
        localapi::DirectoryError::Upstream { message, .. } => message.clone(),
        localapi::DirectoryError::UnsupportedDaemon { .. } => {
            "The device service on this machine predates the device list — update it to see \
             every device your network lets this one see."
                .to_string()
        }
        localapi::DirectoryError::Io(io) => describe_io(stage, io),
    };
    let failure = DirectoryFailure {
        code: e.code(),
        message,
        status: e.status(),
    };
    refresh_failed(surface, format!("{}: {}", failure.code, failure.message));
    serde_json::to_string(&failure).unwrap_or_else(|_| {
        r#"{"code":"daemon_error","message":"unencodable failure"}"#.to_string()
    })
}

/// FR-84 D5c — one page of the devices THIS device's private network lets
/// it see, itself included, as the org's server lists them (asked by the
/// daemon with the org's agent token — the companion never holds one).
/// Search, sort and paging run on the server. `org` = an enrollment label;
/// absent = the primary.
///
/// Rejects with a [`DirectoryFailure`] JSON string. An old daemon's "unknown
/// variant" arrives as `unsupported_daemon`, a server without the route as
/// `unsupported_server`.
#[tauri::command]
pub async fn cmd_devices(
    org: Option<String>,
    page: Option<u64>,
    per_page: Option<u64>,
    q: Option<String>,
    sort: Option<String>,
    dir: Option<String>,
) -> Result<localapi::DevicesPage, String> {
    const SURFACE: &str = "devices";
    let mut client = connect_service()
        .await
        .map_err(|e| directory_failure(SURFACE, "connect", e.into()))?;
    let query = localapi::DevicesQuery {
        page: page.unwrap_or(0),
        per_page: per_page.unwrap_or(0),
        q,
        sort,
        dir,
    };
    match client.devices(org.as_deref().unwrap_or(""), &query).await {
        Ok(p) => {
            refresh_ok(SURFACE);
            Ok(p)
        }
        Err(e) => Err(directory_failure(SURFACE, "devices", e)),
    }
}

/// FR-84 D5c — the mesh graph for the same set. `enabled: false` in the
/// answer is the server's statistics being off (data, not a failure).
#[tauri::command]
pub async fn cmd_mesh(org: Option<String>) -> Result<localapi::MeshView, String> {
    const SURFACE: &str = "mesh";
    let mut client = connect_service()
        .await
        .map_err(|e| directory_failure(SURFACE, "connect", e.into()))?;
    match client.mesh(org.as_deref().unwrap_or("")).await {
        Ok(v) => {
            refresh_ok(SURFACE);
            Ok(v)
        }
        Err(e) => Err(directory_failure(SURFACE, "mesh", e)),
    }
}

// ─── refresh failures: said once, on the page and in the log ───────

/// One line naming WHAT failed (`stage`) and HOW — the io error kind and,
/// when the OS supplied one, its raw code (`231` = `ERROR_PIPE_BUSY`, the one
/// FR-84 chased). `NotFound` on connect is the daemon not running, said
/// plainly.
fn describe_io(stage: &str, e: &std::io::Error) -> String {
    if stage == "connect" && e.kind() == std::io::ErrorKind::NotFound {
        return "device service not running (no LocalAPI endpoint)".to_string();
    }
    let text = e.to_string();
    match e.raw_os_error() {
        Some(code) => {
            // std's Display already ends an OS error with "(os error N)";
            // keep the code once, after the kind.
            let suffix = format!(" (os error {code})");
            let text = text.strip_suffix(suffix.as_str()).unwrap_or(&text);
            format!("{stage}: {text} [{:?}, os error {code}]", e.kind())
        }
        None => format!("{stage}: {text} [{:?}]", e.kind()),
    }
}

/// How the refresh-failure ledger wants a failure reported.
#[derive(Debug, PartialEq, Eq)]
enum FailureLog {
    /// Write a warn line: the first failure of a streak, a changed reason,
    /// or the periodic summary (`suppressed` = lines withheld since the
    /// last one).
    Warn { failures: u32, suppressed: u32 },
    /// Same reason, inside the quiet window — count it, write nothing.
    Quiet,
}

struct FailureStreak {
    failures: u32,
    last_reason: String,
    last_logged: Instant,
    suppressed: u32,
}

/// FR-84 D1 — the ledger behind the desktop log's refresh lines: one warn
/// when a surface starts failing, another at once when the reason changes,
/// a summary at most every [`Self::QUIET`] while it keeps failing, and one
/// info line with the count when it recovers. Pure (takes `now`), so the
/// policy is testable; the statics below wrap it.
///
/// Without it every swallowed error was invisible — the page blanked and
/// nothing anywhere said why — and without the rate limit a 2 s poller
/// failing for a day would write 43 000 identical lines.
#[derive(Default)]
struct RefreshLedger {
    streaks: HashMap<&'static str, FailureStreak>,
}

impl RefreshLedger {
    /// Minimum gap between two lines for the same unchanged reason.
    const QUIET: Duration = Duration::from_secs(30);

    fn failed(&mut self, surface: &'static str, reason: &str, now: Instant) -> FailureLog {
        match self.streaks.get_mut(surface) {
            None => {
                self.streaks.insert(
                    surface,
                    FailureStreak {
                        failures: 1,
                        last_reason: reason.to_string(),
                        last_logged: now,
                        suppressed: 0,
                    },
                );
                FailureLog::Warn {
                    failures: 1,
                    suppressed: 0,
                }
            }
            Some(s) => {
                s.failures += 1;
                let changed = s.last_reason != reason;
                if changed || now.duration_since(s.last_logged) >= Self::QUIET {
                    let suppressed = s.suppressed;
                    s.suppressed = 0;
                    s.last_logged = now;
                    s.last_reason = reason.to_string();
                    FailureLog::Warn {
                        failures: s.failures,
                        suppressed,
                    }
                } else {
                    s.suppressed += 1;
                    FailureLog::Quiet
                }
            }
        }
    }

    /// A success ends the streak; returns how many failures it had, if any.
    fn recovered(&mut self, surface: &'static str) -> Option<u32> {
        self.streaks.remove(surface).map(|s| s.failures)
    }
}

static REFRESH_LEDGER: LazyLock<Mutex<RefreshLedger>> =
    LazyLock::new(|| Mutex::new(RefreshLedger::default()));

/// Record a failed refresh of `surface` and log it per the ledger's policy.
/// Returns `reason` so a caller can hand it straight to the page.
fn refresh_failed(surface: &'static str, reason: String) -> String {
    let action = REFRESH_LEDGER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .failed(surface, &reason, Instant::now());
    if let FailureLog::Warn {
        failures,
        suppressed,
    } = action
    {
        tracing::warn!(surface, failures, suppressed, %reason, "refresh failed");
    }
    reason
}

/// Record a successful refresh of `surface`; logs the recovery once if it
/// ends a failure streak.
fn refresh_ok(surface: &'static str) {
    let ended = REFRESH_LEDGER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .recovered(surface);
    if let Some(failures) = ended {
        tracing::info!(surface, failures, "refresh recovered");
    }
}

// ─── helpers ───────────────────────────────────────────────────────

/// Load the agent config the daemon actually reads ([`active_config`]).
/// Returns `None` on "no config yet" (operator
/// hasn't enrolled), which is the natural pre-enrollment state. Errors
/// during parse are also collapsed to `None` — the status view shows
/// "not enrolled" and the operator re-onboards. Pre-overhaul this read
/// ONLY the per-user path, so an SCM-service install (machine-global
/// config, no per-user copy) showed "Not enrolled" while the service ran
/// enrolled.
fn load_optional_config(is_scm: bool) -> Option<AgentConfig> {
    active_config(is_scm).ok()?.load().ok().flatten()
}

/// #3996 — the config at `path`, for a caller to whom no file there is a
/// normal state. The companion never runs on a config (the device service
/// does), so that is every read it makes. A one-row Mac's person has none in
/// the install's first seconds, until the screen worker writes one with no
/// enrollment in it at its first start: the root daemon holds the enrollment
/// (FR-43). A host that is not enrolled yet has none, and the person at a
/// Windows background-service install cannot see the machine-wide one.
///
/// No file is `Ok(None)`, with nothing logged. A file that is there goes
/// through [`config::load`], so a broken one still logs its ERROR and is
/// recovered from its `.prev`; [`config::read_if_present`] would hide it
/// (FR-66). Until #3996 most of these reads went straight to `config::load`,
/// and a start with no device service answering logged "the host must be
/// re-enrolled" about a healthy one-row Mac.
fn load_if_there(path: &PathBuf) -> Result<Option<AgentConfig>, String> {
    if !path.exists() {
        return Ok(None);
    }
    config::load(path)
        .map(Some)
        .map_err(|e| format!("Loading config: {e}"))
}

/// A `Command` that never flashes a console window on Windows. The tray is a GUI
/// app (`windows_subsystem = "windows"`), so a plain `std::process::Command`
/// spawning the console-mode `roomlerd` pops a console each time — and
/// `cmd_status` polls the service state every 10 s, so without this the tray
/// flashes a terminal every 10 s. No-op on non-Windows.
pub(crate) fn no_window_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// Probe service state via the agent's own `service status` CLI.
/// Returns (kind, running). `kind` is "scheduledTask" on perUser and
/// "scmService" on perMachine; "systemDaemon" for a Linux or macOS root
/// daemon (#2871). "none" when nothing is registered.
fn probe_service_state() -> (String, bool) {
    let Ok(exe) = agent_exe_path() else {
        return ("none".to_string(), false);
    };
    let stdout_of = |args: &[&str]| {
        no_window_command(&exe)
            .args(args)
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
    };
    // The SCM service first: when one is registered it is this machine's
    // daemon, whatever else a cross-flavour history left behind.
    let scm = stdout_of(&["service", "status", "--as-service"]);
    if matches!(
        scm.as_deref().and_then(scm_answer),
        Some(ScmAnswer::Running)
    ) {
        return ("scmService".to_string(), true);
    }
    let task = stdout_of(&["service", "status"]);
    classify_service_state(task.as_deref(), scm.as_deref())
}

/// What `roomlerd service status --as-service` answered: its
/// `Roomler: <InstalledStatus:?>` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScmAnswer {
    Running,
    /// Registered but not running (stopped, start/stop pending, other).
    Registered,
    NotInstalled,
}

/// #1681 — a probe is read from its ANSWER line only. `roomlerd` writes its
/// tracing INFO lines to STDOUT for these subcommands, and one of them —
/// logged on every start while this companion runs, i.e. on every probe —
/// says "migration skipped: desktop companion is running". The substring
/// match this replaced read that as the service state, so every Windows
/// host looked like a running per-user task: a SystemContext install (its
/// config under %PROGRAMDATA%) read the per-user config and showed "Not
/// enrolled", and the Welcome offered a perMachine host userspace mode.
fn answer_line(stdout: &str, prefix: &str) -> Option<String> {
    stdout.lines().rev().find_map(|line| {
        let lower = line.trim().to_ascii_lowercase();
        lower
            .strip_prefix(prefix)
            .map(|rest| rest.trim().to_string())
    })
}

fn scm_answer(stdout: &str) -> Option<ScmAnswer> {
    // `println!("{}: {:?}", NEW_SERVICE_NAME, status)` — "Roomler: Running".
    let state = answer_line(stdout, "roomler:")?;
    Some(match state.as_str() {
        "running" => ScmAnswer::Running,
        "notinstalled" => ScmAnswer::NotInstalled,
        _ => ScmAnswer::Registered,
    })
}

/// #2871 — what `roomlerd service status --as-service` answered on Linux or
/// macOS: the root daemon's own line, `roomlerd.service: <active>, <enabled>`
/// or `com.roomler.daemon: <state>, <enabled>` (`service::system::status_line`
/// in roomlerd). ⚠️ Never a `Roomler:` line — that is Windows' SCM service,
/// and the daemon pins the distinction with a test of its own.
///
/// Until this was read, a Mac whose per-user LaunchAgent the FR-43 supervisor
/// had booted out (P2d) showed **"Service: not installed"** on the Overview
/// while its root daemon ran and served the mesh (measured on 0.4.169), and
/// every Linux system install read the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemAnswer {
    Running,
    /// Registered but not running: `not loaded, enabled` after a
    /// `service stop --as-service` on a Mac, `inactive, enabled` on Linux.
    Registered,
    /// Neither loaded nor enabled: no root daemon here.
    NotInstalled,
}

fn system_answer(stdout: &str) -> Option<SystemAnswer> {
    let rest = answer_line(stdout, "com.roomler.daemon:")
        .or_else(|| answer_line(stdout, "roomlerd.service:"))?;
    let (state, enabled) = match rest.split_once(',') {
        Some((s, e)) => (s.trim(), e.trim()),
        None => (rest.trim(), ""),
    };
    Some(match state {
        // launchd's `state = running`; systemd's `is-active` = active.
        "running" | "active" => SystemAnswer::Running,
        // Not even registered — the only answer a Mac with the LaunchAgent
        // alone (the pre-FR-43 layout) ever gives for the root daemon.
        "not loaded" | "not-found" if enabled != "enabled" => SystemAnswer::NotInstalled,
        _ => SystemAnswer::Registered,
    })
}

/// `service status` prints `Auto-start: installed | not installed | unknown`
/// (`AutostartStatus`'s Display) — it never says "running". Whether the
/// task's daemon runs is not in its answer, so it is not claimed.
fn classify_service_state(task: Option<&str>, scm: Option<&str>) -> (String, bool) {
    // One `--as-service` answer, read for both shapes: `Roomler:` is Windows'
    // SCM service, the unit line is a Unix root daemon (#2871). A host prints
    // one or the other, never both.
    let system = scm.and_then(system_answer);
    let scm = scm.and_then(scm_answer);
    let task_installed =
        task.and_then(|t| answer_line(t, "auto-start:")).as_deref() == Some("installed");
    let (kind, running) = match (scm, system, task_installed) {
        // A running machine-wide service IS this machine's daemon.
        (Some(ScmAnswer::Running), _, _) => ("scmService", true),
        // #2871 — and so is a running root daemon: on a supervised Mac it also
        // owns the GUI worker the companion talks to, and the LaunchAgent that
        // the per-user probe looks for is gone by design (FR-43 P2d).
        (_, Some(SystemAnswer::Running), _) => ("systemDaemon", true),
        // Otherwise a registered per-user task is (a stopped SCM service
        // beside it is a cross-flavour leftover).
        (_, _, true) => ("scheduledTask", false),
        (Some(ScmAnswer::Registered), _, false) => ("scmService", false),
        (_, Some(SystemAnswer::Registered), false) => ("systemDaemon", false),
        _ => ("none", false),
    };
    (kind.to_string(), running)
}

// RETIRED-NAME-ANCHOR(4): the fallback targets a binary the field still has; dropping
// it strands them.
/// Resolve the agent daemon's executable path. For a packaged install, the
/// tray and daemon ship in the same dir (per the MSI layout). For dev
/// builds, fall back to PATH lookup.
///
/// P3d Slice B renamed the daemon OUTPUT binary `roomlerd` -> `roomlerd`.
/// Resolution prefers a sibling `roomlerd[.exe]` (so a fresh tray spawns the
/// new daemon), then falls back to the legacy `roomler-agent[.exe]` (which the
/// MSI still ships as the inert `AgentExeAlias`, so a mixed / in-flight install
/// still resolves), then finally the bare new name relying on PATH.
// RETIRED-NAME-ANCHOR(5): the legacy pair is the fallback that lets a mixed or
// in-flight install still resolve a daemon. See docs/fr/FR-21.
pub(crate) fn agent_exe_path() -> Result<PathBuf, String> {
    let (new_name, old_name) = if cfg!(windows) {
        ("roomlerd.exe", "roomler-agent.exe")
    } else {
        ("roomlerd", "roomler-agent")
    };
    let mut tried: Vec<PathBuf> = Vec::new();

    // Prefer same dir as the tray (the Windows / MSI layout): new name first,
    // then the legacy alias so a mixed install still resolves.
    if let Ok(tray_exe) = std::env::current_exe()
        && let Some(dir) = tray_exe.parent()
    {
        for name in [new_name, old_name] {
            let candidate = dir.join(name);
            if candidate.exists() {
                return Ok(candidate);
            }
            tried.push(candidate);
        }
    }

    // FR-27 — the INSTALLED locations, which on macOS and Linux are nowhere
    // near this app.
    //
    // The sibling probe above is a Windows assumption. The macOS .pkg puts the
    // companion in `/Applications/Roomler.app/Contents/MacOS/` and the daemon
    // in `/Library/Roomler/…` with a `/usr/local/bin/roomlerd` symlink, so the
    // probe always missed — and the PATH fallback missed too, because a
    // LaunchAgent inherits launchd's minimal PATH (`/usr/bin:/bin:/usr/sbin:
    // /sbin`), which does NOT include `/usr/local/bin`. That is the whole of
    // the reported `Spawning self-update: No such file or directory (os error
    // 2)`, and with it went service status, apply-update, service
    // install/uninstall and the log-dir probe — i.e. most of the app on macOS.
    for candidate in installed_daemon_candidates() {
        if candidate.exists() {
            return Ok(candidate);
        }
        tried.push(candidate);
    }

    // Last resort: the bare name on PATH (dev runs; a distro install that put
    // roomlerd somewhere we don't know about). Only reachable when nothing
    // above existed, so name what we looked at — a bare "not found" from the
    // spawn is what made this take so long to see.
    let bare = PathBuf::from(new_name);
    tracing::warn!(
        tried = ?tried,
        "no installed roomlerd found at any known path — falling back to {new_name} on PATH"
    );
    Ok(bare)
}

/// Where a packaged daemon lives on each platform. Ordered most- to
/// least-specific; every entry is a real path from `release-agent.yml` or the
/// .deb layout, not a guess.
fn installed_daemon_candidates() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        vec![
            // The pkg's symlink into the bundle. Preferred: every launchd
            // plist and TCC grant keys on the bundle path it points at.
            PathBuf::from("/usr/local/bin/roomlerd"),
            // The bundle itself, if the symlink is missing. Every launchd plist
            // and TCC grant keys on this path, so it moves only with a rename that
            // moves the plists too (FR-46 P5b).
            PathBuf::from("/Library/Roomler/roomlerd.app/Contents/MacOS/roomlerd"),
        ]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // The .deb installs to /usr/bin; a tarball install lands in
        // /usr/local/bin.
        vec![
            PathBuf::from("/usr/bin/roomlerd"),
            PathBuf::from("/usr/local/bin/roomlerd"),
        ]
    }
    #[cfg(windows)]
    {
        // Windows genuinely ships them side by side, so the sibling probe
        // above is the whole answer; PATH remains the dev fallback.
        Vec::new()
    }
}

fn open_path_in_explorer(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg(path)
            .spawn()
            .map_err(|e| format!("explorer.exe: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("open: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| format!("xdg-open: {e}"))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    {
        Err(format!(
            "Don't know how to open {} on this platform",
            path.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `status` answer shaped like the one the SystemContext daemon gave the
    /// signed-in user over the LocalAPI in the field (#1701).
    fn daemon_status(node_id: &str, tenant: Option<&str>) -> NodeStatus {
        let tenant_json = tenant
            .map(|t| format!(r#","tenant_id":"{t}""#))
            .unwrap_or_default();
        serde_json::from_str(&format!(
            r#"{{"node_id":"{node_id}","name":"vmtest-w-ins-sys-104457","version":"0.4.104",
                "mode":"service","connected":true{tenant_json},
                "orgs":[{{"label":"primary","server_url":"https://roomler.ai","agent_id":"{node_id}",
                          "primary":true,"enabled":true,"connected":true}}]}}"#
        ))
        .expect("a NodeStatus the daemon could send")
    }

    /// #3164 — the card shows the AGENT's grants, as its status reports them.
    /// No answer (an agent that predates the field, none running, a root half
    /// with no GUI session) shows no card: this app's own TCC state is not the
    /// agent's, and reading it asked for both grants after the person had
    /// given them to `roomlerd`.
    #[test]
    fn the_permission_card_reads_the_agents_own_grants() {
        let st: NodeStatus = serde_json::from_str(
            r#"{"node_id":"n","name":"mac","version":"0.4.189","mode":"service","connected":true,
                "macos_grants":{"screen_recording":false,"accessibility":true}}"#,
        )
        .unwrap();
        let p = permission_state(st.macos_grants);
        assert!(p.applicable);
        assert!(
            !p.screen_recording,
            "not yet in force: the agent restarts first"
        );
        assert!(p.accessibility, "live, no restart");
        let older = daemon_status("n", Some("t"));
        assert!(!permission_state(older.macos_grants).applicable);
        assert!(!permission_state(None).applicable);
    }

    /// #3164 — the card's Restart sits beside the Screen Recording row and
    /// goes through the app's one restart flow (`restartDaemon`, LocalAPI
    /// `RestartDaemon`), and its words name the entry the pane shows. Master
    /// said "restart the agent for it to take effect" with no control at all.
    #[test]
    fn the_permission_card_restarts_the_agent_and_names_roomlerd() {
        let html = include_str!("front/index.html");
        let js = include_str!("front/overview.js");
        assert!(
            html.contains(r#"id="ov-btn-perm-restart""#),
            "no restart control"
        );
        assert!(html.contains(r#"id="ov-perm-restart""#));
        assert!(html.contains("turn on <strong>roomlerd</strong>"));
        assert!(html.contains("Quit &amp; Reopen"));
        assert!(!html.contains("restart the agent for it to take effect"));
        assert!(
            js.contains("$('ov-btn-perm-restart')"),
            "the control is not wired"
        );
        assert!(
            js.contains("R.restartDaemon("),
            "not the app's restart flow"
        );
        assert!(js.contains("restartRow.hidden = p.screen_recording"));
    }

    fn report(enrolled: bool) -> StatusReport {
        StatusReport {
            enrolled,
            enrollment_unknown: false,
            agent_id: enrolled.then(|| "from-file".to_string()),
            tenant_id: enrolled.then(|| "tenant-from-file".to_string()),
            server_url: enrolled.then(|| "https://file.example".to_string()),
            device_name: enrolled.then(|| "file-name".to_string()),
            agent_version: "0.4.104".to_string(),
            config_schema_version: None,
            service_running: true,
            service_kind: "scmService".to_string(),
            attention: None,
            attention_message: None,
            attention_reason: None,
            log_dir: String::new(),
            config_dir: String::new(),
            config_split: false,
        }
    }

    // #1701 — a SystemContext install keeps its config where only SYSTEM +
    // Administrators may read it (W4(c)), so the companion — the signed-in
    // user — cannot load it. The daemon, asked over the LocalAPI, says it is
    // enrolled; the companion must believe it, not print "Not enrolled yet".
    #[test]
    fn an_unreadable_config_is_answered_by_the_daemon() {
        let mut r = report(false);
        let id = daemon_identity(&daemon_status(
            "6ab7a24f352abff7547c5062",
            Some("6a975e17971e2d55ddcdedb2"),
        ));
        assert!(id.is_some(), "an enrolled daemon names its node and tenant");
        apply_daemon_identity(&mut r, id.unwrap());
        assert!(r.enrolled);
        assert_eq!(r.agent_id.as_deref(), Some("6ab7a24f352abff7547c5062"));
        assert_eq!(r.tenant_id.as_deref(), Some("6a975e17971e2d55ddcdedb2"));
        assert_eq!(r.server_url.as_deref(), Some("https://roomler.ai"));
        assert_eq!(r.device_name.as_deref(), Some("vmtest-w-ins-sys-104457"));
    }

    #[test]
    fn a_daemon_without_a_node_or_tenant_is_not_an_enrollment() {
        assert!(daemon_identity(&daemon_status("", Some("t"))).is_none());
        assert!(daemon_identity(&daemon_status("6ab7", None)).is_none());
    }

    #[test]
    fn a_readable_config_stays_the_answer() {
        // The file is the first source — the only one while the daemon is
        // down — and a daemon answer never overwrites it.
        let mut r = report(true);
        apply_daemon_identity(
            &mut r,
            daemon_identity(&daemon_status("6ab7", Some("t"))).unwrap(),
        );
        assert_eq!(r.agent_id.as_deref(), Some("from-file"));
        assert_eq!(r.server_url.as_deref(), Some("https://file.example"));
    }

    /// #3996 — a start while no device service answers, on a host whose
    /// person holds no config (a one-row Mac, or one not enrolled yet), logs
    /// no ERROR and no "must be re-enrolled". The Welcome reads the
    /// configuration listing as it opens, and with no service answering the
    /// listing falls back to the file. Open Roomler falls back to the daemon,
    /// which a missing file no longer keeps it from asking. On 0.4.224 each
    /// start of a one-row Mac's script install logged the ERROR.
    #[test]
    fn a_start_with_no_config_and_no_service_logs_no_error() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let own = ActiveConfig::persons(dir.path().join("config.toml"));
        let (log, guard) = capture();
        let listing = entries_from_file(&own).map(|l| l.entries.len());
        let no_service = server_origin_from(&own, || None);
        let one_row = server_origin_from(&own, || {
            Some(daemon_status(
                "6ab7a24f352abff7547c5062",
                Some("6a975e17971e2d55ddcdedb2"),
            ))
        });
        drop(guard);
        let shown = listing.expect_err("no file and no service: nothing to list");
        assert!(
            shown.starts_with("There is no configuration file at"),
            "{shown}"
        );
        assert_eq!(
            no_service,
            Err("This device isn't enrolled yet — no server to open.".to_string())
        );
        assert_eq!(
            one_row.as_deref(),
            Ok("https://roomler.ai"),
            "a one-row Mac's server is its root daemon's"
        );
        let text = log.text();
        assert!(
            !text.contains("ERROR") && !text.contains("re-enrolled"),
            "{text}"
        );
    }

    /// #3996 — a config that IS there and is broken still logs its ERROR:
    /// that line is what a really broken config writes, and a missing file
    /// must not be read the same way, nor hide it.
    #[test]
    fn a_broken_config_still_logs_its_error() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("config.toml");
        // All NUL, as an unclean shutdown once left one (`config::load`).
        std::fs::write(&path, [0u8; 64]).expect("the broken file");
        let (log, guard) = capture();
        let listing = entries_from_file(&ActiveConfig::persons(path)).map(|l| l.entries.len());
        drop(guard);
        let shown = listing.expect_err("a broken file lists nothing");
        assert!(shown.starts_with("Loading config: "), "{shown}");
        let text = log.text();
        assert!(
            text.contains("ERROR") && text.contains("the host must be re-enrolled"),
            "{text}"
        );
    }

    // #1681 — stdout as `roomlerd service status [--as-service]` really prints
    // it: tracing INFO lines (ANSI and all) on STDOUT, the answer last. The
    // noise line is the one every probe carries while this companion runs.
    const NOISE: &str = "\u{1b}[2m2026-09-26T08:23:47.814093Z\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m \
        appdirs legacy-tree migration \u{1b}[3mnote\u{1b}[0m\u{1b}[2m=\u{1b}[0mmigration skipped: \
        desktop companion is running (will retry next start)\n\
        \u{1b}[2m2026-09-26T08:23:47.814973Z\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m config: resolved load path\n";

    fn out(answer: &str) -> String {
        format!("{NOISE}{answer}\n")
    }

    #[test]
    fn a_running_machine_wide_service_is_not_read_as_a_per_user_task() {
        // The SystemContext / attended perMachine host the vmtest probe caught:
        // no task, the SCM service running, the noise in BOTH outputs.
        let got = classify_service_state(
            Some(&out("Auto-start: not installed")),
            Some(&out("Roomler: Running")),
        );
        assert_eq!(got, ("scmService".to_string(), true));
    }

    #[test]
    fn a_per_user_task_is_read_from_its_answer_line() {
        let got = classify_service_state(
            Some(&out("Auto-start: installed")),
            Some(&out("Roomler: NotInstalled")),
        );
        assert_eq!(got, ("scheduledTask".to_string(), false));
        // `--as-service` failing outright (no answer line at all) is the same.
        let got = classify_service_state(Some(&out("Auto-start: installed")), Some(NOISE));
        assert_eq!(got, ("scheduledTask".to_string(), false));
    }

    /// FR-150 P1a (#3507) — a daemon whose task its account cannot replace
    /// prints a `Note:` line after its answer (roomlerd's `print_status`). The
    /// answer is read all the same, and the note's own words ("its auto-start
    /// task") are never taken for an answer.
    #[test]
    fn a_note_after_the_answer_line_changes_nothing() {
        let said = out("Auto-start: installed\n\
             Note: this account cannot replace its auto-start task Roomler-S-1-5-21-1-2-3-1001: \
             an elevated registration owns it, so a self-update cannot register it again \
             (#3507). Run `roomlerd service install` once from an elevated prompt, or the \
             installer as administrator, to repair it.");
        let got = classify_service_state(Some(&said), Some(&out("Roomler: NotInstalled")));
        assert_eq!(got, ("scheduledTask".to_string(), false));
        let said = out("Auto-start: not installed\nNote: an elevated task.");
        let got = classify_service_state(Some(&said), Some(&out("Roomler: NotInstalled")));
        assert_eq!(got, ("none".to_string(), false));
    }

    #[test]
    fn log_noise_alone_is_no_service_at_all() {
        // Neither probe answered: the word "running" in a log line is not a state.
        assert_eq!(
            classify_service_state(Some(NOISE), Some(NOISE)),
            ("none".to_string(), false)
        );
        assert_eq!(
            classify_service_state(
                Some(&out("Auto-start: not installed")),
                Some(&out("Roomler: NotInstalled"))
            ),
            ("none".to_string(), false)
        );
        assert_eq!(
            classify_service_state(None, None),
            ("none".to_string(), false)
        );
    }

    #[test]
    fn a_stopped_or_pending_machine_wide_service_is_still_the_service() {
        for state in ["Stopped", "StartPending", "StopPending", "Other(7)"] {
            assert_eq!(
                classify_service_state(
                    Some(&out("Auto-start: not installed")),
                    Some(&out(&format!("Roomler: {state}")))
                ),
                ("scmService".to_string(), false),
                "{state}"
            );
        }
        // A registered task beside a STOPPED service is the daemon; a running
        // service beside a task is.
        assert_eq!(
            classify_service_state(
                Some(&out("Auto-start: installed")),
                Some(&out("Roomler: Stopped"))
            ),
            ("scheduledTask".to_string(), false)
        );
        assert_eq!(
            classify_service_state(
                Some(&out("Auto-start: installed")),
                Some(&out("Roomler: Running"))
            ),
            ("scmService".to_string(), true)
        );
    }

    /// #2871 — a Mac's or a Linux host's root daemon answers `--as-service`
    /// with its OWN unit's line, never `Roomler:`, and the companion read that
    /// as no service at all: a supervised Mac, whose LaunchAgent FR-43 P2d
    /// booted out, showed "Service: not installed" while its root daemon ran
    /// (0.4.169). The answers below are the daemon's `status_line` shapes.
    #[test]
    fn a_running_root_daemon_is_the_machines_daemon_on_unix() {
        let none = out("Auto-start: not installed");
        for running in [
            "com.roomler.daemon: running, enabled",
            "com.roomler.daemon: running, not enabled",
            "roomlerd.service: active, enabled",
        ] {
            assert_eq!(
                classify_service_state(Some(&none), Some(&out(running))),
                ("systemDaemon".to_string(), true),
                "{running}"
            );
        }
        // Registered but stopped (`service stop --as-service`): the daemon,
        // not running.
        for stopped in [
            "com.roomler.daemon: not loaded, enabled",
            "roomlerd.service: inactive, enabled",
            "roomlerd.service: failed, enabled",
        ] {
            assert_eq!(
                classify_service_state(Some(&none), Some(&out(stopped))),
                ("systemDaemon".to_string(), false),
                "{stopped}"
            );
        }
        // Neither loaded nor enabled: no root daemon — the only answer a Mac
        // with the LaunchAgent alone ever gives, and the pre-#2871 reading.
        for absent in [
            "com.roomler.daemon: not loaded, not enabled",
            "roomlerd.service: not-found, not-found",
        ] {
            assert_eq!(
                classify_service_state(Some(&none), Some(&out(absent))),
                ("none".to_string(), false),
                "{absent}"
            );
        }
        // An unsupervised two-half Mac: the LaunchAgent beside a RUNNING root
        // daemon is the running daemon's machine; beside a stopped one, the
        // LaunchAgent is what runs.
        let agent = out("Auto-start: installed");
        assert_eq!(
            classify_service_state(
                Some(&agent),
                Some(&out("com.roomler.daemon: running, enabled"))
            ),
            ("systemDaemon".to_string(), true)
        );
        assert_eq!(
            classify_service_state(
                Some(&agent),
                Some(&out("com.roomler.daemon: not loaded, enabled"))
            ),
            ("scheduledTask".to_string(), false)
        );
        // The unit line is never mistaken for Windows' SCM service, nor the
        // reverse: each shape reaches its own reader only.
        assert_eq!(
            scm_answer(&out("com.roomler.daemon: running, enabled")),
            None
        );
        assert_eq!(system_answer(&out("Roomler: Running")), None);
    }

    fn brief(node_id: &str, privileged: Option<bool>, config_path: &str) -> DaemonBrief {
        DaemonBrief {
            name: format!("mac-{node_id}"),
            node_id: node_id.to_string(),
            version: "0.4.169".to_string(),
            config_path: Some(config_path.to_string()),
            privileged,
        }
    }

    const USER_FILE: &str =
        "/Users/someone/Library/Application Support/live.roomler.roomler/config.toml";
    const ROOT_FILE: &str = "/etc/roomler/config.toml";

    /// #2871 — the banner is for exactly one layout: an UNPRIVILEGED daemon
    /// reached, and a ROOT daemon of another identity behind the person socket.
    #[test]
    fn only_a_per_user_half_beside_a_root_half_is_two_halves() {
        let user = brief("u", Some(false), USER_FILE);
        let root = brief("d", Some(true), ROOT_FILE);
        assert!(two_halves(&user, Some(&root)), "FR-43's P2 layout");
        // A per-user install: no root half answers, nothing to say.
        assert!(!two_halves(&user, None));
        // The reached daemon IS root (a Linux system install's person socket,
        // a companion run under sudo): it edits the machine's own file.
        assert!(!two_halves(&root, Some(&root)));
        // The same node behind both sockets is one daemon (the root daemon's
        // legacy per-user bind), not two halves.
        assert!(!two_halves(&user, Some(&brief("u", Some(true), ROOT_FILE))));
        // A daemon too old to say which account it runs as claims nothing.
        assert!(!two_halves(&brief("u", None, USER_FILE), Some(&root)));
        // A "machine" daemon that is not root is not the root half.
        assert!(!two_halves(
            &user,
            Some(&brief("d", Some(false), USER_FILE))
        ));
    }

    /// #2871 — both notes name both files, so a person can tell which one
    /// `roomler config ls` printed, and the administrator's command for the
    /// root half's switches. Design A's note says the page shows both halves
    /// and which rows change here; the legacy note (a root half that refuses
    /// its listing) says the rows are the per-user half's alone.
    #[test]
    fn the_two_halves_notes_name_both_files_and_the_root_command() {
        let user = brief("u", Some(false), USER_FILE);
        let root = brief("d", Some(true), ROOT_FILE);
        let common = [
            "per-user half",
            "root half",
            USER_FILE,
            ROOT_FILE,
            "mac-u",
            "mac-d",
            "sudo roomler config set",
            "exec_enabled",
            "ssh_enabled",
            "remote_config_enabled",
        ];
        let note = two_halves_note(&user, &root);
        for must in common
            .iter()
            .chain(&["shows both", "change here", "external access"])
        {
            assert!(note.contains(must), "the note must say {must:?}: {note}");
        }
        let legacy = two_halves_legacy_note(&user, &root);
        for must in common {
            assert!(
                legacy.contains(must),
                "the legacy note must say {must:?}: {legacy}"
            );
        }
        assert!(!legacy.contains("change here"), "{legacy}");
        // An older daemon without `config_path` still gets a sentence, not a
        // hole where the file name was.
        let old = brief("u", Some(false), USER_FILE);
        let old = DaemonBrief {
            config_path: None,
            ..old
        };
        assert!(two_halves_note(&old, &root).contains("its own config.toml"));
        assert!(two_halves_legacy_note(&old, &root).contains("its own config.toml"));
    }

    /// #2891 — the root-only layouts, and everything that is NOT one. The
    /// reached daemon must SAY it runs as root; the companion must not; and
    /// Windows' pipe admits its interactive users, so nothing is root-only
    /// there. A root daemon named with nothing reached is a Mac with no
    /// per-user half.
    #[test]
    fn only_a_root_daemon_reached_unprivileged_is_root_only() {
        let user = brief("u", Some(false), USER_FILE);
        let root = brief("d", Some(true), ROOT_FILE);
        // A Linux system install: the root daemon, over its person socket.
        assert_eq!(
            root_daemon_only(Some(&root), None, false, false),
            Some(&root)
        );
        // A Mac with a root half alone: nothing reached, the root half answers.
        assert_eq!(
            root_daemon_only(None, Some(&root), false, false),
            Some(&root)
        );
        // The companion itself runs as root: it reaches the daemon's own socket.
        assert_eq!(root_daemon_only(Some(&root), None, true, false), None);
        // Windows: the SCM service is privileged AND its pipe admits the user.
        assert_eq!(root_daemon_only(Some(&root), None, false, true), None);
        // A per-user daemon, with or without a root half beside it (#2871's
        // two halves): the page edits it.
        assert_eq!(root_daemon_only(Some(&user), None, false, false), None);
        assert_eq!(
            root_daemon_only(Some(&user), Some(&root), false, false),
            None
        );
        // Nothing reached and nothing root answers: no claim.
        assert_eq!(root_daemon_only(None, None, false, false), None);
        assert_eq!(root_daemon_only(None, Some(&user), false, false), None);
        // A daemon too old to say which account it runs as claims nothing.
        assert_eq!(
            root_daemon_only(Some(&brief("d", None, ROOT_FILE)), None, false, false),
            None
        );
        // The two layouts never overlap: FR-43's is two halves, not root-only.
        assert!(two_halves(&user, Some(&root)));
        assert_eq!(
            root_daemon_only(Some(&user), Some(&root), false, false),
            None
        );
    }

    /// #2891 — the notes name the daemon, its file and the administrator's
    /// command. #2871 (design A): the note for a daemon that served its rows
    /// says what changes here and which rows are marked; the legacy note, for
    /// a daemon that refused them, says why the app has no path.
    #[test]
    fn the_root_only_notes_name_the_file_and_the_sudo_commands() {
        let root = brief("d", Some(true), ROOT_FILE);
        let note = root_only_note(&root);
        for must in [
            "mac-d",
            "0.4.169",
            ROOT_FILE,
            "sudo roomler config set <key> <value>",
            "change here",
            "external access",
            "marked administrator's",
            "exec_enabled",
            "ssh_enabled",
            "remote_config_enabled",
            // #2871 — where recordings are saved stays root's on a root-mode
            // install; the note must not offer it.
            "the recordings folder",
        ] {
            assert!(note.contains(must), "the note must say {must:?}: {note}");
        }
        assert!(!note.contains("recordings land"), "{note}");
        let legacy = root_only_legacy_note(&root);
        for must in [
            "mac-d",
            "0.4.169",
            ROOT_FILE,
            "sudo roomler config ls",
            "sudo roomler config set <key> <value>",
            "person-at-the-device socket",
            "no configuration",
            "exec_enabled",
            "ssh_enabled",
            "remote_config_enabled",
        ] {
            assert!(
                legacy.contains(must),
                "the legacy note must say {must:?}: {legacy}"
            );
        }
        assert!(!legacy.contains("change here"), "{legacy}");
        // An older daemon without `config_path` still names a file.
        let old = DaemonBrief {
            config_path: None,
            ..root
        };
        assert!(root_only_note(&old).contains("/etc/roomler/config.toml"));
        assert!(root_only_legacy_note(&old).contains("/etc/roomler/config.toml"));
    }

    /// #2871 (design A) — which half of a two-half Mac a key is sent to, by
    /// this build's registry: the machine-side groups to the root half, the
    /// session-side ones (and a key this build has never heard of) to the
    /// per-user half, as the page always did. #2871's review — and a key this
    /// build does not know goes where the group its row was LISTED with puts
    /// it, the same decision the listing made.
    #[test]
    fn a_machine_side_key_goes_to_the_root_half_and_a_session_side_key_to_the_worker() {
        for key in [
            "exec_enabled",
            "ssh_enabled",
            "remote_config_enabled",
            "overlay_enabled",
            "external_access_enabled",
            "external_consent_mode",
            "auto_grant_session",
            "auto_update",
        ] {
            assert!(is_machine_side(key, ""), "{key} is the root half's");
        }
        for key in [
            "record_dir",
            "files_dir",
            "rc_clipboard",
            "privacy_mode_allowed",
            "lock_on_end",
            "display_match",
            "peer_auth",
            "keep_busy_enabled",
            "encoder_preference",
            "brand_new_key",
        ] {
            assert!(!is_machine_side(key, ""), "{key} is the session half's");
        }
        // A key a newer daemon lists and this build does not know: by the
        // group it came with — so the set follows the row (`merge_two_halves`
        // takes it from the root half for exactly these groups).
        assert!(is_machine_side("brand_new_key", "access"));
        assert!(is_machine_side("brand_new_key", "ssh"));
        assert!(!is_machine_side("brand_new_key", "files"));
        assert!(!is_machine_side("brand_new_key", "no_such_group"));
        // A key this build knows is placed by the registry, whatever a row says.
        assert!(!is_machine_side("rc_clipboard", "access"));
        assert!(is_machine_side("exec_enabled", "files"));
        let row = |key: &str, group: &str| {
            serde_json::from_value::<localapi::ConfigEntry>(serde_json::json!({
                "key": key, "value": "x", "kind": "string", "restart_required": true,
                "description": "", "group": group,
            }))
            .unwrap()
        };
        let merged = merge_two_halves(
            vec![row("rc_clipboard", "remote_desktop")],
            vec![
                row("brand_new_key", "access"),
                row("brand_new_key_2", "files"),
            ],
        );
        let keys: Vec<&str> = merged.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(
            keys,
            ["rc_clipboard", "brand_new_key"],
            "the listing took the unknown machine-side row from the root half"
        );
        for e in &merged {
            assert_eq!(
                is_machine_side(&e.key, &e.group),
                e.key == "brand_new_key",
                "{}: the set goes where the row came from",
                e.key
            );
        }
    }

    /// #2871 (design A) — a two-half Mac's rows: machine-side keys from the
    /// root half (its value, its `read_only` mark), session-side keys from the
    /// per-user half, in the per-user listing's order; a machine-side key only
    /// the root half lists is appended; a session-side key only the root half
    /// lists is dropped.
    #[test]
    fn a_two_half_listing_takes_machine_rows_from_the_root_half_and_session_rows_from_the_worker() {
        let entry = |key: &str, group: &str, value: &str, read_only: Option<&str>| {
            serde_json::from_value::<localapi::ConfigEntry>(serde_json::json!({
                "key": key, "value": value, "kind": "bool", "restart_required": false,
                "description": "", "group": group, "read_only": read_only,
            }))
            .unwrap()
        };
        // The per-user half's file, as #2871 measured it: `exec_enabled` on,
        // `ssh_enabled` off — while the root half served SSH.
        let worker = vec![
            entry("exec_enabled", "access", "true", None),
            entry("rc_clipboard", "remote_desktop", "false", None),
            entry("ssh_enabled", "ssh", "false", None),
            entry("record_dir", "files", "/Users/a/Movies", None),
        ];
        let root = vec![
            entry("exec_enabled", "access", "false", Some("root_only")),
            entry("rc_clipboard", "remote_desktop", "true", None),
            entry("ssh_enabled", "ssh", "true", Some("root_only")),
            entry("external_access_enabled", "access", "false", None),
            entry("record_dir", "files", "/var/root/Movies", Some("root_only")),
        ];
        let merged = merge_two_halves(worker, root);
        let keys: Vec<&str> = merged.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "exec_enabled",
                "rc_clipboard",
                "ssh_enabled",
                "record_dir",
                "external_access_enabled"
            ]
        );
        let by_key = |k: &str| merged.iter().find(|e| e.key == k).unwrap();
        // The root half's switches, as the root half has them, marked.
        assert_eq!(by_key("exec_enabled").value.as_deref(), Some("false"));
        assert_eq!(
            by_key("exec_enabled").read_only.as_deref(),
            Some("root_only")
        );
        assert_eq!(by_key("ssh_enabled").value.as_deref(), Some("true"));
        assert_eq!(
            by_key("ssh_enabled").read_only.as_deref(),
            Some("root_only")
        );
        // The external-access surface: the root half's, and editable there.
        assert_eq!(
            by_key("external_access_enabled").value.as_deref(),
            Some("false")
        );
        assert_eq!(by_key("external_access_enabled").read_only, None);
        // The session's keys stay the per-user half's, whatever the root has.
        assert_eq!(by_key("rc_clipboard").value.as_deref(), Some("false"));
        assert_eq!(
            by_key("record_dir").value.as_deref(),
            Some("/Users/a/Movies")
        );
        // No root half's rows (an older root half): the listing is the
        // per-user half's, untouched.
        let worker = vec![entry("exec_enabled", "access", "true", None)];
        assert_eq!(merge_two_halves(worker.clone(), Vec::new()), worker);
    }

    /// FR-85 — the page hands the companion a NAME to open, never a path.
    #[test]
    fn only_a_bare_mp4_name_is_opened() {
        assert!(check_recording_name("Roomler Recording 2026-09-25 14-30-12.mp4").is_ok());
        assert!(check_recording_name("x.MP4").is_ok());
        for bad in [
            "",
            "../x.mp4",
            "sub/x.mp4",
            r"sub\x.mp4",
            "C:x.mp4",
            "x.mp4.roomler.json",
            "notes.txt",
        ] {
            assert!(check_recording_name(bad).is_err(), "{bad}");
        }
    }

    /// FR-85 — a service without a recorder is "unsupported" (said on the
    /// page), not a failure (retried and logged as one).
    #[test]
    fn a_service_without_the_recorder_reads_as_unsupported() {
        assert!(recording_unsupported(
            "localapi: unexpected response: Error { message: \"bad request: unknown variant `record_status`\" }"
        ));
        assert!(recording_unsupported(
            "localapi error: screen recording is not available in this build"
        ));
        assert!(!recording_unsupported(
            "localapi error: a recording is already running"
        ));
        assert_eq!(
            explain_recording_error("localapi error: a recording is already running"),
            "a recording is already running"
        );
        assert!(explain_recording_error("… unknown variant `record_start` …").contains("predates"));
    }

    /// FR-85 — a refusal the daemon ANSWERED for a recording key is final.
    #[test]
    fn recording_keys_are_the_daemons_to_accept() {
        assert!(is_daemon_owned_key("record_dir"));
        assert!(is_daemon_owned_key("record_remote_enabled"));
        assert!(is_daemon_owned_key("record_remote_audio"));
        assert!(!is_daemon_owned_key("exec_enabled"));
        assert!(!is_daemon_owned_key("enable_remote_browse"));
        // FR-84 D4 made `files_dir` daemon-owned as well (see
        // `a_daemon_refusal_of_files_dir_is_final`).
        assert!(is_daemon_owned_key("files_dir"));
        // FR-52 — the external-access surface: the console person's call,
        // which a write behind the daemon's back would route around.
        for key in [
            "external_access_enabled",
            "external_consent_mode",
            "external_max_permissions",
        ] {
            assert!(is_daemon_owned_key(key), "{key}");
        }
        let refusal = "only the person at this device's screen can open it to people outside \
                       the organization, or change how";
        assert_eq!(
            explain_daemon_owned_error("external_access_enabled", refusal),
            refusal
        );
    }

    /// FR-85 P3b — the remote gates come from the service's own listing, and
    /// a service that predates them offers no toggle at all (rather than an
    /// "off" that could never be switched on).
    #[test]
    fn remote_gates_come_from_the_listing_and_are_absent_on_an_older_service() {
        let entry = |key: &str, value: Option<&str>| -> localapi::ConfigEntry {
            serde_json::from_value(serde_json::json!({
                "key": key, "value": value, "kind": "bool",
                "restart_required": false, "description": "",
            }))
            .unwrap()
        };
        assert_eq!(remote_gates(&[entry("record_dir", None)]), None);
        assert_eq!(
            remote_gates(&[
                entry("record_remote_enabled", Some("true")),
                entry("record_remote_audio", Some("false")),
            ]),
            Some(RemoteRecordingGates {
                enabled: true,
                audio: false
            })
        );
        assert_eq!(
            remote_gates(&[entry("record_remote_enabled", Some("false"))]),
            Some(RemoteRecordingGates {
                enabled: false,
                audio: false
            })
        );
    }

    #[test]
    fn save_error_mentions_elevation_only_for_machine_global() {
        let p = Path::new("C:/ProgramData/roomler/config.toml");
        let elevated = explain_save_error("denied", p, true);
        assert!(
            elevated.contains("administrator"),
            "machine-global failures must explain the elevation requirement: {elevated}"
        );
        let user = explain_save_error("denied", p, false);
        assert!(
            !user.contains("administrator"),
            "per-user failures must not claim elevation is needed: {user}"
        );
    }

    /// Which config the companion uses on a host whose device service is
    /// machine-wide, and what its reads leave in the machine folder. Every
    /// tree is made below a temp folder (`machine_tree::test_support`).
    #[cfg(windows)]
    mod machine_config {
        use super::*;
        use roomler_node_core::machine_tree::MachineTree;
        use roomler_node_core::machine_tree::test_support::{self, ConfigPresent, MissingConfig};

        const MACHINE: &str = "https://machine.example";
        const PERSON: &str = "https://person.example";

        /// The line a machine config that was not the machine's leaves.
        const NOT_USED: &str =
            "machine config: not the machine's as found, so this person's own config is used";

        /// An enrolled config that names `server`.
        fn enrolled(server: &str) -> AgentConfig {
            let mut cfg = config::test_fixture();
            cfg.server_url = server.to_string();
            cfg.agent_id = "6ab7a24f352abff7547c5062".to_string();
            cfg.tenant_id = "6a975e17971e2d55ddcdedb2".to_string();
            cfg
        }

        /// `cfg` as the text of a config file: saved in a scratch folder of
        /// its own, and read back.
        fn config_text(cfg: &AgentConfig) -> Vec<u8> {
            let scratch = tempfile::tempdir().expect("a scratch folder");
            let path = scratch.path().join("config.toml");
            config::save(&path, cfg).expect("the config saves");
            std::fs::read(&path).expect("its text")
        }

        /// The person's own per-user config, below `root`, naming [`PERSON`].
        fn persons_config(root: &Path) -> PathBuf {
            let dir = root.join("person");
            std::fs::create_dir(&dir).expect("the person's folder");
            let path = dir.join("config.toml");
            std::fs::write(&path, config_text(&enrolled(PERSON))).expect("the person's config");
            path
        }

        /// `%ProgramData%\roomler` and its machine folder below a stand-in for
        /// `%ProgramData%` under `root`, made by this process with only the
        /// entries the stand-in hands down and no owner set: a config in it is
        /// not the machine's as found. This needs no elevation.
        fn open_tree(root: &Path) -> MachineTree {
            let parent = test_support::program_data(root).join("roomler");
            let folder = parent.join("roomler");
            std::fs::create_dir_all(&folder).expect("the machine folder");
            for dir in [&parent, &folder] {
                assert!(test_support::icacls(dir, &["/reset"]), "{}", dir.display());
            }
            MachineTree::under(&parent)
        }

        /// The `%ProgramData%` stand-in `tree` was made below.
        fn stand_in(tree: &MachineTree) -> &Path {
            tree.parent().parent().expect("the stand-in")
        }

        /// One entry below a stand-in: its path, its bytes (a file this
        /// process may read), its owner and DACL, and when it was last written.
        type Found = (
            PathBuf,
            Option<Vec<u8>>,
            String,
            Option<std::time::SystemTime>,
        );

        /// Every entry below `dir`, in order.
        fn snapshot(dir: &Path) -> Vec<Found> {
            let mut out = Vec::new();
            let mut folders = vec![dir.to_path_buf()];
            while let Some(folder) = folders.pop() {
                for entry in std::fs::read_dir(&folder).expect("the folder lists") {
                    let path = entry.expect("an entry").path();
                    let meta = std::fs::symlink_metadata(&path).expect("its metadata");
                    if meta.is_dir() {
                        folders.push(path.clone());
                    }
                    let bytes = if meta.is_file() {
                        std::fs::read(&path).ok()
                    } else {
                        None
                    };
                    let security = test_support::sddl(&path);
                    out.push((path, bytes, security, meta.modified().ok()));
                }
            }
            out.sort();
            out
        }

        /// What every reader of the companion makes of `active`: the status,
        /// the configuration page, Open Roomler, View screen and Re-enroll.
        fn read_all(active: &ActiveConfig) {
            let _ = active.load();
            let _ = entries_from_file(active);
            let _ = server_origin_from(active, || None);
            let _ = view_screen_target(active, None, || None);
            let _ = re_enroll_base(active);
        }

        /// The server `active` loads, when it loads one.
        fn server_of(active: &ActiveConfig) -> Option<String> {
            active.load().ok().flatten().map(|cfg| cfg.server_url)
        }

        /// Beside a machine config that was not the machine's as found, the
        /// config in use is the person's own: what the device service runs on
        /// such a host (#3387). One line says so, however often it is read. A
        /// per-user install, and a host with no machine config, use the
        /// person's own as well.
        #[test]
        fn the_persons_own_config_is_used_beside_a_machine_config_that_was_not_the_machines() {
            let root = tempfile::tempdir().expect("a temp folder");
            let tree = open_tree(root.path());
            let per_user = persons_config(root.path());
            let machine = config_text(&enrolled(MACHINE));
            let (log, guard) = capture();
            let no_machine_config = active_config_in(true, &tree, per_user.clone());
            std::fs::write(tree.config(), machine).expect("the machine config");
            let first = active_config_in(true, &tree, per_user.clone());
            let second = active_config_in(true, &tree, per_user.clone());
            let per_user_install = active_config_in(false, &tree, per_user.clone());
            drop(guard);
            for (case, active) in [
                ("no machine config", no_machine_config),
                ("a first read", first),
                ("a second read", second),
                ("a per-user install", per_user_install),
            ] {
                let active = active.unwrap_or_else(|e| panic!("{case}: {e}"));
                assert_eq!(active.path(), &per_user, "{case}");
                assert_eq!(server_of(&active).as_deref(), Some(PERSON), "{case}");
            }
            let text = log.text();
            assert_eq!(text.matches(NOT_USED).count(), 1, "{text}");
        }

        /// Reading a machine config that was not the machine's as found writes
        /// nothing in the machine folder, not even where it does not load and
        /// a copy beside it does.
        #[test]
        fn reading_a_machine_config_that_was_not_the_machines_writes_nothing() {
            let root = tempfile::tempdir().expect("a temp folder");
            let tree = open_tree(root.path());
            let per_user = persons_config(root.path());
            // All NUL, as an unclean shutdown once left one, beside a copy
            // that loads.
            std::fs::write(tree.config(), [0u8; 64]).expect("the machine config");
            std::fs::write(tree.prev(), config_text(&enrolled(MACHINE))).expect("its copy");
            let before = snapshot(stand_in(&tree));
            let active = active_config_in(true, &tree, per_user.clone());
            if let Ok(active) = &active {
                read_all(active);
            }
            assert_eq!(
                snapshot(stand_in(&tree)),
                before,
                "the machine folder is as it was"
            );
            let active = active.expect("a config in use");
            assert_eq!(active.path(), &per_user);
            assert_eq!(server_of(&active).as_deref(), Some(PERSON));
        }

        /// Open Roomler and View screen take their server from the config in
        /// use: beside a machine config that was not the machine's as found,
        /// the person's own.
        #[test]
        fn open_roomler_and_view_screen_take_their_server_from_the_config_in_use() {
            let root = tempfile::tempdir().expect("a temp folder");
            let tree = open_tree(root.path());
            let per_user = persons_config(root.path());
            std::fs::write(tree.config(), config_text(&enrolled(MACHINE)))
                .expect("the machine config");
            let active = active_config_in(true, &tree, per_user).expect("a config in use");
            assert_eq!(
                server_origin_from(&active, || None).as_deref(),
                Ok(PERSON),
                "Open Roomler"
            );
            let (server, _tenant) =
                view_screen_target(&active, None, || None).expect("a View screen target");
            assert_eq!(server, PERSON, "View screen");
        }

        /// Re-enroll starts from the config in use: beside a machine config
        /// that was not the machine's as found, the person's own enrollment.
        #[test]
        fn re_enroll_starts_from_the_config_in_use() {
            let root = tempfile::tempdir().expect("a temp folder");
            let tree = open_tree(root.path());
            let per_user = persons_config(root.path());
            std::fs::write(tree.config(), config_text(&enrolled(MACHINE)))
                .expect("the machine config");
            let active = active_config_in(true, &tree, per_user).expect("a config in use");
            let base = re_enroll_base(&active).expect("an enrollment to refresh");
            assert_eq!(base.server_url, PERSON);
        }

        /// A machine config this process may not open to read leaves the
        /// person's own config in use, as a machine folder its person may not
        /// read does.
        #[test]
        fn a_machine_config_this_process_may_not_read_leaves_the_persons_own_config_in_use() {
            let root = tempfile::tempdir().expect("a temp folder");
            let tree = open_tree(root.path());
            let per_user = persons_config(root.path());
            std::fs::write(tree.config(), config_text(&enrolled(MACHINE)))
                .expect("the machine config");
            // Its content may be read by no one; its name and owner still show.
            test_support::set_own_entries(&tree.config(), "D:(D;;0x1;;;WD)");
            let active = active_config_in(true, &tree, per_user.clone()).expect("a config in use");
            assert_eq!(active.path(), &per_user);
            assert_eq!(server_of(&active).as_deref(), Some(PERSON));
        }

        /// A machine config that was the machine's as found is the config in
        /// use, as before: every reader takes the machine's server from it,
        /// and reading it writes nothing.
        #[test]
        fn the_machines_config_as_found_is_used_and_reading_it_writes_nothing() {
            if !test_support::elevated_or_skip("the machine's own config, read by the companion") {
                return;
            }
            let root = tempfile::tempdir().expect("a temp folder");
            let tree = test_support::config_present(root.path(), ConfigPresent::Sealed);
            // Into the file the save sealed, so it keeps that owner and DACL.
            std::fs::write(tree.config(), config_text(&enrolled(MACHINE)))
                .expect("the machine config");
            let per_user = persons_config(root.path());
            let before = snapshot(stand_in(&tree));
            let active = active_config_in(true, &tree, per_user).expect("a config in use");
            read_all(&active);
            assert_eq!(
                snapshot(stand_in(&tree)),
                before,
                "the machine folder is as it was"
            );
            assert_eq!(active.path(), &tree.config());
            assert_eq!(server_of(&active).as_deref(), Some(MACHINE), "the status");
            assert_eq!(
                server_origin_from(&active, || None).as_deref(),
                Ok(MACHINE),
                "Open Roomler"
            );
            let (server, _tenant) =
                view_screen_target(&active, None, || None).expect("a View screen target");
            assert_eq!(server, MACHINE, "View screen");
            let base = re_enroll_base(&active).expect("an enrollment to refresh");
            assert_eq!(base.server_url, MACHINE, "Re-enroll");
        }

        /// Where the machine's own config does not load, the companion writes
        /// nothing: the config in use is still the machine's, each reader
        /// answers that it does not load, and its copy stays where it is.
        #[test]
        fn the_companion_writes_nothing_where_the_machines_config_does_not_load() {
            if !test_support::elevated_or_skip("the machine's own config that does not load") {
                return;
            }
            let root = tempfile::tempdir().expect("a temp folder");
            let tree = test_support::config_present(root.path(), ConfigPresent::Sealed);
            // Into the files the save sealed: a config of all NUL, and a copy
            // that loads.
            std::fs::write(tree.config(), [0u8; 64]).expect("the machine config");
            std::fs::write(tree.prev(), config_text(&enrolled(MACHINE))).expect("its copy");
            let per_user = persons_config(root.path());
            let before = snapshot(stand_in(&tree));
            let active = active_config_in(true, &tree, per_user);
            let loaded = active
                .as_ref()
                .map(ActiveConfig::load)
                .map_err(String::clone);
            if let Ok(active) = &active {
                read_all(active);
            }
            assert_eq!(
                snapshot(stand_in(&tree)),
                before,
                "the machine folder is as it was"
            );
            let active = active.expect("a config in use");
            assert_eq!(active.path(), &tree.config());
            let shown = loaded
                .expect("a config in use")
                .expect_err("a config that does not load");
            assert!(shown.starts_with("Loading config: "), "{shown}");
        }

        /// With no machine config, and only the copy a start of the device
        /// service would put back, the companion reads the person's own config
        /// and puts nothing back.
        #[test]
        fn a_missing_machine_config_is_not_restored_by_the_companion() {
            if !test_support::elevated_or_skip("a missing machine config, read by the companion") {
                return;
            }
            let root = tempfile::tempdir().expect("a temp folder");
            let tree = test_support::missing_config(root.path(), MissingConfig::Restorable);
            let per_user = persons_config(root.path());
            let before = snapshot(stand_in(&tree));
            let active = active_config_in(true, &tree, per_user.clone()).expect("a config in use");
            read_all(&active);
            assert_eq!(
                snapshot(stand_in(&tree)),
                before,
                "the machine folder is as it was"
            );
            assert_eq!(active.path(), &per_user);
            assert_eq!(server_of(&active).as_deref(), Some(PERSON));
        }
    }

    /// FR-84 D1 — the refresh-failure ledger: first failure logs, identical
    /// repeats inside the quiet window do not, a changed reason logs at
    /// once, the periodic summary carries the suppressed count, and a
    /// recovery reports the streak length exactly once.
    #[test]
    fn refresh_ledger_rate_limits_repeats_and_reports_recovery() {
        let mut ledger = RefreshLedger::default();
        let t0 = Instant::now();
        assert_eq!(
            ledger.failed("tunnels", "connect: busy", t0),
            FailureLog::Warn {
                failures: 1,
                suppressed: 0
            },
            "the first failure of a streak is always logged"
        );
        for i in 1..=5 {
            assert_eq!(
                ledger.failed("tunnels", "connect: busy", t0 + Duration::from_secs(i * 2)),
                FailureLog::Quiet,
                "an identical reason inside the quiet window is counted, not logged"
            );
        }
        assert_eq!(
            ledger.failed("tunnels", "route_list: eof", t0 + Duration::from_secs(12)),
            FailureLog::Warn {
                failures: 7,
                suppressed: 5
            },
            "a changed reason is logged at once, with the lines it superseded"
        );
        assert_eq!(
            ledger.failed("tunnels", "route_list: eof", t0 + Duration::from_secs(14)),
            FailureLog::Quiet
        );
        assert_eq!(
            ledger.failed(
                "tunnels",
                "route_list: eof",
                t0 + Duration::from_secs(12) + RefreshLedger::QUIET
            ),
            FailureLog::Warn {
                failures: 9,
                suppressed: 1
            },
            "the periodic summary fires once the quiet window has elapsed"
        );
        // Surfaces are independent streaks.
        assert_eq!(
            ledger.failed("device_view", "connect: busy", t0),
            FailureLog::Warn {
                failures: 1,
                suppressed: 0
            }
        );
        assert_eq!(ledger.recovered("tunnels"), Some(9));
        assert_eq!(
            ledger.recovered("tunnels"),
            None,
            "a recovery is reported once; steady success is silent"
        );
        assert_eq!(
            ledger.failed("tunnels", "connect: busy", t0 + Duration::from_secs(60)),
            FailureLog::Warn {
                failures: 1,
                suppressed: 0
            },
            "after a recovery the next failure starts a new streak"
        );
    }

    /// The reason the page shows names the stage, the kind and the raw OS
    /// code once — and says "not running" plainly for an absent endpoint.
    #[test]
    fn describe_io_names_stage_kind_and_os_code_once() {
        let busy = std::io::Error::from_raw_os_error(231);
        let s = describe_io("connect", &busy);
        assert!(s.starts_with("connect: "), "{s}");
        assert_eq!(
            s.matches("os error").count(),
            1,
            "std's own '(os error N)' suffix is folded into ours: {s}"
        );
        assert!(s.ends_with(", os error 231]"), "{s}");

        let gone = std::io::Error::new(std::io::ErrorKind::NotFound, "no pipe");
        assert_eq!(
            describe_io("connect", &gone),
            "device service not running (no LocalAPI endpoint)"
        );
        let eof = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "closed early");
        assert_eq!(
            describe_io("route_list", &eof),
            "route_list: closed early [UnexpectedEof]"
        );
    }

    #[test]
    fn old_daemon_reply_is_explained() {
        let old = explain_route_edit_error(
            "localapi: unexpected response: Error { message: \"bad request: unknown variant `route_update`, expected one of …\" }",
        );
        assert!(old.contains("predates route editing"), "{old}");
        assert_eq!(
            explain_route_edit_error("no declared route with id 'x'"),
            "no declared route with id 'x'",
            "a real daemon refusal surfaces verbatim"
        );
    }

    fn two_org_config() -> AgentConfig {
        serde_json::from_value(serde_json::json!({
            "server_url": "https://roomler.ai/",
            "agent_token": "tok",
            "agent_id": "a1a1a1a1a1a1a1a1a1a1a1a1",
            "tenant_id": "AAAAAAAAAAAAAAAAAAAAAAAA",
            "machine_id": "m",
            "machine_name": "neo",
            "orgs": [{
                "label": "acme",
                "server_url": "https://acme.example",
                "agent_token": "tok-acme",
                "agent_id": "b2b2b2b2b2b2b2b2b2b2b2b2",
                "tenant_id": "bbbbbbbbbbbbbbbbbbbbbbbb"
            }, {
                "label": "broken",
                "server_url": "ftp://nope",
                "agent_token": "t",
                "agent_id": "c3c3c3c3c3c3c3c3c3c3c3c3",
                "tenant_id": "not-hex"
            }]
        }))
        .expect("a minimal two-org config parses")
    }

    /// FR-84 D5c — "View screen" on a device of a SECONDARY org opens that
    /// org's server and tenant, read from this device's own `[[orgs]]` entry;
    /// no org (or `primary`) is the primary, exactly as before.
    #[test]
    fn remote_target_follows_the_devices_org() {
        let cfg = two_org_config();
        let primary = (
            "https://roomler.ai".to_string(),
            "aaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        );
        assert_eq!(remote_target(&cfg, None).unwrap(), primary);
        assert_eq!(remote_target(&cfg, Some("")).unwrap(), primary);
        assert_eq!(remote_target(&cfg, Some("primary")).unwrap(), primary);
        assert_eq!(
            remote_target(&cfg, Some("acme")).unwrap(),
            (
                "https://acme.example".to_string(),
                "bbbbbbbbbbbbbbbbbbbbbbbb".to_string()
            )
        );
        let unknown = remote_target(&cfg, Some("ghost")).unwrap_err();
        assert!(unknown.contains("no enrollment labelled"), "{unknown}");
        // A malformed entry is refused, never opened.
        assert!(remote_target(&cfg, Some("broken")).is_err());
    }

    /// FR-43 P3a — a one-row Mac's person file names no server, so "View screen"
    /// takes its origin and tenant from the root daemon's rows, by the same rules
    /// as the file's: the org follows the device, and a bad row is never opened.
    #[test]
    fn a_daemons_rows_give_the_same_target_as_a_file() {
        let status: NodeStatus = serde_json::from_value(serde_json::json!({
            "node_id": "d", "name": "mac", "version": "0.4.199", "mode": "service",
            "connected": true,
            "orgs": [
                { "label": "primary", "server_url": "https://roomler.ai/",
                  "tenant_id": "AAAAAAAAAAAAAAAAAAAAAAAA", "primary": true,
                  "enabled": true, "connected": true },
                { "label": "acme", "server_url": "https://acme.example",
                  "tenant_id": "bbbbbbbbbbbbbbbbbbbbbbbb", "primary": false,
                  "enabled": true, "connected": true },
                { "label": "no-tenant", "server_url": "https://acme.example",
                  "primary": false, "enabled": true, "connected": true },
                { "label": "bad-origin", "server_url": "file:///etc/passwd",
                  "tenant_id": "bbbbbbbbbbbbbbbbbbbbbbbb", "primary": false,
                  "enabled": true, "connected": true }
            ]
        }))
        .unwrap();
        let primary = (
            "https://roomler.ai".to_string(),
            "aaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        );
        assert_eq!(daemon_remote_target(&status, None).unwrap(), primary);
        assert_eq!(daemon_remote_target(&status, Some("")).unwrap(), primary);
        assert_eq!(
            daemon_remote_target(&status, Some("primary")).unwrap(),
            primary
        );
        assert_eq!(
            daemon_remote_target(&status, Some("acme")).unwrap(),
            (
                "https://acme.example".to_string(),
                "bbbbbbbbbbbbbbbbbbbbbbbb".to_string()
            )
        );
        let unknown = daemon_remote_target(&status, Some("ghost")).unwrap_err();
        assert!(unknown.contains("no enrollment labelled"), "{unknown}");
        assert!(daemon_remote_target(&status, Some("no-tenant")).is_err());
        assert!(daemon_remote_target(&status, Some("bad-origin")).is_err());

        // A daemon with no rows (no answer from the root half) opens nothing.
        let empty = NodeStatus {
            orgs: Vec::new(),
            ..status
        };
        assert!(daemon_remote_target(&empty, None).is_err());
    }

    /// FR-84 D5c — a rejected `cmd_devices` is `{code, message, status?}`,
    /// with the cause the page keys its fallback on.
    #[test]
    fn directory_failures_are_json_with_the_cause() {
        let parse = |s: String| -> serde_json::Value { serde_json::from_str(&s).unwrap() };

        let v = parse(directory_failure(
            "devices",
            "devices",
            localapi::DirectoryError::Upstream {
                code: "unauthorized".into(),
                message: "refused".into(),
                status: Some(401),
            },
        ));
        assert_eq!(
            v,
            serde_json::json!({"code": "unauthorized", "message": "refused", "status": 401})
        );

        let v = parse(directory_failure(
            "devices",
            "devices",
            localapi::DirectoryError::UnsupportedDaemon {
                message: "bad request: unknown variant `devices`".into(),
            },
        ));
        assert_eq!(v["code"], "unsupported_daemon");
        assert!(v.get("status").is_none());
        assert!(v["message"].as_str().unwrap().contains("predates"));

        let v = parse(directory_failure(
            "mesh",
            "connect",
            std::io::Error::new(std::io::ErrorKind::NotFound, "no pipe").into(),
        ));
        assert_eq!(v["code"], "daemon_unreachable");
        assert_eq!(
            v["message"],
            "device service not running (no LocalAPI endpoint)"
        );
    }

    /// FR-84 D4 — `files_dir` is DAEMON-OWNED: once a daemon answered, its
    /// refusal is final. It checks the folder against the identity it writes
    /// as (SYSTEM on a machine install), the console user and its own disk;
    /// the direct-file fallback checks only the shape, so running it after a
    /// refusal would save the refused value wherever the user can write the
    /// config and swallow the reason — and for a daemon too old to know the
    /// key, save a value it ignores and call it "in effect now". Matched
    /// exactly; FR-85's `record_*` keys are unchanged; other keys still fall
    /// back.
    #[test]
    fn a_daemon_refusal_of_files_dir_is_final() {
        assert!(is_daemon_owned_key("files_dir"));
        assert!(
            !is_daemon_owned_key("files_dir_x"),
            "equality, not a prefix"
        );
        assert!(!is_daemon_owned_key("overlay_quic"));
        assert!(is_daemon_owned_key("record_dir"), "FR-85's rule, unchanged");

        let refused = "localapi error: the service runs as SYSTEM/root, so files_dir must be inside the active user's profile (C:\\Users\\alice); D:\\Drops is outside it";
        // What the person reads is the daemon's own sentence.
        assert_eq!(
            explain_daemon_owned_error("files_dir", refused),
            "the service runs as SYSTEM/root, so files_dir must be inside the active user's profile (C:\\Users\\alice); D:\\Drops is outside it"
        );
        let not_the_screens = "localapi error: only the person at this device's screen can change where incoming files land";
        assert_eq!(
            explain_daemon_owned_error("files_dir", not_the_screens),
            "only the person at this device's screen can change where incoming files land"
        );
        // An older daemon (key or verb unknown): a plain "update", not the
        // raw parse error — and still no direct write.
        for old in [
            "localapi error: unknown or non-editable config key \"files_dir\"",
            "localapi error: bad request: unknown variant `config_set`",
        ] {
            assert!(
                explain_daemon_owned_error("files_dir", old).contains("predates this setting"),
                "{old}"
            );
        }
        assert_eq!(daemon_message("no prefix here"), "no prefix here");
    }

    /// FR-84 D4 — denylist entries land in the matrix by the daemon's own
    /// split (`VideoBackend::from_ffmpeg_name`): codec before the first `_`,
    /// FFmpeg's `d3d12va` is the `d3d12` column; anything else is not
    /// placed (and is still listed verbatim by the card).
    #[test]
    fn denied_entries_are_placed_like_the_daemon_splits_them() {
        let p = place_denied("hevc_qsv:yuv444").unwrap();
        assert_eq!(
            (p.codec.as_str(), p.backend.as_str(), p.chroma.as_str()),
            ("hevc", "qsv", "yuv444")
        );
        assert_eq!(p.entry, "hevc_qsv:yuv444");
        assert_eq!(place_denied("av1_d3d12va:yuv420").unwrap().backend, "d3d12");
        assert_eq!(
            place_denied(" av1_vulkan:yuv420 ").unwrap().backend,
            "vulkan"
        );
        for unplaceable in [
            "hevc_qsv",             // no chroma
            "hevc_qsv:yuv422",      // no such chroma
            "mpeg2_qsv:yuv420",     // no such codec
            "hevc_newthing:yuv420", // a backend newer than this app
            "none",
            "",
        ] {
            assert_eq!(place_denied(unplaceable), None, "{unplaceable:?}");
        }
        let view = EncoderCapsView::from_summary(localapi::EncoderCapsSummary {
            state: "ready".into(),
            denied: vec!["hevc_qsv:yuv444".into(), "bogus".into()],
            ..Default::default()
        });
        assert!(view.available);
        assert_eq!(view.denied_cells.len(), 1);
        assert_eq!(
            view.caps.as_ref().unwrap().denied.len(),
            2,
            "the verbatim list travels whole"
        );
    }

    /// The failures the refresh ledger holds for the encoding card's streak.
    fn encoder_caps_failures() -> u32 {
        REFRESH_LEDGER
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .streaks
            .get(ENCODER_CAPS_SURFACE)
            .map_or(0, |s| s.failures)
    }

    /// #3831 — on a Linux system install this app reaches the root daemon over
    /// its person socket, and a daemon older than #3831 refuses `encoder_caps`
    /// there. That refusal is an ANSWER, confirmed to be a root daemon's by
    /// `refused_by_root_daemon` (one `Status`): the card's state is
    /// `root_only`, which it words plainly, never `Error`, and the refresh
    /// ledger is not told the card failed. Only an answer reads that way. No
    /// answer at all (the transport failed) stays a failure whatever the
    /// daemon is, so a hiccup on a daemon that serves the verb shows the real
    /// error; and the same answer from a daemon that is not a root one reached
    /// over its person socket stays a failure too.
    #[test]
    fn a_person_socket_refusal_is_root_only_and_no_answer_stays_a_failure() {
        let refusal = || {
            Ok(localapi::Response::Error {
                message: "this is the person-at-the-device socket of a system install: … run \
                          `sudo roomler …`"
                    .into(),
            })
        };
        // The answer, from a root daemon this unprivileged app reached.
        let before = encoder_caps_failures();
        let view = encoder_caps_view(refusal(), true);
        assert!(!view.available);
        assert_eq!(view.reason.as_deref(), Some("root_only"));
        assert!(view.caps.is_none() && view.denied_cells.is_empty());
        assert_eq!(
            encoder_caps_failures(),
            before,
            "a refusal is not a failure"
        );
        // The same answer, from a daemon that is not that one: a failure.
        let view = encoder_caps_view(refusal(), false);
        assert!(!view.available);
        let reason = view.reason.unwrap();
        assert!(
            reason.starts_with("encoder_caps: localapi error: this is the person-at-the-device"),
            "{reason}"
        );
        assert_eq!(encoder_caps_failures(), before + 1);
        // No answer at all: a failure, even with a root daemon on the line.
        for lost in [
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "localapi: connection closed before a response",
            ),
            std::io::Error::from(std::io::ErrorKind::BrokenPipe),
            std::io::Error::from(std::io::ErrorKind::TimedOut),
        ] {
            let kind = lost.kind();
            let view = encoder_caps_view(Err(lost), true);
            let reason = view.reason.unwrap();
            assert_ne!(reason, "root_only", "{kind:?}");
            assert!(reason.starts_with("encoder_caps: "), "{reason}");
        }
        assert_eq!(encoder_caps_failures(), before + 4);
        // A daemon older than the verb is a version, on any socket.
        for root in [true, false] {
            let old = Ok(localapi::Response::Error {
                message: "bad request: unknown variant `encoder_caps`, expected one of `status`"
                    .into(),
            });
            assert_eq!(
                encoder_caps_view(old, root).reason.as_deref(),
                Some("old_daemon")
            );
        }
        // The summary is the card's matrix, and ends the streak.
        let view = encoder_caps_view(
            Ok(localapi::Response::EncoderCaps(
                localapi::EncoderCapsSummary {
                    state: "ready".into(),
                    ..Default::default()
                },
            )),
            true,
        );
        assert!(view.available && view.reason.is_none());
        assert_eq!(encoder_caps_failures(), 0);
    }

    /// #3831 — the page words `root_only` as a plain, muted state, before its
    /// `Error` fallback can take it.
    #[test]
    fn the_encoding_card_words_root_only_plainly() {
        let js = include_str!("front/overview.js");
        let branch = js
            .find("view.reason === 'root_only'")
            .expect("overview.js does not word root_only");
        let sentence = js
            .find("The encoders are shown to this device's administrator.")
            .expect("overview.js does not say whose the encoders are");
        let error = js
            .find("encChip('Error'")
            .expect("the card's Error fallback");
        assert!(
            branch < sentence && sentence < error,
            "{branch} {sentence} {error}"
        );
        assert!(
            js[branch..sentence].contains("encChip('Unavailable', 'chip-muted')"),
            "root_only is a plain state, not a warning"
        );
    }

    /// FR-84 D4 — a picked folder inside the picker's own profile is stored
    /// `~`-relative (the daemon expands it per user at drop time); anything
    /// else as picked.
    #[test]
    fn a_picked_folder_inside_home_is_stored_relative_to_it() {
        if cfg!(windows) {
            let home = Some(r"C:\Users\alice");
            assert_eq!(
                files_dir_value_for(Path::new(r"C:\Users\alice\Desktop\In"), home),
                r"~\Desktop\In"
            );
            assert_eq!(files_dir_value_for(Path::new(r"C:\Users\alice"), home), "~");
            assert_eq!(
                files_dir_value_for(Path::new(r"D:\Drops"), home),
                r"D:\Drops"
            );
            assert_eq!(
                files_dir_value_for(Path::new(r"C:\Users\alice2\x"), home),
                r"C:\Users\alice2\x"
            );
            assert_eq!(
                files_dir_value_for(Path::new(r"C:\Users\alice\x"), None),
                r"C:\Users\alice\x",
                "no known home: as picked"
            );
        } else {
            let home = Some("/home/bob");
            assert_eq!(files_dir_value_for(Path::new("/home/bob/in"), home), "~/in");
            assert_eq!(files_dir_value_for(Path::new("/srv/in"), home), "/srv/in");
        }
    }

    /// #2713 — the Linux opener asks for the app registered for a link's
    /// SCHEME, so the scheme has to come out exactly; anything that is not a
    /// link yields none and becomes an error, never a guess.
    #[test]
    fn a_link_scheme_comes_out_exactly() {
        assert_eq!(
            url_scheme("https://roomler.ai/tenant/t/agent/a/remote"),
            Some("https")
        );
        assert_eq!(url_scheme("http://127.0.0.1:5000/"), Some("http"));
        assert_eq!(url_scheme("web+roomler:x"), Some("web+roomler"));
        for not_a_link in [
            "",
            "https",
            "https:",
            "://x",
            "1https://x",
            "ht tps://x",
            "/tmp/a.html",
        ] {
            assert_eq!(url_scheme(not_a_link), None, "{not_a_link:?}");
        }
    }

    /// #2713 — with no browser the person reads what to do about it, whatever
    /// the scheme's case; another scheme is named as it is.
    #[test]
    fn no_browser_says_what_to_do() {
        for scheme in ["https", "http", "HTTPS"] {
            let m = no_handler_message(scheme);
            assert!(m.starts_with("No web browser is set up"), "{m}");
            assert!(m.contains("default web browser"), "{m}");
        }
        assert_eq!(
            no_handler_message("mailto"),
            "Nothing on this computer opens mailto: links."
        );
    }

    // ─── #3873 — a click on the consent prompt is acted on, or logged ────

    /// A session the daemon could be asking about.
    const SESSION: &str = "0123456789abcdef01234567";

    // The lines the code under test logs, as the desktop log writes them:
    // the capture helper's buffer (#3403).
    use roomler_log_capture::Captured;

    /// This thread's log lines while the guard lives. The tests below are
    /// `#[tokio::test]`s, on the current thread, so a click's lines land here.
    fn capture() -> (Captured, roomler_log_capture::Scope) {
        let out = Captured::default();
        let subscriber = roomler_log_capture::fmt(out.clone())
            .with_max_level(tracing::Level::INFO)
            .finish();
        (out, roomler_log_capture::set_default(subscriber))
    }

    /// #3873 — a click whose answer never comes back ends at the bound, with
    /// its reason on the page and in the log. On 0.4.221 nothing bounded it:
    /// the page stayed "sending" for good, and its next click, 3 min later,
    /// was dropped without a line anywhere.
    #[tokio::test]
    async fn a_click_whose_answer_never_comes_ends_at_the_bound() {
        let (log, _guard) = capture();
        let answered = tokio::time::timeout(
            Duration::from_secs(5),
            answer_click(
                Some(SESSION),
                true,
                None,
                Duration::from_millis(50),
                |_, _| std::future::pending::<Result<bool, AskError>>(),
            ),
        )
        .await
        .expect("5 s on, the click still waited for its answer: nothing bounds it");
        let shown = answered.expect_err("no answer is not an approval");
        assert!(
            shown.starts_with("No answer from the device service within"),
            "{shown}"
        );
        let text = log.text();
        assert!(text.contains("consent: a click arrived"), "{text}");
        assert!(
            text.contains("WARN") && text.contains("consent: no answer from the device service"),
            "{text}"
        );
        assert!(
            text.contains(SESSION),
            "the line names the question: {text}"
        );
    }

    /// #3873 — every click is in the log when it arrives and again with its
    /// outcome, and the page gets the daemon's own words where it gave some.
    #[tokio::test]
    async fn every_click_is_logged_when_it_arrives_and_with_its_outcome() {
        let within = Duration::from_secs(5);

        let (log, guard) = capture();
        let taken = answer_click(
            Some(SESSION),
            true,
            None,
            within,
            |session, allow| async move {
                assert_eq!((session.as_str(), allow), (SESSION, true));
                Ok(true)
            },
        )
        .await;
        drop(guard);
        assert_eq!(taken.as_deref(), Ok("approved"));
        let text = log.text();
        assert!(
            text.contains("consent: a click arrived") && text.contains("Approve"),
            "{text}"
        );
        assert!(
            text.contains("consent: the device service took the answer"),
            "{text}"
        );

        // Refused by the daemon, in its own words (#3845's seat check).
        let words = "The answer was not taken: only the person signed in at this device's own \
                     screen answers a request to see or control it, and that is not this account \
                     right now (the seat changed since this connection opened).";
        let (log, guard) = capture();
        let refused = answer_click(Some(SESSION), false, None, within, |_, _| async move {
            Err(AskError::Request(std::io::Error::other(format!(
                "localapi error: {words}"
            ))))
        })
        .await;
        drop(guard);
        assert_eq!(
            refused,
            Err(words.to_string()),
            "the page shows the daemon's words"
        );
        let text = log.text();
        assert!(
            text.contains("consent: a click arrived") && text.contains("Deny"),
            "{text}"
        );
        assert!(
            text.contains("WARN") && text.contains("consent: the answer was not taken"),
            "{text}"
        );
        assert!(
            text.contains("the seat changed"),
            "the daemon's words are in the log: {text}"
        );

        // No such question any more: answered, withdrawn or expired.
        let (log, guard) = capture();
        let gone = answer_click(Some(SESSION), true, None, within, |_, _| async {
            Ok(false)
        })
        .await;
        drop(guard);
        let shown = gone.expect_err("not taken");
        assert!(shown.contains("no longer waiting"), "{shown}");
        let text = log.text();
        assert!(text.contains("consent: the answer was not taken"), "{text}");

        // The device service could not be reached.
        let (log, guard) = capture();
        let unreachable = answer_click(Some(SESSION), true, None, within, |_, _| async {
            Err(AskError::Connect(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused,
            )))
        })
        .await;
        drop(guard);
        let shown = unreachable.expect_err("not sent");
        assert!(
            shown.starts_with("Could not reach the device service"),
            "{shown}"
        );
        let text = log.text();
        assert!(
            text.contains("consent: the answer was not taken") && text.contains("connect: "),
            "{text}"
        );
    }

    /// #3873 — a click with no question on the page reaches the app and is
    /// logged; nothing goes to the daemon.
    #[tokio::test]
    async fn a_click_with_no_question_is_logged_and_sends_nothing() {
        let sent = std::sync::atomic::AtomicBool::new(false);
        let (log, _guard) = capture();
        let shown = answer_click(None, true, None, Duration::from_secs(5), |_, _| {
            sent.store(true, std::sync::atomic::Ordering::SeqCst);
            async { Ok(true) }
        })
        .await
        .expect_err("a click with no question is not an approval");
        assert!(
            !sent.load(std::sync::atomic::Ordering::SeqCst),
            "nothing goes to the daemon"
        );
        assert_eq!(shown, NO_QUESTION);
        let text = log.text();
        assert!(
            text.contains("WARN") && text.contains("consent: a click with no question on the page"),
            "{text}"
        );
    }

    /// #3987 — a click that comes too soon after its question came to the
    /// front (the app showed or raised the prompt, or the page put a new
    /// question under the pointer) is logged with why and never sent, and
    /// the page shows the reason. Escape, the Deny button's key, is held
    /// back the same way. Once the question has been up for the arming
    /// time, the click goes.
    #[tokio::test]
    async fn a_click_too_soon_after_the_question_came_up_is_logged_and_not_sent() {
        let within = Duration::from_secs(5);
        let sent = std::sync::atomic::AtomicBool::new(false);
        let (log, guard) = capture();
        let shown = answer_click(
            Some(SESSION),
            true,
            Some(Duration::from_millis(300)),
            within,
            |_, _| {
                sent.store(true, std::sync::atomic::Ordering::SeqCst);
                async { Ok(true) }
            },
        )
        .await;
        drop(guard);
        let shown = shown.expect_err("a click 0.3 s after the question came up approves nothing");
        assert!(
            !sent.load(std::sync::atomic::Ordering::SeqCst),
            "nothing goes to the daemon"
        );
        assert!(
            shown.starts_with("Nothing was sent") && shown.contains("0.3 s"),
            "{shown}"
        );
        let text = log.text();
        assert!(
            text.contains("WARN") && text.contains("consent: a click arrived too soon"),
            "{text}"
        );
        assert!(
            text.contains(SESSION),
            "the line names the question: {text}"
        );

        let (_log, guard) = capture();
        let escape = answer_click(
            Some(SESSION),
            false,
            Some(Duration::ZERO),
            within,
            |_, _| {
                sent.store(true, std::sync::atomic::Ordering::SeqCst);
                async { Ok(true) }
            },
        )
        .await;
        drop(guard);
        assert!(
            escape.is_err(),
            "a Deny as the question comes up is held back too"
        );
        assert!(!sent.load(std::sync::atomic::Ordering::SeqCst));

        let (_log, guard) = capture();
        let taken = answer_click(
            Some(SESSION),
            true,
            Some(crate::panels::CONSENT_ARMING),
            within,
            |_, _| async { Ok(true) },
        )
        .await;
        drop(guard);
        assert_eq!(taken.as_deref(), Ok("approved"));
    }

    /// #3987 — the page's `shown` is a time only when it is a finite number
    /// at or above zero; anything else is not known, and the app's own show
    /// or raise of the window then decides alone.
    #[test]
    fn the_pages_shown_time_is_read_only_when_it_is_a_time() {
        assert_eq!(shown_for(Some(300.0)), Some(Duration::from_millis(300)));
        assert_eq!(shown_for(Some(0.0)), Some(Duration::ZERO));
        assert_eq!(shown_for(None), None);
        assert_eq!(shown_for(Some(-5.0)), None);
        assert_eq!(shown_for(Some(f64::NAN)), None);
        assert_eq!(shown_for(Some(f64::INFINITY)), None);
        assert_eq!(shown_for(Some(f64::MAX)), None, "too large for a time");
    }

    /// The refresh ledger's count for the page's read of the questions.
    fn consent_pending_failures() -> u32 {
        REFRESH_LEDGER
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .streaks
            .get(CONSENT_PENDING_SURFACE)
            .map_or(0, |s| s.failures)
    }

    /// #3873 — the page's read of the questions. An empty list clears the
    /// question the page shows; a read that FAILED is an error the page keeps
    /// its question on, and it is in the log. On 0.4.221 a failed read was an
    /// empty list: the page let go of the question while it stayed on screen,
    /// and a click on it was dropped. A daemon that is not running is quiet,
    /// as on every other surface.
    #[test]
    fn a_failed_read_of_the_questions_is_an_error_and_in_the_log() {
        assert_eq!(pending_answer(Ok(Vec::new())), Ok(Vec::new()));
        let before = consent_pending_failures();
        let closed = std::io::Error::other("localapi: connection closed before a response");
        let shown = pending_answer(Err(("consent_pending", closed)))
            .expect_err("a failed read is not 'no question'");
        assert!(shown.starts_with("consent_pending: "), "{shown}");
        assert_eq!(
            consent_pending_failures(),
            before + 1,
            "in the refresh ledger"
        );
        let gone = std::io::Error::new(std::io::ErrorKind::NotFound, "no LocalAPI socket");
        assert!(pending_answer(Err(("connect", gone))).is_err());
        assert_eq!(
            consent_pending_failures(),
            before + 1,
            "a daemon that is not running is not a failure"
        );
        assert_eq!(pending_answer(Ok(Vec::new())), Ok(Vec::new()));
        assert_eq!(
            consent_pending_failures(),
            0,
            "a read that worked ends the streak"
        );
    }

    /// The text of the function `head` starts in a page's script, to its
    /// closing brace at the IIFE's indentation (two spaces). Line ends are
    /// `\n` whatever the checkout wrote.
    fn js_function(src: &str, head: &str) -> String {
        let src = src.replace("\r\n", "\n");
        let start = src
            .find(head)
            .unwrap_or_else(|| panic!("no `{head}` in the page"));
        let end = src[start..]
            .find("\n  }\n")
            .unwrap_or_else(|| panic!("`{head}` has no end"));
        src[start..start + end].to_string()
    }

    /// A page's own limit on an answer (`PAGE_LIMIT_MS`), in milliseconds.
    fn page_limit_ms(js: &str) -> u64 {
        const DECL: &str = "const PAGE_LIMIT_MS = ";
        let at = js.find(DECL).expect("the page has no limit of its own");
        js[at + DECL.len()..]
            .split(|c: char| !c.is_ascii_digit())
            .next()
            .and_then(|n| n.parse().ok())
            .expect("PAGE_LIMIT_MS is a number")
    }

    /// #3873 — the prompt window sends every Approve and Deny to the app,
    /// which logs it, and never drops one without a word: nothing returns
    /// before it sends; its buttons are off only while there is no question,
    /// an answer is on its way or this window answered it; and the status
    /// line, its own element, says which. On 0.4.221 `decide()` returned
    /// silently while `busy`, and its "Approving…" and "Failed: …" went into
    /// the countdown, which repaints every second.
    #[test]
    fn the_prompt_sends_every_click_and_says_why_its_buttons_are_off() {
        let html = include_str!("front/panel-consent.html");
        let js = include_str!("front/panel-consent.js");
        let decide = js_function(js, "async function decide(");
        let sends = decide.find("invoke(").expect("decide() sends nothing");
        assert!(
            !decide[..sends].contains("return"),
            "decide() returns before it sends: {decide}"
        );
        assert!(
            html.contains(r#"id="p-status""#),
            "no status line of its own"
        );
        assert!(
            !decide.contains("p-countdown"),
            "decide() writes into the countdown: {decide}"
        );
        assert!(decide.contains("setStatus("), "{decide}");
        let paint = js_function(js, "function paintButtons(");
        assert!(
            paint.contains("!active || sending || answered === active"),
            "{paint}"
        );
        assert!(
            js.contains("e.key === 'Escape' && !$('p-deny').disabled"),
            "Escape acts as the Deny button does"
        );
        // The page's own limit covers the app's: it fires only when the app
        // itself never answers.
        assert!(decide.contains("PAGE_LIMIT_MS"), "{decide}");
        assert!(Duration::from_millis(page_limit_ms(js)) > CONSENT_ANSWER_WITHIN);
    }

    /// #3873 — the prompt keeps the question it shows when a read of the
    /// questions fails, and clears it on an empty list only.
    #[test]
    fn the_prompt_keeps_its_question_on_a_failed_read() {
        let js = include_str!("front/panel-consent.js");
        let poll = js_function(js, "async function poll(");
        let caught = poll.find("catch (_) {").expect("a failed read is caught");
        let block = &poll[caught..caught + poll[caught..].find("\n    }").expect("its end")];
        assert!(
            !block.contains("clear(") && !block.contains("active = null"),
            "a failed read lets go of the question: {block}"
        );
        assert!(
            poll.contains("pending.length === 0") && poll.contains("clear()"),
            "{poll}"
        );
    }

    /// #3873 — the main window's fallback modal sends every click too, with
    /// the same limit of its own.
    #[test]
    fn the_fallback_modal_sends_every_click_too() {
        let js = include_str!("front/consent.js");
        let decide = js_function(js, "async function decide(");
        let sends = decide.find("invoke(").expect("decide() sends nothing");
        assert!(
            !decide[..sends].contains("return"),
            "decide() returns before it sends: {decide}"
        );
        assert!(
            decide.contains("paintButtons()") && decide.contains("PAGE_LIMIT_MS"),
            "{decide}"
        );
        assert_eq!(
            page_limit_ms(js),
            page_limit_ms(include_str!("front/panel-consent.js"))
        );
    }

    /// #3987 — each page tells the app, with every click, how long the
    /// question under the pointer has been shown, and that time starts again
    /// only when the question changes: it is set where a new question is
    /// put up and nowhere else, which happens only once the question shown
    /// is gone. The app raises the prompt only for a question it has not
    /// seen. A poll that changes nothing arms nothing again, or a person
    /// could never click.
    #[test]
    fn a_poll_that_changes_nothing_does_not_arm_the_question_again() {
        let flat = |src: &str| src.split_whitespace().collect::<String>();
        for (page, js, put_up, guard) in [
            (
                "panel-consent.js",
                include_str!("front/panel-consent.js"),
                "function render(",
                "if(!active||!pending.some((p)=>p.session_id===active))render(pending[0])",
            ),
            (
                "consent.js",
                include_str!("front/consent.js"),
                "function show(",
                "if(!activeSession||!pending.some((p)=>p.session_id===activeSession)){show(pending[0])}",
            ),
        ] {
            assert_eq!(
                js.matches("shownAt = performance.now()").count(),
                1,
                "{page}: the time a question is shown is set in one place"
            );
            let body = js_function(js, put_up);
            assert!(
                body.contains("shownAt = performance.now()"),
                "{page}: {body}"
            );
            let call = put_up.trim_start_matches("function ");
            assert_eq!(
                js.matches(call).count(),
                2,
                "{page}: `{call}` is defined and called once"
            );
            let poll = js_function(js, "async function poll(");
            assert!(flat(&poll).contains(guard), "{page}: {poll}");
            let decide = js_function(js, "async function decide(");
            assert!(
                flat(&decide).contains("{session,shown:Math.round(performance.now()-shownAt)}"),
                "{page}: {decide}"
            );
        }
        let main = flat(include_str!("main.rs"));
        assert!(
            main.contains("letshow_prompt=self.questions.difference(&seen).next().is_some();")
                && main.contains("ifchange.show_prompt{panels::show_consent(&app);"),
            "the app raises the prompt only for a question it has not seen"
        );
    }

    /// #3998 — a click while the device service is stopped says so. In the
    /// 0.4.224 Linux lab, `systemctl stop roomlerd` with a question up and
    /// an Approve gave "Could not reach the device service: Permission denied
    /// (os error 13)": the system socket's words, the last endpoint tried,
    /// while the person's own endpoint was gone.
    #[tokio::test]
    async fn a_click_with_the_service_stopped_says_it_is_not_running() {
        let (log, _guard) = capture();
        let shown = answer_click(
            Some(SESSION),
            true,
            None,
            Duration::from_secs(5),
            |_, _| async {
                Err(AskError::Connect(proven(
                    std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "Permission denied (os error 13)",
                    ),
                    true,
                )))
            },
        )
        .await
        .expect_err("nothing was sent");
        assert_eq!(
            shown,
            "Could not reach the device service: it is not running."
        );
        let text = log.text();
        assert!(
            text.contains("device service not running") && !text.contains("Permission denied"),
            "{text}"
        );
    }

    /// #3998 — the banner page's read of the sessions: a list, or, for a
    /// read that failed, an error the page keeps its words on. Until #3998
    /// a failed read was an empty list, and the banner read "Being viewed"
    /// with no name and a Disconnect that ended nothing.
    #[test]
    fn a_failed_read_of_the_sessions_is_an_error() {
        let live = vec![roomler_localapi::RcSessionInfo {
            session_id: SESSION.into(),
            ..Default::default()
        }];
        assert_eq!(sessions_answer(Ok(live.clone())), Ok(live));
        assert_eq!(sessions_answer(Ok(Vec::new())), Ok(Vec::new()));
        let closed = std::io::Error::other("localapi: connection closed before a response");
        let shown = sessions_answer(Err(("rc_sessions", closed)))
            .expect_err("a failed read is not 'no session'");
        assert!(shown.starts_with("rc_sessions: "), "{shown}");
        let gone = std::io::Error::new(std::io::ErrorKind::NotFound, "no LocalAPI socket");
        assert!(sessions_answer(Err(("connect", gone))).is_err());
    }

    /// #3998 — the banner keeps its words when a read of the sessions fails,
    /// and paints only an answer.
    #[test]
    fn the_banner_keeps_its_words_on_a_failed_read() {
        let js = include_str!("front/panel-viewing.js");
        let poll = js_function(js, "async function poll(");
        let caught = poll.find("catch (_) {").expect("a failed read is caught");
        let block = &poll[caught..caught + poll[caught..].find("\n    }").expect("its end")];
        assert!(
            !block.contains("sessions =") && !block.contains("paint("),
            "a failed read changes the banner's words: {block}"
        );
        assert!(poll.contains("paint()"), "{poll}");
    }

    /// #4019 — a refresh that fails or recovers moves no row of the device
    /// list. The stale-data line (`dv-grid-error`, "Showing data from 1 min
    /// ago — …") and the status line (`dv-grid-status`) sat in the flow right
    /// above the table, so showing one moved every row down by its height
    /// while a person aimed at one: in the 0.4.225 lab two "View screen"
    /// clicks landed on row padding. Both now sit in one slot above the
    /// table whose height is fixed, shown or not, and the page shows and
    /// hides the lines in it, never the slot.
    #[test]
    fn a_note_above_the_device_list_moves_no_row() {
        let html = include_str!("front/index.html").replace("\r\n", "\n");
        let css = include_str!("front/styles.css").replace("\r\n", "\n");
        let js = include_str!("front/devices.js").replace("\r\n", "\n");
        // The slot, never `hidden`, holds both lines, above the table.
        let open = html
            .find(r#"<div id="dv-notes" class="dv-notes">"#)
            .expect("the list's notes have no slot");
        let close = open + html[open..].find("</div>").expect("the slot's end");
        let slot = &html[open..close];
        for line in [r#"<p id="dv-grid-status""#, r#"<p id="dv-grid-error""#] {
            assert_eq!(html.matches(line).count(), 1, "{line}");
            assert!(slot.contains(line), "{line} is not in the slot: {slot}");
        }
        assert!(
            close
                < html
                    .find(r#"<table id="dv-grid""#)
                    .expect("the device list"),
            "the slot is not above the list"
        );
        // Its height is fixed, and what does not fit in it is cut.
        let start = css.find("\n.dv-notes {").expect("no rule for the slot");
        let rule = &css[start..start + css[start..].find('}').expect("the rule's end")];
        for decl in ["height: 32px;", "overflow: hidden;"] {
            assert!(rule.contains(decl), "{decl}: {rule}");
        }
        assert!(
            !rule.contains("min-height") && !rule.contains("max-height"),
            "{rule}"
        );
        // The page shows and hides the lines, never the slot.
        assert_eq!(js.matches("$('dv-notes')").count(), 1, "{js}");
        assert!(js.contains("$('dv-notes').classList.toggle('both', !!note && !!warn);"));
    }

    /// #4020 — with the device service stopped on a Linux system install or
    /// a Mac, a connect fails with the system socket's `PermissionDenied`
    /// while the person's own endpoint is gone, and the Overview read that as
    /// a failure: an `Error` chip and "Could not read …" on its encoders and
    /// files cards (0.4.225 lab). Through `connect_service` ([`proven`]) it is
    /// no service: the device view and both cards answer
    /// `daemon_unreachable`, which the cards word "Offline". Where the own
    /// endpoint is there, the same error stays a failure in its own words.
    #[tokio::test]
    async fn a_stopped_service_reads_not_running_on_the_overview() {
        let denied = || {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Permission denied (os error 13)",
            )
        };
        let stopped = || -> std::io::Result<localapi::Client> { Err(proven(denied(), true)) };
        let view = device_view(stopped()).await;
        assert!(!view.available);
        assert_eq!(view.reason.as_deref(), Some("daemon_unreachable"));
        let caps = encoder_caps_from(stopped()).await;
        assert!(!caps.available);
        assert_eq!(caps.reason.as_deref(), Some("daemon_unreachable"));
        let files = files_dir_view_from(stopped()).await;
        assert!(!files.available);
        assert_eq!(files.reason.as_deref(), Some("daemon_unreachable"));
        // The own endpoint is there. (Not the encoders card: its failures
        // count in the refresh ledger, which
        // `a_person_socket_refusal_is_root_only_and_no_answer_stays_a_failure`
        // counts while the tests run in parallel.)
        let there = || -> std::io::Result<localapi::Client> { Err(proven(denied(), false)) };
        let view = device_view(there()).await;
        assert_eq!(view.reason.as_deref(), Some("connect_error"));
        let reason = files_dir_view_from(there()).await.reason.unwrap();
        assert!(
            reason.starts_with("connect: Permission denied")
                && reason.ends_with("[PermissionDenied]"),
            "{reason}"
        );
    }

    /// #1363 — the Overview's DNS line is `DnsStatus::health`'s words, the
    /// ones `roomler status` prints. The app sends them and the page paints
    /// them; it used to work the state out of the raw fields itself, and said
    /// `active` from three attempts.
    #[test]
    fn the_dns_line_is_the_words_roomler_status_prints() {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let with_dns = |dns: &str| -> NodeStatus {
            serde_json::from_str(&format!(
                r#"{{"node_id":"n","name":"w11","version":"0.4.228","mode":"service",
                    "connected":true,"dns":{dns}}}"#
            ))
            .expect("a NodeStatus the daemon could send")
        };
        let policy_managed = with_dns(&format!(
            r#"{{"magic_domain":"myorg.roomler.net","resolver_bound":true,
                 "os_steer_active":true,"upstream":"1.1.1.1:53","answer_aaaa":true,
                 "probe":{{"outcome":"unanswered","at_ms":{},
                           "reason":"nrpt_policy_managed"}}}}"#,
            now_ms - 5_000
        ));
        let line = dns_health_line(&policy_managed);
        assert_eq!(
            line.as_deref(),
            Some(
                "the OS does not reach the resolver: the NRPT rule is written but not in \
                 effect, because the NRPT is policy-managed on this host"
            )
        );
        assert_eq!(
            line,
            policy_managed
                .dns
                .as_ref()
                .map(|d| d.health(now_ms).one_line()),
            "the same words as `roomler status`"
        );
        // An older daemon measures nothing: never `active`.
        let older = with_dns(
            r#"{"magic_domain":"myorg.roomler.net","resolver_bound":true,
                "os_steer_active":true,"upstream":"1.1.1.1:53","answer_aaaa":true}"#,
        );
        assert_eq!(
            dns_health_line(&older).as_deref(),
            Some("steered, not measured (older daemon)")
        );
        assert_eq!(dns_health_line(&daemon_status("n", None)), None);
        // The page paints the app's words and has none of its own left.
        let js = include_str!("front/overview.js");
        assert!(js.contains("paintDns(st.dns, dv.dns_health);"), "{js}");
        for own in ["resolver DOWN", "OS steer failed", "steered but bypassed"] {
            assert!(!js.contains(own), "{own}");
        }
    }

    /// #4020 — every connect of this app whose error is read goes through
    /// `connect_service`, so a stopped service reads "not running" on every
    /// OS and every page. A connect stays plain only where nothing reads its
    /// error, each listed here with what a failed one leads to.
    #[test]
    fn only_a_connect_nobody_reads_stays_plain() {
        // Each with what a failed connect leads to.
        const PLAIN: &[(&str, &str)] = &[
            ("commands.rs", "connect_service"),     // the proof itself
            ("commands.rs", "daemon_node_status"),  // no answer: the file's word stands
            ("commands.rs", "cmd_config_entries"),  // the root half on a Mac, else the file
            ("commands.rs", "cmd_config_set"),      // the root half on a Mac, else the file
            ("commands.rs", "cmd_pick_files_dir"),  // the picker opens with no start folder
            ("commands.rs", "cmd_tail_log"),        // the log file, read directly
            ("commands.rs", "cmd_set_device_name"), // the file, written directly
            ("tray.rs", "spawn_keep_busy_watch"),   // the item reads off, disabled
            ("first_run.rs", "daemon_has_something_to_show"), // the tour, as always
            ("first_run.rs", "device_autostart_switch"), // the switch counts as on
        ];
        let call = concat!("localapi::", "connect()");
        let mut plain: Vec<(&str, String)> = Vec::new();
        for (file, src) in [
            ("commands.rs", include_str!("commands.rs")),
            ("desktop_log.rs", include_str!("desktop_log.rs")),
            ("editor.rs", include_str!("editor.rs")),
            ("first_run.rs", include_str!("first_run.rs")),
            ("main.rs", include_str!("main.rs")),
            ("panels.rs", include_str!("panels.rs")),
            ("pin.rs", include_str!("pin.rs")),
            ("tray.rs", include_str!("tray.rs")),
        ] {
            let src = src.replace("\r\n", "\n");
            let code = src
                .split("\n#[cfg(test)]\nmod tests {")
                .next()
                .unwrap_or("");
            // The function each line is in: the last `fn` line above it.
            let mut within = String::new();
            for line in code.lines().map(str::trim_start) {
                if line.starts_with("//") {
                    continue;
                }
                if let Some((head, rest)) = line.split_once("fn ")
                    && head
                        .split_whitespace()
                        .all(|w| w.starts_with("pub") || matches!(w, "async" | "const" | "unsafe"))
                {
                    within = rest
                        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .next()
                        .unwrap_or("")
                        .to_string();
                }
                if line.contains(call) {
                    plain.push((file, within.clone()));
                }
            }
        }
        plain.sort();
        plain.dedup();
        let mut want: Vec<(&str, String)> = PLAIN
            .iter()
            .map(|(file, within)| (*file, within.to_string()))
            .collect();
        want.sort();
        assert_eq!(
            plain, want,
            "a plain connect whose error is read: it goes through connect_service (#4020)"
        );
    }

    /// #4020 — the device service holds an enrollment its person cannot read:
    /// with no service that names it, the status says so, and the pages read
    /// it as the service being offline, never as "Not enrolled" with a set-up
    /// offer. In the 0.4.226 lab a Linux system install with its service
    /// stopped read "Not enrolled … Set up this device", and a one-row Mac
    /// whose person socket to the root daemon was cut for 5 s read "Not
    /// enrolled yet … Enroll this device…". A host with no such config is
    /// still offered set-up.
    mod enrollment {
        use super::*;

        /// The device service, as `probe_service_state` reads it.
        fn service(kind: &str, running: bool) -> (String, bool) {
            (kind.to_string(), running)
        }

        /// A per-user install's own config: it holds the enrollment.
        fn enrolled_file() -> AgentConfig {
            let mut cfg = AgentConfig::for_person_with_no_enrollment("host").expect("a config");
            cfg.server_url = "https://file.example".to_string();
            cfg.agent_token = "token".to_string();
            cfg.agent_id = "from-file".to_string();
            cfg.tenant_id = "tenant-from-file".to_string();
            cfg
        }

        /// A one-row Mac's person file (FR-43 P3a): settings, no enrollment.
        fn person_file_without_enrollment() -> AgentConfig {
            AgentConfig::for_person_with_no_enrollment("mac").expect("a config")
        }

        /// A look the rule must not take: this person's own config is the
        /// service's, so nothing else holds an enrollment for it.
        fn not_asked(at: HeldAt) -> ServiceConfig {
            panic!("{at:?} was looked for, where the person's own config is the service's")
        }

        /// What a one-row Mac's screen worker answers when the root half did
        /// not answer it (`person_socket::with_machine_identity(own, None)`):
        /// its own blank node and tenant, not connected, no orgs.
        fn a_missed_answer() -> NodeStatus {
            serde_json::from_str(
                r#"{"node_id":"","name":"mac","version":"0.4.226","mode":"service",
                    "privileged":false,"connected":false}"#,
            )
            .expect("a NodeStatus the worker could send")
        }

        /// Cell 1 — an enrolled system install with its service stopped: its
        /// config is there and this person may not read it, and no service
        /// answers. Not known, and the service is not running.
        #[test]
        fn an_enrolled_system_install_with_its_service_stopped_is_not_known() {
            // Linux: `/etc/roomler/config.toml`, `0600` in a `0755` folder
            // (There), or in a folder closed to the person (Closed).
            for found in [ServiceConfig::There, ServiceConfig::Closed] {
                let mut r = status_report_from(
                    Platform::Linux,
                    service("systemDaemon", false),
                    None,
                    |at| {
                        assert_eq!(at, HeldAt::RootConfig);
                        found
                    },
                );
                take_daemon_word(&mut r, None);
                assert!(!r.enrolled, "{found:?}");
                assert!(r.enrollment_unknown, "{found:?}: there, unread, no service");
                assert!(!r.service_running, "the card's words are 'not running'");
            }
            // Windows: the machine-wide service stopped, its config in the
            // folder only SYSTEM and Administrators open.
            let mut r = status_report_from(
                Platform::Windows,
                service("scmService", false),
                None,
                |at| {
                    assert_eq!(at, HeldAt::MachineGlobal);
                    ServiceConfig::Closed
                },
            );
            take_daemon_word(&mut r, None);
            assert!(!r.enrolled && r.enrollment_unknown);
        }

        /// Cell 2, THE TRAP — a system install never enrolled: its service is
        /// registered and not running (a daemon with no config exits), and no
        /// config is there. "Not enrolled", and set-up is offered, whatever the
        /// service's state.
        #[test]
        fn a_system_install_never_enrolled_still_reads_not_enrolled() {
            let dir = tempfile::tempdir().expect("a temp dir");
            let none = dir.path().join("config.toml");
            for (platform, kind) in [
                (Platform::Linux, "systemDaemon"),
                (Platform::Windows, "scmService"),
            ] {
                for running in [false, true] {
                    let mut r = status_report_from(platform, service(kind, running), None, |_| {
                        ServiceConfig::of(&none)
                    });
                    take_daemon_word(&mut r, None);
                    assert!(!r.enrolled, "{platform:?} running={running}");
                    assert!(
                        !r.enrollment_unknown,
                        "{platform:?} running={running}: no config is not enrolled"
                    );
                }
            }
            // A Mac whose root half holds nothing: the person's file alone.
            let mut r = status_report_from(
                Platform::Mac,
                service("systemDaemon", false),
                Some(person_file_without_enrollment()),
                |_| ServiceConfig::of(&none),
            );
            take_daemon_word(&mut r, None);
            assert!(!r.enrolled && !r.enrollment_unknown);
        }

        /// Cell 3 — a per-user install, not enrolled: "Not enrolled", as
        /// before. Its enrollment is its person's own file, so no service
        /// config is looked for, not even a machine-wide copy left behind.
        #[test]
        fn a_per_user_install_not_enrolled_reads_not_enrolled_as_before() {
            for (platform, kind) in [
                (Platform::Windows, "scheduledTask"),
                (Platform::Linux, "scheduledTask"),
                (Platform::Mac, "scheduledTask"),
                (Platform::Windows, "none"),
                (Platform::Linux, "none"),
                (Platform::Mac, "none"),
                // A Mac with a root half alone: no person file, so its
                // per-user half is still offered set-up.
                (Platform::Mac, "systemDaemon"),
            ] {
                let mut r = status_report_from(platform, service(kind, false), None, not_asked);
                take_daemon_word(&mut r, None);
                assert!(!r.enrolled, "{platform:?} {kind}");
                assert!(!r.enrollment_unknown, "{platform:?} {kind}");
            }
        }

        /// Cell 4 — the service runs and names the device: "Enrolled", as
        /// before, over every file. A config this person reads that holds the
        /// enrollment is "Enrolled" too, and nothing else is looked for.
        #[test]
        fn a_service_that_answers_reads_enrolled_as_before() {
            let named = daemon_status("6ab7a24f352abff7547c5062", Some("6a975e17971e2d55ddcdedb2"));
            for (platform, kind, own) in [
                (Platform::Linux, "systemDaemon", None),
                (Platform::Windows, "scmService", None),
                (
                    Platform::Mac,
                    "systemDaemon",
                    Some(person_file_without_enrollment()),
                ),
            ] {
                let mut r = status_report_from(platform, service(kind, true), own, |_| {
                    ServiceConfig::There
                });
                assert!(
                    r.enrollment_unknown,
                    "{platform:?}: the files alone cannot say"
                );
                take_daemon_word(&mut r, Some(&named));
                assert!(r.enrolled, "{platform:?}");
                assert!(!r.enrollment_unknown, "{platform:?}");
                assert_eq!(r.agent_id.as_deref(), Some("6ab7a24f352abff7547c5062"));
            }
            let r = status_report_from(
                Platform::Linux,
                service("systemDaemon", false),
                Some(enrolled_file()),
                not_asked,
            );
            assert!(r.enrolled && !r.enrollment_unknown);
            assert_eq!(r.agent_id.as_deref(), Some("from-file"));
        }

        /// Cell 5 — a one-row Mac: the person's file holds no enrollment, the
        /// root half's config is there, and the daemon misses one answer (the
        /// 0.4.226 lab's 5 s cut) or is stopped. Not known: never "Not
        /// enrolled", and no enroll offer. What tells the companion it is on a
        /// one-row Mac is the person's file with no enrollment beside the root
        /// half's config, read afresh on every poll, so nothing is remembered:
        /// the next answer that names the device ends it, and so does an
        /// un-enrollment, which takes the root half's config away.
        #[test]
        fn a_one_row_mac_that_misses_an_answer_is_not_offered_to_enroll() {
            let held = |at: HeldAt| {
                assert_eq!(at, HeldAt::RootConfig);
                ServiceConfig::There
            };
            // The root half runs, and its worker missed an answer.
            let mut r = status_report_from(
                Platform::Mac,
                service("systemDaemon", true),
                Some(person_file_without_enrollment()),
                held,
            );
            take_daemon_word(&mut r, Some(&a_missed_answer()));
            assert!(!r.enrolled);
            assert!(
                r.enrollment_unknown,
                "a missed answer is not 'Not enrolled'"
            );
            // The root half stopped: no answer at all.
            let mut r = status_report_from(
                Platform::Mac,
                service("systemDaemon", false),
                Some(person_file_without_enrollment()),
                held,
            );
            take_daemon_word(&mut r, None);
            assert!(!r.enrolled && r.enrollment_unknown);
            // The next answer names the device.
            take_daemon_word(
                &mut r,
                Some(&daemon_status(
                    "6ab7a24f352abff7547c5062",
                    Some("6a975e17971e2d55ddcdedb2"),
                )),
            );
            assert!(r.enrolled && !r.enrollment_unknown);
            // Un-enrolled: the root half's config is gone (an uninstall).
            let mut r = status_report_from(
                Platform::Mac,
                service("systemDaemon", false),
                Some(person_file_without_enrollment()),
                |_| ServiceConfig::Absent,
            );
            take_daemon_word(&mut r, None);
            assert!(
                !r.enrolled && !r.enrollment_unknown,
                "an un-enrollment shows"
            );
        }

        /// The look itself: a `stat`, never a read, and nothing in the log on
        /// a poll. On Linux and a Mac a file this process may not read is
        /// there, and a folder closed to it does not say.
        #[test]
        fn a_stat_tells_a_config_there_from_none_and_logs_nothing() {
            let dir = tempfile::tempdir().expect("a temp dir");
            let path = dir.path().join("config.toml");
            let (log, guard) = capture();
            assert_eq!(ServiceConfig::of(&path), ServiceConfig::Absent);
            std::fs::write(&path, "agent_token = \"secret\"\n").expect("the file");
            assert_eq!(ServiceConfig::of(&path), ServiceConfig::There);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = |p: &Path, m: u32| {
                    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).expect("a mode")
                };
                if process_is_root() {
                    eprintln!("as root every mode reads: the unreadable cases are skipped");
                } else {
                    // Cell 1's file: `0600` and root's, here `0000` and this process's.
                    mode(&path, 0o000);
                    assert_eq!(
                        std::fs::read(&path).map_err(|e| e.kind()).err(),
                        Some(std::io::ErrorKind::PermissionDenied)
                    );
                    assert_eq!(ServiceConfig::of(&path), ServiceConfig::There);
                    mode(&path, 0o600);
                    // A folder closed to its person: there or not, it does not say.
                    let closed = dir.path().join("closed");
                    std::fs::create_dir(&closed).expect("the folder");
                    std::fs::write(closed.join("config.toml"), "").expect("the file");
                    mode(&closed, 0o000);
                    assert_eq!(
                        ServiceConfig::of(&closed.join("config.toml")),
                        ServiceConfig::Closed
                    );
                    assert_eq!(
                        ServiceConfig::of(&closed.join("none.toml")),
                        ServiceConfig::Closed
                    );
                    mode(&closed, 0o700);
                }
            }
            // This build's own rule, over the real file: there, unread, and no
            // service answering.
            let (kind, own) = match Platform::HERE {
                Platform::Windows => ("scmService", None),
                Platform::Linux => ("systemDaemon", None),
                Platform::Mac => ("systemDaemon", Some(person_file_without_enrollment())),
            };
            let mut r = status_report_from(Platform::HERE, service(kind, false), own, |_| {
                ServiceConfig::of(&path)
            });
            take_daemon_word(&mut r, None);
            drop(guard);
            assert!(!r.enrolled && r.enrollment_unknown);
            let text = log.text();
            assert!(!text.contains("WARN") && !text.contains("ERROR"), "{text}");
        }

        /// The rule names this build's own platform, and on Linux the root
        /// config is the packaged unit's.
        #[test]
        fn the_root_config_is_the_root_daemons() {
            #[cfg(windows)]
            assert_eq!(Platform::HERE, Platform::Windows);
            #[cfg(target_os = "macos")]
            assert_eq!(Platform::HERE, Platform::Mac);
            #[cfg(target_os = "linux")]
            assert_eq!(Platform::HERE, Platform::Linux);
            #[cfg(target_os = "linux")]
            assert_eq!(
                Path::new(ROOT_CONFIG),
                roomler_node_core::appdirs::system_config_path()
            );
            assert_eq!(HeldAt::RootConfig.path(), Some(PathBuf::from(ROOT_CONFIG)));
            #[cfg(windows)]
            assert_eq!(
                HeldAt::MachineGlobal.path(),
                Some(config::machine_global_config_path())
            );
            #[cfg(not(windows))]
            assert_eq!(HeldAt::MachineGlobal.path(), None);
        }

        /// The pages: an unknown enrollment reads "Offline" with the encoders
        /// and files cards' "The device service is not running.", and offers
        /// no set-up anywhere: no "Not enrolled" banner on the Overview, no
        /// Onboarding spotlight, no "Enroll this device…" on the Welcome, and
        /// an Onboarding form that waits. A host that is not enrolled keeps
        /// all of them.
        #[test]
        fn the_pages_read_an_unknown_enrollment_as_offline_with_no_setup_offer() {
            let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
            let html = flat(include_str!("front/index.html"));
            let overview = flat(include_str!("front/overview.js"));
            let app = flat(include_str!("front/app.js"));
            let welcome = flat(include_str!("front/welcome.js"));
            let onboarding = flat(include_str!("front/onboarding.js"));
            for id in [
                r#"id="ov-enrolled-note""#,
                r#"id="wl-dev-unknown""#,
                r#"id="onboard-unknown-note""#,
            ] {
                assert_eq!(html.matches(id).count(), 1, "{id}");
            }
            for line in [
                "const unknown = !s.enrolled && !!s.enrollment_unknown;",
                "if (s.enrolled || unknown) hide($('ov-not-enrolled')); else show($('ov-not-enrolled'));",
                "chip.textContent = unknown ? 'Offline' : s.enrolled ? 'Enrolled' : 'Not enrolled';",
                "const note = $('ov-enrolled-note');",
                "note.textContent = !unknown ? '' : s.service_running ? 'The device service did not answer.' : 'The device service is not running.';",
                "note.hidden = !unknown;",
            ] {
                assert!(overview.contains(line), "overview.js: {line}");
            }
            assert!(
                app.contains(
                    "onboardNav.classList.toggle('nav-onboard', !s.enrolled && !s.enrollment_unknown);"
                ),
                "app.js"
            );
            for line in [
                "const unknown = !enrolled && !!(s && s.enrollment_unknown);",
                "el('wl-dev-unenrolled').hidden = enrolled || unknown || !s;",
                "el('wl-dev-unknown').hidden = !unknown;",
            ] {
                assert!(welcome.contains(line), "welcome.js: {line}");
            }
            for line in [
                "enrollmentUnknown = !enrolledMode && !!s.enrollment_unknown;",
                "btn.disabled = submitting || enrollmentUnknown;",
                "if (unknownNote) unknownNote.hidden = !enrollmentUnknown;",
                "if (enrollmentUnknown || submitting) return;",
                "submitting = false; btn.disabled = enrollmentUnknown;",
            ] {
                assert!(onboarding.contains(line), "onboarding.js: {line}");
            }
            assert!(
                !onboarding.contains("btn.disabled = false;"),
                "a finished click leaves the form as the status says"
            );
        }
    }

    /// FR-133 — the companion calls the daemon `roomlerd`, "the daemon" or the
    /// device it runs on, never an agent. The front is static HTML and JS the
    /// app embeds as it is, so the files are the surface a person reads; every
    /// one of them is read, a file added later included. The Rust half is the
    /// text the app hands the page (an error a tooltip shows, a menu, a notice).
    mod says_roomlerd {
        use std::path::Path;

        /// `agent` or `agents`, any case, with no letter, digit or `_` on either
        /// side: `agent_id` and `agent_version` are wire fields, not the word.
        fn says_agent(text: &str) -> bool {
            let lower = text.to_ascii_lowercase();
            let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            lower.match_indices("agent").any(|(at, _)| {
                let after = &lower[at + 5..];
                let after = after.strip_prefix('s').unwrap_or(after);
                !word(lower[..at].chars().next_back()) && !word(after.chars().next())
            })
        }

        /// Every quoted string in `js`, outside comments, each `${…}` taken out
        /// (a template's interpolation is code). Rough, but the front holds no
        /// quote inside a regex literal.
        fn js_strings(js: &str) -> Vec<String> {
            let b = js.as_bytes();
            let (mut out, mut i) = (Vec::new(), 0);
            while i < b.len() {
                match b[i] {
                    b'/' if b.get(i + 1) == Some(&b'/') => {
                        i = js[i..].find('\n').map_or(b.len(), |n| i + n);
                    }
                    b'/' if b.get(i + 1) == Some(&b'*') => {
                        i = js[i + 2..].find("*/").map_or(b.len(), |n| i + n + 4);
                    }
                    quote @ (b'"' | b'\'' | b'`') => {
                        let start = i + 1;
                        i += 1;
                        while i < b.len() && b[i] != quote {
                            i += if b[i] == b'\\' { 2 } else { 1 };
                        }
                        let mut shown = String::new();
                        let mut rest = &js[start..i.min(b.len())];
                        while let Some(at) = rest.find("${") {
                            shown.push_str(&rest[..at]);
                            rest = rest[at..].split_once('}').map_or("", |(_, r)| r);
                        }
                        shown.push_str(rest);
                        out.push(shown);
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            out
        }

        /// What a person meets in `html`: the text between tags, and what an
        /// element shows or speaks (`placeholder`, `title`, `aria-label`, `alt`).
        /// Comments, scripts and styles are not shown.
        fn html_words(html: &str) -> Vec<String> {
            let mut out = Vec::new();
            let mut rest = html;
            while !rest.is_empty() {
                if let Some(after) = rest.strip_prefix("<!--") {
                    rest = after.split_once("-->").map_or("", |(_, r)| r);
                } else if let Some(tag) = rest.strip_prefix('<') {
                    let (inside, after) = tag.split_once('>').unwrap_or((tag, ""));
                    for name in ["placeholder", "title", "aria-label", "alt"] {
                        let at = format!(" {name}=\"");
                        if let Some((_, value)) = inside.split_once(at.as_str()) {
                            out.push(value.split('"').next().unwrap_or("").to_string());
                        }
                    }
                    rest = after;
                    let name = inside.split_whitespace().next().unwrap_or("");
                    if name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style") {
                        let close = format!("</{}", name.to_ascii_lowercase());
                        rest = rest.find(&close).map_or("", |n| &rest[n..]);
                    }
                } else {
                    let next = rest.find('<').unwrap_or(rest.len());
                    out.push(rest[..next].to_string());
                    rest = &rest[next..];
                }
            }
            out
        }

        /// Every string literal in `code` (comments skipped), and whether a log
        /// macro (`trace!` … `error!`) holds it: a log line is engineering text,
        /// not this FR's. The same lexer as the daemon's `notice_text_tests.rs`.
        fn literals(code: &str) -> Vec<(&str, bool)> {
            const LOG: [&str; 5] = ["trace!", "debug!", "info!", "warn!", "error!"];
            let b = code.as_bytes();
            let (mut out, mut i, mut depth, mut log_at) = (Vec::new(), 0, 0usize, None);
            while i < b.len() {
                match b[i] {
                    b'/' if b.get(i + 1) == Some(&b'/') => {
                        i = code[i..].find('\n').map_or(b.len(), |n| i + n);
                    }
                    b'/' if b.get(i + 1) == Some(&b'*') => {
                        i = code[i + 2..].find("*/").map_or(b.len(), |n| i + n + 4);
                    }
                    b'(' | b'[' | b'{' => {
                        if log_at.is_none() && LOG.iter().any(|m| code[..i].ends_with(m)) {
                            log_at = Some(depth);
                        }
                        depth += 1;
                        i += 1;
                    }
                    b')' | b']' | b'}' => {
                        depth = depth.saturating_sub(1);
                        if log_at == Some(depth) {
                            log_at = None;
                        }
                        i += 1;
                    }
                    // A char literal (`'"'`, `'\''`) or a lifetime (`'a`).
                    b'\'' => {
                        if b.get(i + 1) == Some(&b'\\') {
                            i = code[i + 3..].find('\'').map_or(b.len(), |n| i + n + 4);
                        } else {
                            let c = code[i + 1..].chars().next().map_or(1, char::len_utf8);
                            i += if b.get(i + 1 + c) == Some(&b'\'') {
                                c + 2
                            } else {
                                1
                            };
                        }
                    }
                    // A raw string: `r"…"`, `r#"…"#`.
                    b'r' if matches!(b.get(i + 1), Some(b'"' | b'#'))
                        && !(i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) =>
                    {
                        let hashes = code[i + 1..].bytes().take_while(|&c| c == b'#').count();
                        let open = i + 1 + hashes;
                        if b.get(open) != Some(&b'"') {
                            i += 1;
                            continue;
                        }
                        let close = format!("\"{}", "#".repeat(hashes));
                        let end = code[open + 1..]
                            .find(&close)
                            .map_or(b.len(), |n| open + 1 + n);
                        out.push((&code[open + 1..end], log_at.is_some()));
                        i = end + close.len();
                    }
                    b'"' => {
                        let start = i + 1;
                        i += 1;
                        while i < b.len() && b[i] != b'"' {
                            i += if b[i] == b'\\' { 2 } else { 1 };
                        }
                        out.push((&code[start..i.min(b.len())], log_at.is_some()));
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            out
        }

        /// The files of `dir` that end in one of `exts`, each with its text.
        fn files(dir: &Path, exts: &[&str]) -> Vec<(String, String)> {
            let mut out: Vec<(String, String)> = std::fs::read_dir(dir)
                .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
                .map(|entry| entry.unwrap().path())
                .filter(|p| exts.iter().any(|x| p.extension().is_some_and(|e| e == *x)))
                .map(|p| {
                    let name = p.file_name().unwrap().to_string_lossy().into_owned();
                    let text = std::fs::read_to_string(&p).unwrap().replace("\r\n", "\n");
                    (name, text)
                })
                .collect();
            out.sort();
            out
        }

        #[test]
        fn the_pages_never_call_the_daemon_an_agent() {
            let front = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/front");
            let pages = files(&front, &["html", "js"]);
            let found = pages.iter().any(|(name, _)| name == "index.html");
            assert!(found, "no index.html in {}", front.display());
            let mut said = Vec::new();
            for (name, text) in &pages {
                let words = if name.ends_with(".html") {
                    html_words(text)
                } else {
                    // A string with no space is a key, a kind or an id
                    // (`kind === 'agent'`), not a sentence.
                    js_strings(text)
                        .into_iter()
                        .filter(|s| s.contains(' '))
                        .collect()
                };
                for shown in words.into_iter().filter(|w| says_agent(w)) {
                    said.push(format!("{name}: {}", shown.trim()));
                }
            }
            assert!(said.is_empty(), "the companion says agent: {said:#?}");
        }

        #[test]
        fn the_text_the_app_hands_the_page_never_says_agent() {
            let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
            let mut said = Vec::new();
            for (name, text) in files(&src, &["rs"]) {
                let code = text
                    .split("\n#[cfg(test)]\nmod tests {")
                    .next()
                    .unwrap_or("");
                for (lit, log) in literals(code) {
                    if !log && lit.contains(' ') && says_agent(lit) {
                        said.push(format!("{name}: {lit}"));
                    }
                }
            }
            assert!(
                said.is_empty(),
                "the companion's Rust says agent: {said:#?}"
            );
        }

        /// The readers themselves, on the shapes they have to get right.
        #[test]
        fn the_readers_read_what_a_person_sees() {
            assert!(says_agent("enter its agent id") && says_agent("Agents:"));
            assert!(!says_agent("agent_id") && !says_agent("useragent") && !says_agent(""));
            let js = "// 'a comment'\nconst a = `${x} is the agent`; f('two words', \"x\");";
            assert_eq!(js_strings(js), [" is the agent", "two words", "x"]);
            let html = "<!-- agent --><p title=\"a b\">Hi <b>there</b></p>\
                        <script>var s = 'agent';</script><input placeholder=\"24-hex id\">";
            let words: Vec<String> = html_words(html)
                .into_iter()
                .filter(|w| !w.trim().is_empty())
                .collect();
            assert_eq!(words, ["a b", "Hi ", "there", "24-hex id"]);
            let rust = "let c = '\"'; fn f<'a>() {} warn!(\"a log\"); bail!(\"an error\");";
            assert_eq!(literals(rust), [("a log", true), ("an error", false)]);
        }
    }
}
