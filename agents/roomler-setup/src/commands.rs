// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Tauri invoke handlers for the unified setup wizard.
//!
//! 22 handlers — the union of the two legacy wizards' surfaces, the
//! diagnostics pair (FR-102), the pairing four (FR-129 A3), the two
//! of the Linux/macOS daemon install (FR-129 B1), #3116's elevation probe
//! and the elevated relaunch pair (FR-129 C3) behind ONE command
//! vocabulary. Each handler returns `Result<T, String>` (or a
//! plain value) so Tauri marshals errors as rejected promises the SPA
//! renders verbatim. The raw enrollment token NEVER flows back from any
//! command — only parsed metadata (H5, inherited from both legacy
//! wizards); a paired token never reaches the webview at all.
//!
//! All payload structs serialise camelCase so the SPA binds
//! `view.expiresAtUnix` / `report.principalId` etc. without a
//! translation layer.

use std::sync::atomic::Ordering;

use serde::{Deserialize, Serialize};

use crate::role::{Layout, Role};

// ─── Probing / status ─────────────────────────────────────────────────────────

/// Output of `cmd_detect_install`: BOTH product probes in one round
/// trip, so the Welcome step renders the daemon and tunnel detection
/// summaries from a single invoke.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectResult {
    pub agent: AgentDetect,
    pub tunnel: TunnelDetect,
}

/// Daemon probe half. Mirrors the legacy agent wizard's `DetectResult`
/// fields — flat string discriminator for JS consumption — plus the
/// `supported` flag the unified SPA uses to hide the daemon role cards, and
/// (FR-129 B1) what this OS implements and what the server allows.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDetect {
    /// Whether a daemon card may be shown at all. Windows: always. Linux
    /// and macOS (FR-129 B1): this OS implements a daemon role AND the
    /// server named to `cmd_detect_install` offers it on this OS
    /// ([`Self::daemon_offered`]) — anything else is `false`.
    pub supported: bool,
    /// `"clean" | "peruser" | "permachine" | "ambiguous"`. On Linux and
    /// macOS `permachine` is the system (root) daemon's enrollment, and
    /// `peruser` the person's own.
    pub kind: String,
    /// perUser version when present, else None.
    pub peruser_version: Option<String>,
    /// perMachine version when present, else None.
    pub permachine_version: Option<String>,
    /// Whether the host has BOTH flavours installed — should never
    /// happen post-rc.18 but is surfaced explicitly so the wizard
    /// can refuse to proceed until the operator cleans up.
    pub ambiguous: bool,
    /// `windows` · `linux` · `macos` · `other`: which card copy to show.
    pub os: String,
    /// The daemon roles this OS implements, in card order
    /// ([`crate::role::daemon_roles`]); the SPA hides every other daemon card.
    pub daemon_roles: Vec<Role>,
    /// The server whose daemon switch for this OS `supported` reflects, on
    /// Linux and macOS; `None` on Windows, where no server is asked.
    pub features_server: Option<String>,
    /// That server's daemon switch for this OS (FR-129 B1-s2,
    /// [`crate::features::SetupFeatures::daemon_offered`]):
    /// `wizard_linux_daemon` on Linux, `wizard_macos_daemon` on macOS, each
    /// OR the `wizard_unix_daemon` a server from before the split sends.
    /// `false` for anything but a JSON `true`, and on Windows, where no
    /// server is asked.
    pub daemon_offered: bool,
    /// FR-129 C — that server said something ([`crate::features::Asked`]).
    /// `false` means nobody could say, and the page keeps asking; `true` on
    /// Windows, where no server is asked.
    pub features_answered: bool,
    /// FR-129 C — what this run narrows the cards to, for the page's note
    /// ([`crate::role::RoleLimit`]); `daemon_roles` is already narrowed.
    pub role_limit: crate::role::RoleLimit,
    /// FR-129 C — the tunnel card may be shown: not to an elevated wizard on
    /// another account, where it would land in that account's profile.
    pub tunnel_offered: bool,
    /// FR-129 C1 — the role the Welcome page preselects
    /// ([`crate::role::default_role`]): the background service on a machine
    /// with nothing installed, an existing install's own flavour otherwise.
    /// `null` = no preselection (the person picks).
    pub default_role: Option<Role>,
    /// FR-141 P3 — this Mac is one row already, in the words the Welcome
    /// page shows ([`crate::reinstall_guard::stop`]): no device install goes
    /// on from it, and nothing is preselected. `None` off macOS, with the
    /// server's guard off, and whenever the root daemon could not say.
    pub one_row_stop: Option<String>,
    /// FR-141 P2 — the macOS daemon card with "Join the overlay network"
    /// ticked makes this Mac ONE device ([`crate::one_row_form`]): the server
    /// offers it, the Mac is enrolled nowhere, and the release knows it.
    /// `false` everywhere else, and on a Mac that is one row already.
    pub one_row_open: bool,
    /// FR-141 P2 — why that form is closed on this Mac, in the words the page
    /// shows beside the card ([`crate::one_row_form::Closed::note`]): `None`
    /// when it is open, or when nothing changes for the person (the server's
    /// switch is off, or this is not a Mac).
    pub one_row_note: Option<String>,
}

/// Tunnel-CLI probe half. Mirrors the legacy tunnel wizard's
/// `DetectResult` (config.toml probe at the platform-default path).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelDetect {
    pub installed: bool,
    /// When installed, the recorded machine_name from the
    /// config.toml. None for clean / unreadable.
    pub machine_name: Option<String>,
    /// When installed, the config.toml path (verbatim `display()`).
    pub config_path: Option<String>,
}

/// Probe the host: the registry (the daemon MSI flavours) on Windows, the
/// daemon binary and the two config paths on Linux and macOS, plus the
/// tunnel CLI's config path everywhere. `server` is the Server page's URL as
/// the SPA has it when the Welcome page loads (its persisted or default
/// value): on Linux and macOS the daemon cards appear only when THAT server
/// offers the daemon on this OS (FR-129 B1, key design B.6; one switch per OS
/// since B1-s2), and the SPA asks again ([`cmd_setup_features`]) when the URL
/// changes. The orchestrator asks once more, for the chosen server, before
/// installing.
#[tauri::command(rename_all = "camelCase")]
pub async fn cmd_detect_install(server: Option<String>) -> Result<DetectResult, String> {
    let os = crate::role::HostOs::current();
    let tunnel = probe_tunnel_install();
    let agent = match os {
        crate::role::HostOs::Windows => detect_windows(os, tunnel.installed),
        _ => {
            let server = server
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(cmd_default_server_url);
            // FR-141 P3 — the root daemon's word on a one-row Mac, asked
            // beside the server (each bounded; off macOS it asks nothing).
            let (asked, one_row) = tokio::join!(
                crate::features::ask(&server),
                crate::reinstall_guard::one_row_here()
            );
            // FR-141 P2 — the one-row form on that answer: off macOS, or with
            // the switch off, it asks nothing more; the release last.
            let form = crate::one_row_form::read_here(
                &server,
                asked.features,
                crate::unix_daemon::kept_one_row(&server),
            )
            .await;
            detect_unix(
                os,
                &server,
                asked,
                tunnel.installed,
                one_row.as_ref(),
                &form,
            )
        }
    };
    Ok(DetectResult { agent, tunnel })
}

/// Windows: the MSI registry probe (`detect_existing_install`), what this run
/// narrows the cards to (FR-129 C), and (FR-129 C1) the role that makes the
/// default.
fn detect_windows(os: crate::role::HostOs, tunnel_installed: bool) -> AgentDetect {
    let mut d = detect_windows_install(os);
    d.role_limit = crate::launch::role_limit_here();
    d.tunnel_offered = d.role_limit != crate::role::RoleLimit::AnotherAccount;
    d.daemon_roles = crate::role::roles_open_here(os, d.role_limit);
    d.default_role = crate::role::default_role(
        &crate::role::WelcomeFacts {
            os,
            offered: &d.daemon_roles,
            kind: &d.kind,
            tunnel_offered: d.tunnel_offered,
            tunnel_installed,
            server_answered: true,
        },
        read_system_context_switch,
    );
    d
}

/// The MSI registry probe (`detect_existing_install`), unchanged.
fn detect_windows_install(os: crate::role::HostOs) -> AgentDetect {
    use roomlerd::install_detect::{ExistingInstall, detect_existing_install};
    let base = AgentDetect {
        supported: true,
        kind: "clean".to_string(),
        peruser_version: None,
        permachine_version: None,
        ambiguous: false,
        os: os.wire().to_string(),
        daemon_roles: crate::role::daemon_roles(os).to_vec(),
        features_server: None,
        daemon_offered: false,
        features_answered: true,
        role_limit: crate::role::RoleLimit::None,
        tunnel_offered: true,
        default_role: None,
        one_row_stop: None,
        one_row_open: false,
        one_row_note: None,
    };
    match detect_existing_install() {
        ExistingInstall::Clean => base,
        ExistingInstall::PerUser(info) => AgentDetect {
            kind: "peruser".to_string(),
            peruser_version: info.version,
            ..base
        },
        ExistingInstall::PerMachine(info) => AgentDetect {
            kind: "permachine".to_string(),
            permachine_version: info.version,
            ..base
        },
        ExistingInstall::Ambiguous {
            peruser,
            permachine,
        } => AgentDetect {
            kind: "ambiguous".to_string(),
            peruser_version: peruser.version,
            permachine_version: permachine.version,
            ambiguous: true,
            ..base
        },
    }
}

/// FR-129 C1 — the SystemContext switch of the installed service, read from
/// the `Roomler` service's SCM Environment block as the updater reads it
/// (`roomlerd::updater`, `preserve_system_context_property`). The service
/// key is readable without elevation. A read error is
/// [`crate::role::SystemContextSwitch::Unreadable`]: no preselection.
#[cfg(target_os = "windows")]
fn read_system_context_switch() -> crate::role::SystemContextSwitch {
    match roomlerd::win_service::environment::read_service_env_var("ROOMLERD_ENABLE_SYSTEM_SWAP") {
        Ok(value) => crate::role::system_context_switch(value.as_deref()),
        Err(e) => {
            tracing::warn!(
                error = %format!("{e:#}"),
                "could not read the service's SystemContext switch; no role is preselected"
            );
            crate::role::SystemContextSwitch::Unreadable
        }
    }
}

/// There is no SCM off Windows; `default_role` never asks there.
#[cfg(not(target_os = "windows"))]
fn read_system_context_switch() -> crate::role::SystemContextSwitch {
    crate::role::SystemContextSwitch::Unreadable
}

/// Linux and macOS (FR-129 B1): the daemon binary and the two enrollments,
/// and the server's switch for this OS — a card is shown only on its `true`.
/// FR-141 P3: `one_row` is the root daemon's word that this Mac is one row
/// already ([`crate::reinstall_guard::one_row_here`]). FR-141 P2: `form` is
/// whether a new one-row install is open here
/// ([`crate::one_row_form::read_here`]).
fn detect_unix(
    os: crate::role::HostOs,
    server: &str,
    asked: crate::features::Asked,
    tunnel_installed: bool,
    one_row: Option<&crate::reinstall_guard::OneRowMac>,
    form: &Result<(), crate::one_row_form::Closed>,
) -> AgentDetect {
    let d = crate::unix_daemon::detect(os);
    let roles = crate::role::daemon_roles(os);
    let offered = asked.features.daemon_offered(os);
    let one_row_stop =
        crate::reinstall_guard::stop(os, asked.features.reinstall_guard_on(), one_row, server);
    let kind = match (d.per_user_config, d.system_config) {
        (true, true) => "ambiguous",
        (true, false) => "peruser",
        (false, true) => "permachine",
        (false, false) => "clean",
    };
    let supported = !roles.is_empty() && offered;
    AgentDetect {
        supported,
        kind: kind.to_string(),
        peruser_version: d
            .per_user_config
            .then(|| d.daemon_version.clone())
            .flatten(),
        permachine_version: d.system_config.then(|| d.daemon_version.clone()).flatten(),
        // Two enrollments on a Linux box are two daemons, not an MSI
        // mix-up: said on the Welcome page, never a refusal.
        ambiguous: false,
        os: os.wire().to_string(),
        daemon_roles: roles.to_vec(),
        features_server: Some(server.to_string()),
        daemon_offered: offered,
        features_answered: asked.answered,
        role_limit: crate::role::RoleLimit::None,
        tunnel_offered: true,
        // FR-129 C1: the switch is Windows-only and never asked here.
        // FR-141 P3: a one-row Mac preselects nothing, not even the tunnel
        // client: the person reads the note and picks.
        default_role: if one_row_stop.is_some() {
            None
        } else {
            crate::role::default_role(
                &crate::role::WelcomeFacts {
                    os,
                    offered: if supported { roles } else { &[] },
                    kind,
                    tunnel_offered: true,
                    tunnel_installed,
                    server_answered: asked.answered,
                },
                read_system_context_switch,
            )
        },
        // FR-141 P2: a Mac that is one row already installs nothing, so no
        // form is open or explained there.
        one_row_open: one_row_stop.is_none() && form.is_ok(),
        one_row_note: closed_form_note(form, one_row),
        one_row_stop,
    }
}

/// FR-141 P2 — the closed form's note for the page, or `None`. Never to a Mac
/// whose root daemon says it is one row, the reinstall guard on or off: the
/// note speaks of a Mac with two rows or a person's row, and such a Mac hears
/// P3's stop instead (or, with the guard off, nothing new).
fn closed_form_note(
    form: &Result<(), crate::one_row_form::Closed>,
    one_row: Option<&crate::reinstall_guard::OneRowMac>,
) -> Option<String> {
    if one_row.is_some() {
        return None;
    }
    form.as_ref()
        .err()
        .and_then(crate::one_row_form::Closed::note)
}

/// FR-129 B1 — the server's switches, for the Server page: when the URL
/// changes, the SPA asks here whether the daemon role it holds is still
/// offered there, on this OS (B1-s2: `daemonOffered`, the per-OS rule applied
/// here, not in the page). Never cached; anything but a JSON `true` is
/// `false`. FR-141 P2: and whether that server's one-row form is open on
/// this Mac, with the note when it is closed, as `cmd_detect_install` says.
#[tauri::command]
pub async fn cmd_setup_features(server: String) -> crate::features::FeaturesView {
    let asked = crate::features::ask(&server).await;
    let form = crate::one_row_form::read_here(
        &server,
        asked.features,
        crate::unix_daemon::kept_one_row(&server),
    )
    .await;
    // As on the Welcome page; the root daemon is asked only when there is a
    // note to hold back.
    let one_row = match &form {
        Err(closed) if closed.note().is_some() => crate::reinstall_guard::one_row_here().await,
        _ => None,
    };
    crate::features::FeaturesView {
        one_row_open: form.is_ok(),
        one_row_note: closed_form_note(&form, one_row.as_ref()),
        ..asked.view(crate::role::HostOs::current())
    }
}

/// FR-129 B1 — the terminal fallback's "I've run it": the privileged half
/// could not be prompted for, the SPA showed the command, and the person
/// says it ran. Wakes the waiting pipeline, which then checks.
#[tauri::command]
pub fn cmd_privileged_half_done() -> Result<(), String> {
    crate::unix_daemon::confirm_fire()
}

/// #3116 — must the pre-logon service role run from an elevated wizard here?
/// The Welcome page asks before a token is pasted or paired: on a reinstall a
/// limited wizard cannot write that role's config. `false` off Windows.
#[tauri::command]
pub fn cmd_system_context_needs_elevation() -> bool {
    crate::orchestrator_agent::system_context_needs_elevation()
}

// ─── FR-129 C3: the elevated relaunch ────────────────────────────────────────

/// What `cmd_launch_options` answers: what this run was started with
/// ([`crate::launch::LaunchArgs`]), for the Welcome page. An elevated
/// relaunch carries the role the limited copy had picked, which the SPA
/// preselects over the detected default.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchView {
    pub role: Option<Role>,
    pub server: Option<String>,
    /// Started by "Restart as administrator" (it carried `--after-elevation`).
    pub relaunched: bool,
}

/// FR-129 C — the same rule as the Welcome cards, at the points no card stands
/// in front of: a run resumed on the Token page, or a role that reached Rust
/// any other way. Before a pairing is asked for and before a token is spent.
fn refuse_a_role_this_run_cannot_install(role: Role) -> Result<(), String> {
    use crate::role::RoleLimit;
    let limit = crate::launch::role_limit_here();
    if crate::role::role_open_here(crate::role::HostOs::current(), role, limit) {
        return Ok(());
    }
    Err(match limit {
        RoleLimit::AnotherAccount => {
            "This window runs as the administrator who approved the prompt, so it can only \
             install the background service for the whole computer. Close it and start Roomler \
             Setup again to install anything for your own account."
        }
        _ => {
            "This computer's policy refuses administrator prompts for your account, so this \
             role cannot be installed from it. Pick \"this user only\", or ask your administrator."
        }
    }
    .to_string())
}

/// FR-129 C3 — this run's own command line, parsed and validated.
#[tauri::command]
pub fn cmd_launch_options() -> LaunchView {
    let args = crate::launch::LaunchArgs::from_env();
    LaunchView {
        role: args.role,
        server: args.server,
        relaunched: args.after_elevation.is_some(),
    }
}

/// What "Restart as administrator" came to.
#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum RelaunchView {
    /// The elevated copy started; this one is exiting.
    Started,
    /// The person declined the UAC prompt: nothing changed.
    Cancelled,
    /// It could not be started; the text says why.
    Failed { message: String },
}

/// FR-129 C3 — start this wizard again as administrator (one UAC prompt),
/// handing it `role` and the Server page's `server`, and exit once it has
/// started. The Welcome page offers it where #3116's note says an elevated
/// wizard is needed — before any token exists, so nothing secret is on the
/// command line. No other path elevates the wizard itself: a fresh install
/// still gets the MSI's own UAC prompt.
#[tauri::command(rename_all = "camelCase")]
pub async fn cmd_relaunch_elevated(
    app: tauri::AppHandle,
    role: Role,
    server: Option<String>,
) -> RelaunchView {
    if crate::INSTALL_IN_PROGRESS.load(Ordering::SeqCst) {
        return RelaunchView::Failed {
            message: "An install is running; let it finish or cancel it first.".to_string(),
        };
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            return RelaunchView::Failed {
                message: format!("Roomler Setup could not find its own file ({e})."),
            };
        }
    };
    let session_data = crate::launch::local_app_data();
    let args = crate::launch::relaunch_args(
        role,
        server.as_deref(),
        &cmd_default_server_url(),
        session_data.as_deref().and_then(std::path::Path::to_str),
        std::process::id(),
    );
    // The prompt blocks its caller until the person answers; off the async
    // workers, so the window keeps painting meanwhile.
    let started = tauri::async_runtime::spawn_blocking(move || {
        wizard_shared::elevation::run_elevated(&exe, &args)
    })
    .await;
    use wizard_shared::elevation::ElevationError;
    match started {
        Ok(Ok(pid)) => {
            tracing::info!(pid, "started the elevated wizard; this one exits");
            crate::unix_daemon::clear_kept();
            app.exit(0);
            RelaunchView::Started
        }
        Ok(Err(ElevationError::Cancelled)) => RelaunchView::Cancelled,
        Ok(Err(ElevationError::Failed(message))) => RelaunchView::Failed { message },
        Err(e) => RelaunchView::Failed {
            message: format!("The administrator start did not complete ({e})."),
        },
    }
}

/// The legacy tunnel wizard's config.toml probe: find the config (FR-159
/// D6: the platform-default path, else on Windows the old place it is
/// moved from, moving nothing), read + TOML-parse best-effort for the
/// machine_name.
fn probe_tunnel_install() -> TunnelDetect {
    let Some(path) = roomler_cli::config::found_config_path() else {
        return TunnelDetect {
            installed: false,
            machine_name: None,
            config_path: None,
        };
    };
    let machine_name = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| toml::from_str::<roomler_cli::config::TunnelConfig>(&s).ok())
        .map(|c| c.machine_name);
    TunnelDetect {
        installed: true,
        machine_name,
        config_path: Some(path.display().to_string()),
    }
}

/// Hostname (no domain) — the wizard pre-fills the device-name input
/// with this so the operator usually just hits Enter. Falls back to
/// `"roomler-device"` if the OS won't yield a name (rare).
#[tauri::command]
pub fn cmd_default_device_name() -> String {
    gethostname::gethostname()
        .into_string()
        .unwrap_or_else(|_| "roomler-device".to_string())
}

/// Production roomler.ai URL. Operators usually leave this as-is;
/// staging / on-prem deployments edit it.
#[tauri::command]
pub fn cmd_default_server_url() -> String {
    "https://roomler.ai".to_string()
}

// ─── Token introspection ─────────────────────────────────────────────────────

/// Parsed view of an enrollment token. NEVER carries the raw token
/// bytes back (H5). The Roomler server's enrollment JWTs carry the
/// discriminant in a custom `token_type` claim (snake_case, e.g.
/// `"tunnel_enrollment"`) and NO `aud` claim — `audience` stays None
/// for them; the SPA renders `token_type` in the info card.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenValidation {
    pub issuer: Option<String>,
    pub audience: Option<String>,
    pub subject: Option<String>,
    pub jti: Option<String>,
    pub expires_at_unix: Option<i64>,
    /// #3523 — the verdict on `exp`, judged on the server's clock when the
    /// wizard holds a reading of it ([`judge_expiry`]).
    pub expiry: TokenExpiry,
    /// #3523 — this device's clock minus the server's, in seconds, when the
    /// wizard holds a reading of the server's (positive: this device is ahead).
    pub clock_offset_secs: Option<i64>,
    /// Server-emitted `token_type` claim via
    /// `wizard_shared::token_peek`.
    pub token_type: Option<String>,
    /// `Some(token_type == "tunnel_enrollment")` ONLY when the
    /// operator picked the tunnel-client role — catches "wrong token
    /// copied" mistakes (a device's token from Devices → Enroll → Device
    /// pasted instead of a Tunnel client one) before
    /// the POST. `None` for daemon roles / no role: daemon tokens are
    /// not gated client-side, same as the legacy agent wizard.
    pub audience_matches: Option<bool>,
    /// FR-104 — the token may also anchor the device it enrolls. `Some(true)`
    /// = it will, for this role (a Windows machine-wide install: the wizard
    /// then asks for a second administrator prompt); `Some(false)` = it could,
    /// but this role has no SYSTEM service to anchor; `None` = a plain token.
    pub will_anchor: Option<bool>,
}

/// #3523 — what a token's `exp` comes to on the Token step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TokenExpiry {
    /// Not expired by the clock the wizard trusts.
    Valid,
    /// Expired by the server's clock, or carrying no `exp`: the step blocks.
    Expired,
    /// Expired by this device's clock only: the server's clock reads it
    /// valid, or could not be read. The step warns and lets the person go on;
    /// the server checks the token at enrollment.
    DeviceClockOnly,
}

/// #3523 — the Token step's judgement of `view`'s `exp`. `server_now` is the
/// server's clock when the wizard holds a reading of it
/// ([`crate::server_clock`]), `device_now` this device's. This device's clock
/// alone never makes a token [`TokenExpiry::Expired`]: a fresh enrollment
/// token lives 10 minutes, and a device clock that runs ahead refused tokens
/// the server would accept. A token with no `exp` blocks, as it always did.
pub fn judge_expiry(
    view: &roomlerd::jwt_introspect::JwtView,
    device_now: i64,
    server_now: Option<i64>,
) -> TokenExpiry {
    use roomlerd::jwt_introspect::is_likely_expired;
    if view.expires_at_unix.is_none() {
        return TokenExpiry::Expired;
    }
    match server_now {
        Some(now) if is_likely_expired(view, now) => TokenExpiry::Expired,
        _ if is_likely_expired(view, device_now) => TokenExpiry::DeviceClockOnly,
        _ => TokenExpiry::Valid,
    }
}

/// Introspect a JWT WITHOUT verifying the signature (the wizard has
/// no signing key; the server re-verifies on every enrollment POST).
/// Used by the Token step to show "Issuer / Token type / Expires in
/// N min" before the operator hits Continue.
///
/// `rename_all = "camelCase"` so the JS arg keys bind 1:1 (see
/// `cmd_install` for the field repro that motivates the attribute).
#[tauri::command(rename_all = "camelCase")]
pub async fn cmd_validate_token(
    token: String,
    role: Option<Role>,
    server: Option<String>,
) -> Result<TokenValidation, String> {
    let view = roomlerd::jwt_introspect::parse_unverified(&token).map_err(|e| e.to_string())?;
    // #3523 — `exp` is the server's time, so it is judged on the server's
    // clock: the reading the Token page's own setup-features request took,
    // else a new one. `None` when the server cannot say.
    let server_now = match server.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(server) => crate::server_clock::read(server).await,
        None => None,
    };
    let device_now = crate::server_clock::device_now();
    Ok(token_validation(&token, view, role, device_now, server_now))
}

/// [`cmd_validate_token`] once both clocks are known: this device's, and the
/// server's when the wizard could read it.
fn token_validation(
    token: &str,
    view: roomlerd::jwt_introspect::JwtView,
    role: Option<Role>,
    device_now: i64,
    server_now: Option<i64>,
) -> TokenValidation {
    let token_type = wizard_shared::token_peek::parse_token_type(token);
    let audience_matches = match role {
        Some(Role::TunnelClient) => Some(token_type.as_deref() == Some("tunnel_enrollment")),
        _ => None,
    };
    let will_anchor = wizard_shared::token_peek::parse_anchor_claim(token)
        .then(|| role.is_some_and(crate::orchestrator_agent::role_anchors));
    TokenValidation {
        expiry: judge_expiry(&view, device_now, server_now),
        clock_offset_secs: server_now.map(|now| device_now - now),
        audience_matches,
        will_anchor,
        issuer: view.issuer,
        audience: view.audience,
        token_type,
        subject: view.subject,
        jti: view.jti,
        expires_at_unix: view.expires_at_unix,
    }
}

// ─── Wizard state persistence ────────────────────────────────────────────────

/// Load the wizard's persisted state. Returns `Default` (= Welcome
/// step, empty fields) when no state file exists or it's corrupt;
/// the wizard's UI always has SOMETHING to render. Token is never
/// in the state — see `wizard_shared::wizard_state` docs.
#[tauri::command]
pub fn cmd_load_state() -> Result<wizard_shared::wizard_state::WizardState, String> {
    let path = wizard_shared::wizard_state::default_state_path().map_err(|e| e.to_string())?;
    Ok(wizard_shared::wizard_state::load(&path))
}

/// Persist wizard state. Called on every form-blur from the SPA so
/// a forced kill mid-flow resumes cleanly on the next launch.
#[tauri::command]
pub fn cmd_save_state(state: wizard_shared::wizard_state::WizardState) -> Result<(), String> {
    let path = wizard_shared::wizard_state::default_state_path().map_err(|e| e.to_string())?;
    wizard_shared::wizard_state::save(&path, &state).map_err(|e| e.to_string())
}

// ─── Install execution ───────────────────────────────────────────────────────

/// Output of a successful `cmd_install`, whichever orchestrator ran.
/// Surfaced on the Done step. `principal_kind` is `"agent"` or
/// `"tunnel_client"`; the trailing `Option` fields are per-role
/// extras (flavour for daemon roles; binary/PATH details for
/// whichever pipeline delivered a CLI; config path for both).
///
/// P4b (role→action composition): daemon MSIs carry the `roomler`
/// CLI, so daemon roles now also populate `binary_path` /
/// `path_updated` and set `cli_included` from a post-install
/// existence check (`Some(false)` = an old pre-P4b MSI was served —
/// the SPA then doesn't promise a CLI that wasn't delivered).
/// `None` for the tunnel role, where the CLI *is* the install.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoneReport {
    pub principal_kind: String,
    pub principal_id: String,
    pub tenant_id: String,
    pub tag: String,
    pub role: Role,
    pub flavour: Option<String>,
    pub binary_path: Option<String>,
    pub config_path: Option<String>,
    pub path_updated: Option<bool>,
    pub shortcut_created: Option<bool>,
    pub cli_included: Option<bool>,
    /// GAP-A/P6: daemon roles place the `roomler-desktop` GUI
    /// companion beside the daemon (it isn't in the MSI). `Some(true)`
    /// placed, `Some(false)` best-effort failure / no server asset,
    /// `None` for the tunnel role + non-Windows.
    pub desktop_installed: Option<bool>,
    /// FR-104 — the device was anchored for SYSTEM exec in this install:
    /// `Some(true)` anchored, `Some(false)` the step ran and did not (the
    /// administrator prompt was declined, or the anchor failed; the Done
    /// page then shows the manual command), `None` it did not apply (a plain
    /// token, a per-user or tunnel install, non-Windows).
    pub anchored: Option<bool>,
    /// FR-129 B2 — the macOS root half this install enrolled beside the
    /// person's device: its own device row, the one that owns the overlay.
    /// `None` everywhere else.
    pub root_half: Option<RootHalfReport>,
    /// #3590 — the warnings the install raised, in the order they came: the
    /// Done page lists them.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// FR-141 P2 — the install made this Mac ONE device: the principal is
    /// root's service, which runs its screen sharing, remote control and
    /// private network. `false` everywhere else.
    #[serde(default)]
    pub one_row: bool,
}

/// FR-129 B2 — the device the macOS root half enrolled as, for the Done page.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RootHalfReport {
    pub principal_id: String,
    pub tenant_id: String,
    /// Its device name (`<name>-daemon`).
    pub name: String,
    /// `/etc/roomler/config.toml` — root's, 0600.
    pub config_path: String,
}

/// Drive the full install pipeline end-to-end for the picked role:
/// daemon roles route to [`crate::orchestrator_agent`] (preflight →
/// resolve → download → verify → spawn MSI → wait/decode → enroll),
/// the tunnel-client role to [`crate::orchestrator_tunnel`]
/// (preflight → resolve → download → verify → extract → integrate →
/// enroll). Progress streams over the Tauri `ipc::Channel`; every
/// event is also pushed into the replay log so a late-attaching SPA
/// listener catches up via [`cmd_install_progress_replay`]. The
/// statics + replay log reset on entry inside the orchestrators
/// (legacy semantics preserved: reset on cmd_install entry).
///
/// `rename_all = "camelCase"` because the JS SPA calls this with
/// `deviceName` / `onEvent` arg keys; Tauri 2's default is
/// snake_case which would silently leave `device_name` empty + the
/// channel null. Field repro 2026-05-15 (rc.29): operator's
/// perMachine install ran end-to-end but the Done page rendered
/// blank because the Channel was null + the orchestrator received
/// `device_name = ""`.
///
/// FR-129 A3 — `usePaired: true` installs with the token the pairing
/// delivered ([`crate::pairing::PairStore::tokens_for`]) instead of the
/// pasted one; the SPA then passes `token: ""`. Everything from the
/// orchestrators on is the same call with the same token argument — a
/// paired token is an ordinary single-use enrollment token. The session
/// is cleared only when the install SUCCEEDS, so a Retry after a failure
/// before the enroll reads the same token again. Absent or `false` is the
/// pasted path, byte for byte as before.
///
/// FR-129 B2 — on macOS the daemon role with the private-network box ticked
/// also installs the ROOT HALF, a second device with a token of its own: the
/// pairing's second token, or on the pasted path `rootToken`, the second
/// token the person pasted (required then, and never the first one again).
///
/// FR-141 P2 — the one-row form is read again here, before anything is
/// spent ([`crate::one_row_form::layout_for`]): where it is open, the box
/// makes ONE device, with the one token as root's. `oneRow` is the form the
/// page showed: on the pasted path the page is the approval, so an install
/// whose fresh read differs is refused, as a pairing's layout refuses
/// another (`shown_form_holds`).
#[tauri::command(rename_all = "camelCase")]
#[allow(clippy::too_many_arguments)]
pub async fn cmd_install(
    role: Role,
    server: String,
    token: String,
    root_token: Option<String>,
    device_name: String,
    advanced: Option<crate::orchestrator_agent::AdvancedOptions>,
    use_paired: Option<bool>,
    one_row: Option<bool>,
    on_event: tauri::ipc::Channel<wizard_shared::progress::ProgressEvent>,
) -> Result<DoneReport, crate::failure::Failure> {
    refuse_a_role_this_run_cannot_install(role).map_err(refused_before_the_run)?;
    let store = crate::pairing::PairStore::global();
    let overlay_box = advanced.as_ref().and_then(|a| a.overlay_enabled);
    let layout = crate::one_row_form::layout_for(&server, role, overlay_box).await;
    shown_form_holds(use_paired.unwrap_or(false), one_row, layout)
        .map_err(refused_before_the_run)?;
    let (tokens, paired) =
        resolve_install_tokens(store, role, &server, token, root_token, use_paired, layout)
            .map_err(refused_before_the_run)?;
    let report = match role {
        Role::TunnelClient => {
            let token = tokens.into_device().map_err(refused_before_the_run)?;
            // Advanced options are daemon-config keys — the SPA hides the
            // section for this role; ignore whatever arrives.
            crate::orchestrator_tunnel::run_install(role, server, token, device_name, on_event)
                .await
        }
        // FR-129 B1 — the MSI pipeline on Windows; the embedded `install.sh`
        // halves on Linux and macOS (which refuse a role their OS does not
        // implement, and a server that does not allow it).
        Role::DaemonSystem | Role::DaemonUser | Role::DaemonMachine => {
            if crate::role::HostOs::current() == crate::role::HostOs::Windows {
                let token = tokens.into_device().map_err(refused_before_the_run)?;
                crate::orchestrator_agent::run_install(
                    role,
                    server,
                    token,
                    device_name,
                    advanced.unwrap_or_default(),
                    on_event,
                )
                .await
            } else {
                crate::orchestrator_unix::run_install(
                    role,
                    server,
                    tokens,
                    device_name,
                    advanced.unwrap_or_default(),
                    on_event,
                )
                .await
            }
        }
    };
    if paired && report.is_ok() {
        store.finish();
    }
    report
}

/// FR-141 P2 — on the pasted path the page is the approval: the form it
/// showed (`shown`, one device or not; `None` from a page that did not say)
/// must be the layout this install makes, read afresh. A paired install is
/// held by its pairing instead (rule 2, [`crate::pairing::PairStore::tokens_for`]).
fn shown_form_holds(paired: bool, shown: Option<bool>, layout: Layout) -> Result<(), String> {
    let makes_one = layout == Layout::OneRow;
    match shown {
        // Only a Mac's daemon with the box ticked has two forms to tell apart.
        Some(shown) if !paired && layout != Layout::Device && shown != makes_one => Err(format!(
            "This Mac's form changed since the page showed it: this install would make it {}, \
             and the page said {}. Nothing was installed, and no token was used: go back to the \
             first page, which reads this Mac again.",
            if makes_one {
                "one device"
            } else {
                "two devices"
            },
            if shown { "one" } else { "two" },
        )),
        _ => Ok(()),
    }
}

/// #3432 — `cmd_install` refused before any step ran (a role this run cannot
/// install, a token it cannot use): the preflight's failure, in the refusal's
/// own words, and the same line in the wizard's log.
fn refused_before_the_run(words: String) -> crate::failure::Failure {
    let failure = crate::failure::Failure::build(
        crate::steps::StepId::Preflight,
        roomler_ai_remote_control::setup_diagnostics::ErrorCode::Preflight,
        false,
        &crate::failure::Said(words).into(),
    );
    failure.log();
    failure
}

/// Which tokens `cmd_install` enrolls with: the pasted ones as given, or —
/// `use_paired` — the ones the pairing delivered for this role, server and
/// layout, cloned out of the store. [`Layout::TwoRows`] (FR-129 B2): the
/// install adds the macOS root half, which needs a second token — the
/// pairing's second, or the second one pasted. Returns the tokens and whether
/// they came from the pairing (so a success can close the session). A pasted
/// call never reads the store, so a pairing left behind cannot leak into a
/// paste.
fn resolve_install_tokens(
    store: &crate::pairing::PairStore,
    role: Role,
    server: &str,
    pasted: String,
    pasted_root: Option<String>,
    use_paired: Option<bool>,
    layout: Layout,
) -> Result<(crate::pairing::InstallTokens, bool), String> {
    use crate::pairing::InstallTokens;
    if use_paired.unwrap_or(false) {
        return Ok((store.tokens_for(role, server, layout)?, true));
    }
    let tokens = match layout {
        Layout::Device => InstallTokens::Device(pasted),
        // FR-141 P2, rule 3: the one pasted token is root's, as a paired one
        // is, so the paste makes the same one-row Mac; a second paste goes
        // nowhere (the one-row form shows no second field).
        Layout::OneRow => InstallTokens::OneRow { root: pasted },
        Layout::TwoRows => {
            let root = pasted_root
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                "the private network on a Mac is a second device with an enrollment token of its \
                 own: paste a second token, or untick \"Join the overlay network\" to install \
                 screen sharing only"
                    .to_string()
            })?;
            if root == pasted.trim() {
                return Err(
                    "the two tokens are the same token — each enrolls one device and works once, \
                     so the private network needs a second, different one"
                        .to_string(),
                );
            }
            InstallTokens::TwoRows {
                person: pasted,
                root,
            }
        }
    };
    Ok((tokens, false))
}

/// Pre-spawn cancel: flips the process-wide
/// [`crate::CANCEL_REQUESTED`] flag. The active orchestrator bails at
/// its next `check_cancel()` (and the download loop aborts between
/// chunks). No-op once msiexec is spawned — the SPA must surface the
/// "Force-kill" affordance instead.
#[tauri::command]
pub fn cmd_cancel_in_progress() -> Result<(), String> {
    crate::CANCEL_REQUESTED.store(true, Ordering::SeqCst);
    Ok(())
}

/// Force-kill the active msiexec process (daemon roles, Windows).
/// May leave Windows Installer in a partially-rolled-back state; the
/// SPA must show a confirmation dialog before invoking this.
/// Non-Windows returns `Err("not applicable …")`.
#[tauri::command]
pub fn cmd_force_kill_msi() -> Result<(), String> {
    crate::orchestrator_agent::force_kill_msi()
}

/// Snapshot of the ProgressEvent replay log. The SPA calls this on
/// first listener attach to fast-forward through any events emitted
/// before its `ipc::Channel` listener was wired up (H1 mitigation).
#[tauri::command]
pub fn cmd_install_progress_replay() -> Vec<wizard_shared::progress::ProgressEvent> {
    wizard_shared::progress::replay_log().snapshot()
}

// ─── FR-102 P3b: opt-in setup diagnostics ────────────────────────────────────

/// The Welcome page's "Send anonymous setup diagnostics" box, as the
/// operator set it. In memory for this process only — never part of
/// `cmd_save_state`, never read back from an earlier run. Unticking also
/// drops anything buffered while it was ticked
/// ([`crate::diagnostics::Diagnostics::set_opt_in`]).
#[tauri::command]
pub fn cmd_diagnostics_opt_in(enabled: bool) {
    crate::diagnostics::Diagnostics::global().set_opt_in(enabled);
}

/// A page boundary the SPA measured: `welcome` / `server` / `token` with
/// `ok` or `cancelled` and the time spent on the page. Buffered until the
/// server is known; dropped while the box is unticked. A spelling outside
/// the vocabulary is ignored, never an error — diagnostics must not be
/// able to fail the wizard.
#[tauri::command(rename_all = "camelCase")]
pub fn cmd_diagnostics_page(step: String, outcome: String, elapsed_ms: u64) {
    use roomler_ai_remote_control::setup_diagnostics::{Outcome, Step};
    if let (Some(step), Some(outcome)) = (Step::parse(&step), Outcome::parse(&outcome)) {
        crate::diagnostics::Diagnostics::global().page(step, outcome, elapsed_ms);
    }
}

/// Cleanly exit the wizard process. Wired to the Done page's Finish
/// button. JS `window.close()` in Tauri 2 is unreliable: depending on
/// the OS-window vs webview lifecycle, it can blank the webview but
/// leave the wizard process alive (the operator sees a white/gray
/// window with no controls — field repro 2026-05-16 on a Windows
/// field-test host post-SystemContext install). `AppHandle::exit(0)`
/// shuts the runtime down deterministically.
#[tauri::command]
pub fn cmd_exit_wizard(app: tauri::AppHandle) {
    // FR-129 B1 — an enrolled system-scope config kept for a Retry never
    // outlives the wizard: shredded before the process goes.
    crate::unix_daemon::clear_kept();
    app.exit(0);
}

// ─── FR-129 A3: device pairing ───────────────────────────────────────────────

/// What `cmd_pair_start` answers the SPA: the user code, the page to open,
/// and the clock — never the device code, which stays in
/// [`crate::pairing::PairStore`]. `unavailable` is the server's 404 (the
/// `[pairing] enabled = false` switch, or a server from before FR-129): the
/// SPA then hides the pairing action and shows the paste box alone.
#[derive(Debug, Clone, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PairStartView {
    Started {
        user_code: String,
        verification_uri: String,
        expires_in: u64,
        interval: u64,
        /// FR-141 P2 — the approval makes this Mac ONE device
        /// ([`Layout::OneRow`]), as this start read the form: the page's
        /// approval summary says what the pairing holds, not its own guess.
        one_row: bool,
    },
    Unavailable,
}

/// Open a pairing against `server` for `role`, named `device_name`. The
/// device code the server answers is held in the store; the SPA gets the
/// rest. A pairing already held is replaced (its token dropped) — a Start
/// again is this call.
///
/// `rootHalf` (FR-129 B2) is the private-network box as the SPA shows it:
/// on macOS the daemon role with it ticked adds the root half, so the
/// pairing asks for `halves: 2` — one approval, two tokens. Anywhere else it
/// changes nothing ([`crate::role::wants_root_half`]). FR-141 P2: with the
/// one-row form open on this Mac ([`crate::one_row_form::layout_for`], read
/// here) the ticked box makes ONE device instead, `halves: 1`, and the
/// pairing holds that layout for the install (rule 2).
///
/// The verification URI must be a web address: the wizard opens it with
/// the shell plugin, and a server that answered anything else is refused
/// here rather than handed to the OS.
#[tauri::command(rename_all = "camelCase")]
pub async fn cmd_pair_start(
    server: String,
    role: Role,
    device_name: String,
    root_half: Option<bool>,
) -> Result<PairStartView, String> {
    use roomlerd::pairing::{StartOutcome, StartRequest, host_arch, host_os};
    refuse_a_role_this_run_cannot_install(role)?;
    // FR-141 P3 — no approval for a row the install would refuse to make.
    if let Some(stop) = crate::reinstall_guard::stop_for(role, &server).await {
        return Err(stop);
    }
    let layout = crate::one_row_form::layout_for(&server, role, root_half).await;
    let request = StartRequest {
        machine_name: device_name,
        os: host_os(),
        arch: host_arch(),
        role: role.pair_role(),
        halves: layout.halves(),
        client: "wizard".to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
    };
    let outcome = roomlerd::pairing::start(&server, &request)
        .await
        .map_err(|e| format!("{e:#}"))?;
    let started = match outcome {
        StartOutcome::Unavailable => return Ok(PairStartView::Unavailable),
        StartOutcome::Started(s) => s,
    };
    if !is_web_address(&started.verification_uri) {
        return Err(
            "the server's pairing page is not a web address; paste a token instead".to_string(),
        );
    }
    let view = PairStartView::Started {
        user_code: started.user_code.clone(),
        verification_uri: started.verification_uri.clone(),
        expires_in: started.expires_in,
        interval: started.interval,
        one_row: layout == Layout::OneRow,
    };
    crate::pairing::PairStore::global().begin(server, role, layout, started);
    Ok(view)
}

/// One poll of the held pairing. The device code is copied out of the
/// store before the request and the answer applied after it — the lock is
/// never held across the await ([`crate::pairing`]). With no pairing held
/// the call refuses, which ends a loop that outlived its session.
///
/// `interval_secs` is what the SPA polled with; a `slow_down` or a 429
/// answers the next interval from it (never shorter), so the back-off
/// arithmetic lives — and is tested — on this side.
#[tauri::command(rename_all = "camelCase")]
pub async fn cmd_pair_poll(interval_secs: u64) -> Result<crate::pairing::PairPollView, String> {
    let store = crate::pairing::PairStore::global();
    let snapshot = store
        .snapshot()
        .ok_or_else(|| "no pairing in progress".to_string())?;
    let outcome = roomlerd::pairing::poll(&snapshot.server, &snapshot.device_code)
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok(store.apply_poll(snapshot.generation, outcome, interval_secs))
}

/// Open the held pairing's page in the default browser. The URL comes from
/// the store, never from the SPA, and carries no code (operator decision
/// 1): the person types the code the wizard shows.
#[tauri::command]
pub fn cmd_pair_open(app: tauri::AppHandle) -> Result<(), String> {
    let uri = crate::pairing::PairStore::global()
        .verification_uri()
        .ok_or_else(|| "no pairing in progress".to_string())?;
    open_in_browser(&app, &uri)
}

/// Forget the held pairing: its device code and any delivered token. The
/// Cancel on the approval card, Back, and a paste-path install call this.
/// There is nothing to tell the server — the row expires on its own.
#[tauri::command]
pub fn cmd_pair_cancel() {
    crate::pairing::PairStore::global().cancel();
}

/// `http://` or `https://` — the only schemes the wizard hands to the OS.
fn is_web_address(uri: &str) -> bool {
    let lower = uri.trim().to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://"))
        && lower.len() > "https://".len()
}

/// The default browser through the shell plugin, as the desktop companion
/// opens its links (`shell::open` is deprecated for tauri-plugin-opener,
/// but the shell plugin is already shipped and initialised here).
fn open_in_browser(app: &tauri::AppHandle, url: &str) -> Result<(), String> {
    // FR-129 C — an elevated wizard's token must not reach a browser.
    #[cfg(target_os = "windows")]
    if roomlerd::win_identity::process_is_elevated() {
        return crate::launch::open_through_the_shell(url)
            .map_err(|e| format!("opening the browser: {e}"));
    }
    #[allow(deprecated)]
    {
        use tauri_plugin_shell::ShellExt;
        app.shell()
            .open(url, None)
            .map_err(|e| format!("opening the browser: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FR-159 D1 — a tunnel client's id is bound to the computer name of the
    /// type this wizard pre-fills as a device's name, read by agent-core
    /// through `GetComputerNameExW` as the `gethostname` crate reads it here.
    /// Never printed: the name is this machine's, and a CI log is public.
    #[cfg(windows)]
    #[test]
    fn the_id_binds_the_computer_name_this_wizard_prefills() {
        let prefilled = gethostname::gethostname().into_string().ok();
        let bound = roomler_node_core::machine::read_windows_facts()
            .computer_name
            .ok();
        assert!(prefilled.is_some(), "the wizard reads no name here");
        assert!(bound == prefilled, "the two reads name the computer apart");
    }

    /// FR-141 P2 — the one-row form as a server with the switch off leaves
    /// it: every detect before P2 read this.
    const NOT_OFFERED: Result<(), crate::one_row_form::Closed> =
        Err(crate::one_row_form::Closed::NotOffered);

    /// FR-141 P2 — the Welcome page's one-row form: open on a new Mac, with
    /// no note; closed on an enrolled one with its own road named; with the
    /// switch off nothing changes and nothing is said; and a Mac that is one
    /// row already has no form at all, only P3's stop.
    #[test]
    fn the_welcome_page_says_whether_a_new_mac_is_one_device() {
        use crate::features::{Asked, SetupFeatures};
        use crate::one_row_form::Closed;
        use crate::role::HostOs;
        let said = Asked {
            features: SetupFeatures {
                pairing: true,
                wizard_macos_daemon: true,
                wizard_macos_one_row: true,
                ..SetupFeatures::default()
            },
            answered: true,
        };
        let server = "https://a.invalid";
        let d = detect_unix(HostOs::Macos, server, said, false, None, &Ok(()));
        assert!(d.one_row_open && d.one_row_note.is_none());
        assert_eq!(
            d.default_role,
            Some(Role::DaemonUser),
            "the card is still preselected"
        );
        let json = serde_json::to_string(&d).unwrap();
        assert!(json.contains(r#""oneRowOpen":true"#), "{json}");

        let d = detect_unix(
            HostOs::Macos,
            server,
            said,
            false,
            None,
            &Err(Closed::RootEnrolled),
        );
        assert!(!d.one_row_open);
        let note = d.one_row_note.expect("the enrolled Mac's road");
        assert!(note.contains("sudo roomlerd one-row"), "{note}");

        let d = detect_unix(HostOs::Macos, server, said, false, None, &NOT_OFFERED);
        assert!(
            !d.one_row_open && d.one_row_note.is_none(),
            "nothing changes"
        );

        let mac = crate::reinstall_guard::OneRowMac {
            name: "Studio Mac".into(),
            migrated: false,
        };
        let d = detect_unix(HostOs::Macos, server, said, false, Some(&mac), &Ok(()));
        assert!(d.one_row_stop.is_some());
        assert!(
            !d.one_row_open && d.one_row_note.is_none(),
            "P3's stop alone"
        );

        // With the guard off a one-row Mac has no stop, and still hears no
        // note written for a Mac with two rows.
        let guard_off = Asked {
            features: SetupFeatures {
                reinstall_guard_off: true,
                ..said.features
            },
            answered: true,
        };
        let enrolled = Err(Closed::RootEnrolled);
        let d = detect_unix(
            HostOs::Macos,
            server,
            guard_off,
            false,
            Some(&mac),
            &enrolled,
        );
        assert!(d.one_row_stop.is_none(), "the operator's off");
        assert!(
            d.one_row_note.is_none(),
            "no two-device note to a one-row Mac"
        );
        let d = detect_unix(HostOs::Macos, server, guard_off, false, None, &enrolled);
        assert!(
            d.one_row_note.is_some(),
            "a Mac with two rows hears its road"
        );
    }

    /// FR-141 P2 — on the pasted path the page is the approval: an install
    /// whose fresh read makes the Mac otherwise than the page showed is
    /// refused before anything is spent. The pairing holds its own layout,
    /// and a screen-only or off-macOS install has one form only.
    #[test]
    fn a_pasted_install_makes_the_form_the_page_showed() {
        assert!(shown_form_holds(false, Some(true), Layout::OneRow).is_ok());
        assert!(shown_form_holds(false, Some(false), Layout::TwoRows).is_ok());
        let closed = shown_form_holds(false, Some(true), Layout::TwoRows).unwrap_err();
        assert!(
            closed.contains("make it two devices, and the page said one"),
            "{closed}"
        );
        assert!(closed.contains("no token was used"), "{closed}");
        let opened = shown_form_holds(false, Some(false), Layout::OneRow).unwrap_err();
        assert!(
            opened.contains("make it one device, and the page said two"),
            "{opened}"
        );
        assert!(
            shown_form_holds(true, Some(false), Layout::OneRow).is_ok(),
            "the pairing's"
        );
        assert!(
            shown_form_holds(false, Some(true), Layout::Device).is_ok(),
            "one form"
        );
        assert!(
            shown_form_holds(false, None, Layout::OneRow).is_ok(),
            "not said"
        );
    }

    // Synthetic JWTs mirroring the server's emitted shape (snake_case
    // `token_type` claim, NO `aud`). Header + signature are
    // placeholder segments (introspection doesn't validate them);
    // payloads are pre-encoded base64url so the test module doesn't
    // need a base64 dev-dep — same convention as the legacy tunnel
    // wizard's command tests.
    const FAKE_HEADER: &str = "eyJhbGciOiJub25lIn0"; // {"alg":"none"}

    /// {"iss":"roomler-ai","token_type":"tunnel_enrollment","exp":9999999999}
    fn tunnel_enrollment_jwt() -> String {
        format!(
            "{FAKE_HEADER}.eyJpc3MiOiJyb29tbGVyLWFpIiwidG9rZW5fdHlwZSI6InR1bm5lbF9lbnJvbGxtZW50IiwiZXhwIjo5OTk5OTk5OTk5fQ.sig"
        )
    }

    /// {"iss":"roomler-ai","token_type":"enrollment","exp":9999999999}
    fn agent_enrollment_jwt() -> String {
        format!(
            "{FAKE_HEADER}.eyJpc3MiOiJyb29tbGVyLWFpIiwidG9rZW5fdHlwZSI6ImVucm9sbG1lbnQiLCJleHAiOjk5OTk5OTk5OTl9.sig"
        )
    }

    /// {"iss":"roomler-ai","exp":1000000}
    fn expired_jwt() -> String {
        format!("{FAKE_HEADER}.eyJpc3MiOiJyb29tbGVyLWFpIiwiZXhwIjoxMDAwMDAwfQ.sig")
    }

    #[test]
    fn detect_result_serialises_camel_case() {
        let r = DetectResult {
            agent: AgentDetect {
                supported: true,
                kind: "peruser".to_string(),
                peruser_version: Some("0.3.0-rc.190".to_string()),
                permachine_version: None,
                ambiguous: false,
                os: "linux".to_string(),
                daemon_roles: vec![Role::DaemonSystem, Role::DaemonUser],
                features_server: Some("https://example.invalid".to_string()),
                daemon_offered: true,
                features_answered: true,
                role_limit: crate::role::RoleLimit::NoElevation,
                tunnel_offered: true,
                default_role: Some(Role::DaemonUser),
                one_row_stop: None,
                one_row_open: false,
                one_row_note: None,
            },
            tunnel: TunnelDetect {
                installed: true,
                machine_name: Some("lap".to_string()),
                config_path: Some("/tmp/cfg.toml".to_string()),
            },
        };
        let json = serde_json::to_string(&r).unwrap();
        // FR-129 C1 — the default, camelCase, the role in kebab-case; no
        // preselection is a JSON null, never an absent key.
        assert!(json.contains(r#""defaultRole":"daemon-user""#), "{json}");
        let mut none = r.clone();
        none.agent.default_role = None;
        let json_none = serde_json::to_string(&none).unwrap();
        assert!(json_none.contains(r#""defaultRole":null"#), "{json_none}");
        assert!(json.contains(r#""agent""#), "{json}");
        assert!(json.contains(r#""tunnel""#), "{json}");
        assert!(json.contains("peruserVersion"), "{json}");
        assert!(json.contains("permachineVersion"), "{json}");
        assert!(json.contains("machineName"), "{json}");
        assert!(json.contains("configPath"), "{json}");
        assert!(json.contains(r#""supported":true"#), "{json}");
        assert!(!json.contains("peruser_version"), "{json}");
        assert!(!json.contains("machine_name"), "{json}");
        // FR-129 B1 — the per-OS fields, camelCase, the roles in kebab-case.
        assert!(json.contains(r#""os":"linux""#), "{json}");
        assert!(
            json.contains(r#""daemonRoles":["daemon-system","daemon-user"]"#),
            "{json}"
        );
        assert!(
            json.contains(r#""featuresServer":"https://example.invalid""#),
            "{json}"
        );
        assert!(json.contains(r#""daemonOffered":true"#), "{json}");
        assert!(!json.contains("wizardUnixDaemon"), "{json}");
        // FR-129 C — what the page's notes and its tunnel card follow.
        assert!(json.contains(r#""featuresAnswered":true"#), "{json}");
        assert!(json.contains(r#""roleLimit":"no-elevation""#), "{json}");
        assert!(json.contains(r#""tunnelOffered":true"#), "{json}");
    }

    /// FR-129 B1 — on Linux and macOS a daemon card needs the server's
    /// `true` for that OS; the kind reads the two enrollments; Windows never
    /// asks.
    #[test]
    fn unix_detection_follows_the_server_switch() {
        use crate::features::{Asked, SetupFeatures};
        use crate::role::HostOs;
        let said = |features| Asked {
            features,
            answered: true,
        };
        let off = said(SetupFeatures::default());
        let on = said(SetupFeatures {
            pairing: true,
            pairing_off: false,
            wizard_linux_daemon: true,
            wizard_macos_daemon: true,
            wizard_unix_daemon: true,
            reinstall_guard_off: false,
            wizard_macos_one_row: false,
        });
        let detect_unix =
            |os, server, asked| detect_unix(os, server, asked, false, None, &NOT_OFFERED);
        // FR-129 C1 — the default follows the same switch; the kind is
        // whatever this box has, so the expectation is per kind.
        let clean_or_none = |d: &AgentDetect, clean: Option<Role>| {
            if d.kind == "clean" {
                assert_eq!(d.default_role, clean, "{d:?}");
            }
        };
        let d = detect_unix(HostOs::Linux, "https://a.invalid", off);
        assert!(!d.supported, "the switch is off");
        assert_eq!(d.os, "linux");
        assert_eq!(d.daemon_roles, vec![Role::DaemonSystem, Role::DaemonUser]);
        assert_eq!(d.features_server.as_deref(), Some("https://a.invalid"));
        assert!(!d.daemon_offered);
        clean_or_none(&d, Some(Role::TunnelClient));
        if d.kind != "clean" {
            assert_eq!(d.default_role, None, "a daemon the device has: no tunnel");
        }
        let d = detect_unix(HostOs::Linux, "https://a.invalid", on);
        assert!(d.supported);
        assert!(d.daemon_offered);
        clean_or_none(&d, Some(Role::DaemonSystem));
        let d = detect_unix(HostOs::Macos, "https://a.invalid", on);
        assert!(d.supported);
        assert!(d.daemon_offered);
        assert_eq!(d.daemon_roles, vec![Role::DaemonUser]);
        assert_eq!(d.default_role, Some(Role::DaemonUser), "whatever the kind");
        // B1-s2 — the field the page binds is this OS's switch alone.
        let linux_only = said(SetupFeatures {
            pairing: true,
            wizard_linux_daemon: true,
            ..SetupFeatures::default()
        });
        let d = detect_unix(HostOs::Macos, "https://a.invalid", linux_only);
        assert!(!d.supported, "Linux's switch is not the Mac's");
        assert!(!d.daemon_offered);
        // FR-129 C1 — and the default follows it: no Mac card, so the tunnel
        // client on a clean Mac, never a daemon role the page does not show.
        clean_or_none(&d, Some(Role::TunnelClient));
        // FR-129 C — could not ask: the same cards as "off", no preselection,
        // and the page is told to keep asking.
        let d = detect_unix(HostOs::Linux, "https://a.invalid", Asked::default());
        assert!(!d.supported);
        assert!(!d.features_answered);
        clean_or_none(&d, None);
        assert!(detect_unix(HostOs::Linux, "https://a.invalid", on).features_answered);
        let d = detect_unix(HostOs::Other, "https://a.invalid", on);
        assert!(!d.supported, "no daemon role on this OS");
        assert!(d.daemon_roles.is_empty());
        clean_or_none(&d, Some(Role::TunnelClient));
        // The kind is one of the SPA's four, whatever this box has.
        assert!(matches!(
            d.kind.as_str(),
            "clean" | "peruser" | "permachine" | "ambiguous"
        ));
    }

    /// FR-141 P3 — a Mac whose root daemon says it is one row: the Welcome
    /// page gets the stop, in its words, the card stays (with the note) and
    /// nothing is preselected. The server's `false` and an unknown root (no
    /// answer) give back today's page, and it is a Mac's alone.
    #[test]
    fn a_one_row_mac_is_told_so_on_the_welcome_page() {
        use crate::features::{Asked, SetupFeatures};
        use crate::reinstall_guard::OneRowMac;
        use crate::role::HostOs;
        let on = SetupFeatures {
            pairing: true,
            wizard_macos_daemon: true,
            ..SetupFeatures::default()
        };
        let said = |features| Asked {
            features,
            answered: true,
        };
        let mac = OneRowMac {
            name: "Studio Mac".into(),
            migrated: false,
        };
        let server = "https://a.invalid";

        let d = detect_unix(
            HostOs::Macos,
            server,
            said(on),
            false,
            Some(&mac),
            &NOT_OFFERED,
        );
        let stop = d.one_row_stop.as_deref().expect("the stop");
        assert!(stop.contains("«Studio Mac»"), "{stop}");
        // The way forward names the server the page asked (#4133's first note).
        assert!(
            stop.contains(
                "`curl -fsSL https://a.invalid/api/setup/install.sh | sh -s -- --uninstall`"
            ),
            "{stop}"
        );
        assert!(d.supported, "the card stays, under the note");
        assert_eq!(d.default_role, None, "nothing preselected");
        let json = serde_json::to_string(&d).unwrap();
        assert!(
            json.contains(r#""oneRowStop":"This Mac is one device already"#),
            "{json}"
        );

        // Before the stop, a Mac with a card preselects it: the stop is what
        // takes the preselection away.
        let unknown = detect_unix(HostOs::Macos, server, said(on), false, None, &NOT_OFFERED);
        assert_eq!(unknown.one_row_stop, None, "unknown is never one row");
        assert_eq!(unknown.default_role, Some(Role::DaemonUser));

        let guard_off = SetupFeatures {
            reinstall_guard_off: true,
            ..on
        };
        let d = detect_unix(
            HostOs::Macos,
            server,
            said(guard_off),
            false,
            Some(&mac),
            &NOT_OFFERED,
        );
        assert_eq!(d.one_row_stop, None, "the operator's off");
        assert_eq!(d.default_role, Some(Role::DaemonUser));

        // No answer from the server keeps the guard on (and the card off).
        let d = detect_unix(
            HostOs::Macos,
            server,
            Asked::default(),
            false,
            Some(&mac),
            &NOT_OFFERED,
        );
        assert!(
            d.one_row_stop.is_some(),
            "an unanswered server keeps the guard"
        );

        let d = detect_unix(
            HostOs::Linux,
            server,
            said(on),
            false,
            Some(&mac),
            &NOT_OFFERED,
        );
        assert_eq!(d.one_row_stop, None, "a Mac's guard");
    }

    /// FR-129 B1-s2 — each OS's cards follow that OS's switch, read from the
    /// server's answer as the wizard parses it. A split server with Linux on
    /// alone sends `wizard_unix_daemon: false`, the key every wizard released
    /// before the split reads for both OSes: this one shows the Linux cards
    /// and still hides the macOS ones. A server from before the split sends
    /// `wizard_unix_daemon` alone, and it still turns both on.
    #[test]
    fn each_os_follows_its_own_switch_and_an_older_server_still_works() {
        use crate::features::read_answer;
        use crate::role::HostOs;
        let server = "https://a.invalid";
        let supported = |os, body: &[u8]| {
            detect_unix(
                os,
                server,
                read_answer(200, body),
                false,
                None,
                &NOT_OFFERED,
            )
            .supported
        };

        let linux_only = br#"{"pairing": true, "wizard_linux_daemon": true, "wizard_macos_daemon": false, "wizard_unix_daemon": false, "wizard_pairing": false}"#;
        assert!(supported(HostOs::Linux, linux_only), "Linux is on");
        assert!(!supported(HostOs::Macos, linux_only), "macOS stays off");

        let macos_only = br#"{"pairing": true, "wizard_linux_daemon": false, "wizard_macos_daemon": true, "wizard_unix_daemon": false, "wizard_pairing": false}"#;
        assert!(!supported(HostOs::Linux, macos_only), "Linux stays off");
        assert!(supported(HostOs::Macos, macos_only), "macOS is on");

        // A split server with both on: all three keys.
        let both = br#"{"pairing": true, "wizard_linux_daemon": true, "wizard_macos_daemon": true, "wizard_unix_daemon": true, "wizard_pairing": false}"#;
        assert!(supported(HostOs::Linux, both));
        assert!(supported(HostOs::Macos, both));

        // A server from before the split: one key, both OSes.
        let older_on = br#"{"pairing": true, "wizard_unix_daemon": true, "wizard_pairing": false}"#;
        assert!(supported(HostOs::Linux, older_on));
        assert!(supported(HostOs::Macos, older_on));
        let older_off =
            br#"{"pairing": true, "wizard_unix_daemon": false, "wizard_pairing": false}"#;
        assert!(!supported(HostOs::Linux, older_off));
        assert!(!supported(HostOs::Macos, older_off));

        // Off by default, and no OS without a daemon role is offered one.
        let off = br#"{"pairing": true, "wizard_linux_daemon": false, "wizard_macos_daemon": false, "wizard_unix_daemon": false, "wizard_pairing": false}"#;
        assert!(!supported(HostOs::Linux, off));
        assert!(!supported(HostOs::Macos, off));
        assert!(!supported(HostOs::Other, both));
    }

    #[test]
    fn done_report_serialises_camel_case_with_kebab_role() {
        let r = DoneReport {
            principal_kind: "tunnel_client".to_string(),
            principal_id: "507f1f77bcf86cd799439011".to_string(),
            tenant_id: "507f191e810c19729de860ea".to_string(),
            tag: "tunnel-v0.3.0-rc.194".to_string(),
            role: Role::TunnelClient,
            flavour: None,
            // RETIRED-NAME-ANCHOR(4): fixtures of the INSTALLED layout on hosts that
            // predate the rename.
            binary_path: Some("/usr/local/bin/roomler-tunnel".to_string()),
            config_path: Some("/home/foo/.config/roomler-tunnel/config.toml".to_string()),
            path_updated: Some(true),
            shortcut_created: Some(false),
            cli_included: None,
            desktop_installed: None,
            anchored: None,
            warnings: Vec::new(),
            root_half: Some(RootHalfReport {
                principal_id: "507f1f77bcf86cd799439012".to_string(),
                tenant_id: "507f191e810c19729de860ea".to_string(),
                name: "lab-daemon".to_string(),
                config_path: "/etc/roomler/config.toml".to_string(),
            }),
            one_row: false,
        };
        let json = serde_json::to_string(&r).unwrap();
        // FR-141 P2: the one-row flag binds camelCase.
        assert!(json.contains(r#""oneRow":false"#), "{json}");
        // FR-129 B2: the root half's report binds camelCase too.
        assert!(
            json.contains(r#""rootHalf":{"principalId":"507f1f77bcf86cd799439012""#),
            "{json}"
        );
        assert!(!json.contains("root_half"), "{json}");
        assert!(
            json.contains(r#""principalKind":"tunnel_client""#),
            "{json}"
        );
        assert!(json.contains("principalId"), "{json}");
        assert!(json.contains("tenantId"), "{json}");
        assert!(json.contains(r#""role":"tunnel-client""#), "{json}");
        assert!(json.contains("binaryPath"), "{json}");
        assert!(json.contains("configPath"), "{json}");
        assert!(json.contains("pathUpdated"), "{json}");
        assert!(json.contains("shortcutCreated"), "{json}");
        // P4b: camelCase lock for the composition flag.
        assert!(json.contains("cliIncluded"), "{json}");
        assert!(!json.contains("cli_included"), "{json}");
        // GAP-A: camelCase lock for the desktop-companion flag.
        assert!(json.contains("desktopInstalled"), "{json}");
        assert!(!json.contains("desktop_installed"), "{json}");
        assert!(!json.contains("principal_kind"), "{json}");
        // Round-trips (Deserialize derive is part of the contract).
        let back: DoneReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back.principal_id, r.principal_id);
        assert_eq!(back.role, Role::TunnelClient);
    }

    #[test]
    fn token_validation_serialises_camel_case() {
        let v = TokenValidation {
            issuer: Some("roomler-ai".to_string()),
            audience: None,
            subject: Some("507f1f77bcf86cd799439011".to_string()),
            jti: Some("abc".to_string()),
            expires_at_unix: Some(1_700_000_000),
            expiry: TokenExpiry::DeviceClockOnly,
            clock_offset_secs: Some(10_800),
            token_type: Some("tunnel_enrollment".to_string()),
            audience_matches: Some(true),
            will_anchor: Some(true),
        };
        let json = serde_json::to_string(&v).unwrap();
        assert!(json.contains("audienceMatches"), "{json}");
        // FR-104 — the SPA reads `willAnchor`.
        assert!(json.contains(r#""willAnchor":true"#), "{json}");
        assert!(json.contains("expiresAtUnix"), "{json}");
        // #3523 — the SPA blocks on `expired` alone and warns on `deviceClockOnly`.
        assert!(json.contains(r#""expiry":"deviceClockOnly""#), "{json}");
        assert!(json.contains(r#""clockOffsetSecs":10800"#), "{json}");
        assert!(
            json.contains(r#""tokenType":"tunnel_enrollment""#),
            "{json}"
        );
        assert!(!json.contains("expires_at_unix"), "{json}");
    }

    /// [`cmd_validate_token`] with no server named: no reading of its clock.
    fn validate(token: String, role: Option<Role>) -> Result<TokenValidation, String> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(cmd_validate_token(token, role, None))
    }

    #[test]
    fn validate_token_gates_audience_only_for_tunnel_role() {
        // Tunnel role: gate evaluates.
        let v = validate(tunnel_enrollment_jwt(), Some(Role::TunnelClient)).unwrap();
        assert_eq!(v.audience_matches, Some(true));
        assert_eq!(v.token_type.as_deref(), Some("tunnel_enrollment"));
        assert_eq!(v.issuer.as_deref(), Some("roomler-ai"));
        // Daemon role: no client-side gate (None), token_type still
        // surfaced for the info card.
        let v = validate(tunnel_enrollment_jwt(), Some(Role::DaemonSystem)).unwrap();
        assert_eq!(v.audience_matches, None);
        // No role: also ungated.
        let v = validate(tunnel_enrollment_jwt(), None).unwrap();
        assert_eq!(v.audience_matches, None);
    }

    #[test]
    fn validate_token_flags_wrong_type_for_tunnel_role() {
        // Operator pasted the AGENT-enrollment token (token_type
        // "enrollment") while on the tunnel-client role.
        let v = validate(agent_enrollment_jwt(), Some(Role::TunnelClient)).unwrap();
        assert_eq!(v.audience_matches, Some(false));
        assert_eq!(v.token_type.as_deref(), Some("enrollment"));
    }

    /// An `exp` in 1970: with no reading of the server's clock, this device's
    /// clock alone only warns (#3523); the server's clock blocks.
    #[test]
    fn validate_token_reports_expiry() {
        let v = validate(expired_jwt(), None).unwrap();
        assert_eq!(v.expiry, TokenExpiry::DeviceClockOnly);
        assert_eq!(v.clock_offset_secs, None);
        assert_eq!(v.expires_at_unix, Some(1_000_000));
        let view = roomlerd::jwt_introspect::parse_unverified(&expired_jwt()).unwrap();
        let now = device_now();
        let v = token_validation(&expired_jwt(), view, None, now, Some(now - 60));
        assert_eq!(v.expiry, TokenExpiry::Expired);
        assert_eq!(v.clock_offset_secs, Some(60));
    }

    fn view_expiring_at(exp: Option<i64>) -> roomlerd::jwt_introspect::JwtView {
        roomlerd::jwt_introspect::JwtView {
            expires_at_unix: exp,
            ..Default::default()
        }
    }

    /// #3523 — the whole judgement table: the server's clock known or not ×
    /// this device's clock ahead of it, behind it or equal × a fresh token or
    /// one the server's clock reads expired. Only the server's clock blocks.
    #[test]
    fn the_token_expiry_table() {
        use TokenExpiry::{DeviceClockOnly, Expired, Valid};
        const SERVER: i64 = 1_800_000_000;
        const AHEAD: i64 = 3 * 3600;
        let fresh = view_expiring_at(Some(SERVER + 600));
        let expired = view_expiring_at(Some(SERVER - 60));
        #[rustfmt::skip]
        let table = [
            // the server's clock, this device's offset, the token, the verdict
            (Some(SERVER), AHEAD, &fresh, DeviceClockOnly),
            (Some(SERVER), AHEAD, &expired, Expired),
            (Some(SERVER), -AHEAD, &fresh, Valid),
            (Some(SERVER), -AHEAD, &expired, Expired),
            (Some(SERVER), 0, &fresh, Valid),
            (Some(SERVER), 0, &expired, Expired),
            (None, AHEAD, &fresh, DeviceClockOnly),
            (None, AHEAD, &expired, DeviceClockOnly),
            (None, -AHEAD, &fresh, Valid),
            (None, -AHEAD, &expired, Valid),
            (None, 0, &fresh, Valid),
            (None, 0, &expired, DeviceClockOnly),
        ];
        for (server_now, offset, view, want) in table {
            assert_eq!(
                judge_expiry(view, SERVER + offset, server_now),
                want,
                "server {server_now:?}, device {offset:+} s, exp {:?}",
                view.expires_at_unix
            );
        }
    }

    /// A token with no `exp` blocks, as before #3523, whichever clock is known.
    #[test]
    fn a_token_with_no_exp_blocks_on_either_clock() {
        let none = view_expiring_at(None);
        let now = 1_800_000_000;
        assert_eq!(judge_expiry(&none, now, Some(now)), TokenExpiry::Expired);
        assert_eq!(judge_expiry(&none, now, None), TokenExpiry::Expired);
    }

    /// {"iss":"roomler-ai","token_type":"enrollment","exp":<exp>}
    fn enrollment_jwt_expiring_at(exp: i64) -> String {
        use base64::Engine as _;
        let payload = format!(r#"{{"iss":"roomler-ai","token_type":"enrollment","exp":{exp}}}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
        format!("{FAKE_HEADER}.{payload}.sig")
    }

    fn device_now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    /// A server on a loopback port that answers every request with `status`,
    /// the header lines `headers` (each ending in CRLF) and `body`. It lives as
    /// long as the test process, so no later test's server takes over its port
    /// and, with it, the clock reading kept for its origin.
    fn server_answering(status: &'static str, headers: String, body: &'static str) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request);
                let answer = format!(
                    "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    /// A `Date` header line saying `unix`.
    fn date_line(unix: i64) -> String {
        let date = httpdate::fmt_http_date(
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(unix as u64),
        );
        format!("Date: {date}\r\n")
    }

    /// A server on a loopback port that answers the setup-features request
    /// with `{}` and a `Date` of `server_unix`.
    fn server_with_clock(server_unix: i64) -> String {
        server_answering("200 OK", date_line(server_unix), "{}")
    }

    /// #3523 — RED before the fix, which judged on this device's clock alone:
    /// this device's clock runs 3 h ahead of the server's, and the token was
    /// minted just now by the server's clock. Read from the server's `Date`,
    /// the step warns and lets the person continue.
    #[tokio::test]
    async fn device_clock_ahead_and_a_fresh_token_does_not_block() {
        let server_now = device_now() - 3 * 3600;
        let server = server_with_clock(server_now);
        let token = enrollment_jwt_expiring_at(server_now + 600);
        let v = cmd_validate_token(token, None, Some(server)).await.unwrap();
        assert_eq!(
            v.expiry,
            TokenExpiry::DeviceClockOnly,
            "the step blocks a token the server would accept"
        );
        let offset = v.clock_offset_secs.expect("the server's clock was read");
        assert!((3 * 3600 - 5..=3 * 3600 + 5).contains(&offset), "{offset}");
    }

    /// This device's clock runs 3 h behind the server's: a token the server's
    /// clock reads expired still blocks, though this device reads it valid.
    #[tokio::test]
    async fn device_clock_behind_and_a_token_the_server_reads_expired_blocks() {
        let server_now = device_now() + 3 * 3600;
        let server = server_with_clock(server_now);
        let token = enrollment_jwt_expiring_at(server_now - 60);
        let v = cmd_validate_token(token, None, Some(server)).await.unwrap();
        assert_eq!(v.expiry, TokenExpiry::Expired);
    }

    /// Nothing answers: the server's clock is unknown, and this device's clock
    /// alone only warns.
    #[tokio::test]
    async fn an_unreachable_server_leaves_its_clock_unknown() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let token = enrollment_jwt_expiring_at(device_now() - 60);
        let server = format!("http://127.0.0.1:{port}");
        let v = cmd_validate_token(token, None, Some(server)).await.unwrap();
        assert_eq!(v.expiry, TokenExpiry::DeviceClockOnly);
        assert_eq!(v.clock_offset_secs, None);
    }

    /// The server answers, but with no `Date` or one that does not parse: its
    /// clock is unknown, and this device's clock alone only warns.
    #[tokio::test]
    async fn an_answer_with_no_date_or_a_bad_one_leaves_the_clock_unknown() {
        for headers in ["", "Date: yesterday\r\n"] {
            let server = server_answering("200 OK", headers.to_string(), "{}");
            let token = enrollment_jwt_expiring_at(device_now() - 60);
            let v = cmd_validate_token(token, None, Some(server)).await.unwrap();
            assert_eq!(v.expiry, TokenExpiry::DeviceClockOnly, "{headers:?}");
            assert_eq!(v.clock_offset_secs, None, "{headers:?}");
        }
    }

    /// A token this device reads fresh, judged against `server`. The answers
    /// below say the server's clock runs 3 h ahead, which would block it; none
    /// of them is the configured server's own answer, so the clock stays
    /// unknown and the token passes.
    async fn judged_against(server: String) -> TokenValidation {
        let token = enrollment_jwt_expiring_at(device_now() + 600);
        cmd_validate_token(token, None, Some(server)).await.unwrap()
    }

    /// The configured server redirects to another origin: the answer there is
    /// not the configured server's, and neither is its `Date`.
    #[tokio::test]
    async fn a_redirect_to_another_origin_does_not_set_the_servers_clock() {
        let elsewhere = server_answering("200 OK", date_line(device_now() + 3 * 3600), "{}");
        let location = format!("Location: {elsewhere}/api/setup/features\r\n");
        let server = server_answering("302 Found", location, "");
        let v = judged_against(server).await;
        assert_eq!(
            v.clock_offset_secs, None,
            "the redirect target's Date was kept"
        );
        assert_eq!(v.expiry, TokenExpiry::Valid);
    }

    /// Pages that are not the server's answer to the route: an ingress's (or an
    /// older server's) 404, a captive portal's sign-in page, a proxy's error.
    #[tokio::test]
    async fn a_page_that_is_not_the_servers_answer_does_not_set_its_clock() {
        let ahead = date_line(device_now() + 3 * 3600);
        for (status, body) in [
            ("404 Not Found", "404 page not found"),
            (
                "200 OK",
                "<html><body>Sign in to this network</body></html>",
            ),
            ("502 Bad Gateway", "<html><body>Bad gateway</body></html>"),
        ] {
            let server = server_answering(status, ahead.clone(), body);
            let v = judged_against(server).await;
            assert_eq!(v.clock_offset_secs, None, "{status}: its Date was kept");
            assert_eq!(v.expiry, TokenExpiry::Valid, "{status}");
        }
    }

    #[test]
    fn validate_token_rejects_malformed() {
        assert!(validate("not-a-jwt".to_string(), None).is_err());
    }

    #[test]
    fn default_device_name_returns_non_empty() {
        let n = cmd_default_device_name();
        assert!(!n.is_empty());
    }

    // ---- FR-129 A3: pairing ------------------------------------------------

    /// The SPA binds `kind` plus camelCase fields; `unavailable` is a bare
    /// tag. Neither variant has a place for the device code.
    #[test]
    fn pair_start_view_serialises_camel_case_with_a_kind_tag() {
        let v = PairStartView::Started {
            user_code: "BCDF-GHJK".into(),
            verification_uri: "https://roomler.ai/pair".into(),
            expires_in: 900,
            interval: 5,
            one_row: true,
        };
        let json = serde_json::to_string(&v).unwrap();
        assert!(json.contains(r#""oneRow":true"#), "{json}");
        assert!(json.contains(r#""kind":"started""#), "{json}");
        assert!(json.contains(r#""userCode":"BCDF-GHJK""#), "{json}");
        assert!(
            json.contains(r#""verificationUri":"https://roomler.ai/pair""#),
            "{json}"
        );
        assert!(json.contains(r#""expiresIn":900"#), "{json}");
        assert!(json.contains(r#""interval":5"#), "{json}");
        assert!(!json.contains("user_code"), "{json}");
        assert!(!json.contains("device"), "{json}");

        let json = serde_json::to_string(&PairStartView::Unavailable).unwrap();
        assert_eq!(json, r#"{"kind":"unavailable"}"#);
    }

    /// FR-129 C3 — the SPA reads `kind`, and the role in kebab-case.
    #[test]
    fn relaunch_and_launch_views_serialise_as_the_spa_reads_them() {
        assert_eq!(
            serde_json::to_string(&RelaunchView::Started).unwrap(),
            r#"{"kind":"started"}"#
        );
        assert_eq!(
            serde_json::to_string(&RelaunchView::Cancelled).unwrap(),
            r#"{"kind":"cancelled"}"#
        );
        assert_eq!(
            serde_json::to_string(&RelaunchView::Failed {
                message: "no".into()
            })
            .unwrap(),
            r#"{"kind":"failed","message":"no"}"#
        );
        let v = LaunchView {
            role: Some(Role::DaemonSystem),
            server: None,
            relaunched: true,
        };
        assert_eq!(
            serde_json::to_string(&v).unwrap(),
            r#"{"role":"daemon-system","server":null,"relaunched":true}"#
        );
    }

    /// Only a web address is handed to the OS to open.
    #[test]
    fn pair_page_must_be_a_web_address() {
        assert!(is_web_address("https://roomler.ai/pair"));
        assert!(is_web_address("http://127.0.0.1:3000/pair"));
        assert!(is_web_address(" HTTPS://Example.invalid/pair "));
        assert!(!is_web_address("file:///etc/passwd"));
        assert!(!is_web_address("javascript:alert(1)"));
        assert!(!is_web_address("roomler.ai/pair"));
        assert!(!is_web_address("https://"));
        assert!(!is_web_address(""));
    }

    /// One token, one device: what `cmd_install` enrolls with.
    fn resolve_install_token(
        store: &crate::pairing::PairStore,
        role: Role,
        server: &str,
        pasted: String,
        use_paired: Option<bool>,
    ) -> Result<(String, bool), String> {
        resolve_install_tokens(
            store,
            role,
            server,
            pasted,
            None,
            use_paired,
            Layout::Device,
        )
        .map(|(t, paired)| (t.into_device().expect("one device's token"), paired))
    }

    fn started_pairing() -> roomlerd::pairing::Started {
        roomlerd::pairing::Started {
            device_code: roomlerd::pairing::DeviceCode::new("dc"),
            user_code: "BCDF-GHJK".into(),
            verification_uri: "https://example.invalid/pair".into(),
            expires_in: 900,
            interval: 5,
        }
    }

    fn approved_with(tokens: &[&str]) -> roomlerd::pairing::PollOutcome {
        roomlerd::pairing::PollOutcome::Approved(roomlerd::pairing::Approved {
            tokens: tokens.iter().map(|t| t.to_string()).collect(),
            org_name: "Acme".into(),
            org_slug: Some("acme".into()),
            approver_name: "Dana".into(),
            approver_username: Some("dana".into()),
        })
    }

    /// `cmd_install`'s token choice: a pasted call never touches the store
    /// (a pairing left behind cannot leak into a paste), and a paired call
    /// reads the delivered token for its role and server — or refuses.
    #[test]
    fn install_token_resolution_keeps_the_paths_apart() {
        let store = crate::pairing::PairStore::new();
        let server = "https://example.invalid";

        // Pasted, with no pairing at all: the pasted token, untouched.
        let (t, paired) =
            resolve_install_token(&store, Role::DaemonSystem, server, "pasted".into(), None)
                .unwrap();
        assert_eq!((t.as_str(), paired), ("pasted", false));
        let (t, paired) = resolve_install_token(
            &store,
            Role::DaemonSystem,
            server,
            "pasted".into(),
            Some(false),
        )
        .unwrap();
        assert_eq!((t.as_str(), paired), ("pasted", false));

        // Paired, with nothing delivered: refused, and the pasted argument
        // is not used as a fallback.
        let e = resolve_install_token(&store, Role::DaemonSystem, server, "".into(), Some(true))
            .unwrap_err();
        assert!(e.contains("no pairing in progress"), "{e}");

        let generation = store.begin(
            server.to_string(),
            Role::DaemonSystem,
            Layout::Device,
            started_pairing(),
        );
        let e = resolve_install_token(&store, Role::DaemonSystem, server, "".into(), Some(true))
            .unwrap_err();
        assert!(e.contains("not been approved"), "{e}");

        store.apply_poll(generation, approved_with(&["eyJ.paired.sig"]), 5);
        let (t, paired) =
            resolve_install_token(&store, Role::DaemonSystem, server, "".into(), Some(true))
                .unwrap();
        assert_eq!((t.as_str(), paired), ("eyJ.paired.sig", true));

        // A pasted call beside a delivered pairing still takes the paste.
        let (t, paired) = resolve_install_token(
            &store,
            Role::DaemonSystem,
            server,
            "pasted".into(),
            Some(false),
        )
        .unwrap();
        assert_eq!((t.as_str(), paired), ("pasted", false));

        // The role and the server must be the pairing's.
        assert!(
            resolve_install_token(&store, Role::TunnelClient, server, "".into(), Some(true))
                .is_err()
        );
        assert!(
            resolve_install_token(
                &store,
                Role::DaemonSystem,
                "https://other.invalid",
                "".into(),
                Some(true)
            )
            .is_err()
        );
    }

    /// FR-129 B2 — the root half's token. Paired: the approval's second
    /// token, from a pairing started for two halves. Pasted: the second
    /// token the person pasted — required, and never the first one again (a
    /// token works once; the second enroll would be refused after the first
    /// had made its device). Without the root half a second paste is ignored.
    #[test]
    fn the_root_half_takes_a_token_of_its_own() {
        let store = crate::pairing::PairStore::new();
        let server = "https://example.invalid";

        let (t, paired) = resolve_install_tokens(
            &store,
            Role::DaemonUser,
            server,
            "eyJ.user.sig".into(),
            Some(" eyJ.root.sig\n".into()),
            None,
            Layout::TwoRows,
        )
        .unwrap();
        assert!(!paired);
        assert_eq!(
            t,
            crate::pairing::InstallTokens::TwoRows {
                person: "eyJ.user.sig".into(),
                root: "eyJ.root.sig".into(),
            }
        );

        for missing in [None, Some(String::new()), Some("  \n".into())] {
            let e = resolve_install_tokens(
                &store,
                Role::DaemonUser,
                server,
                "eyJ.user.sig".into(),
                missing,
                None,
                Layout::TwoRows,
            )
            .unwrap_err();
            assert!(
                e.contains("paste a second token") && e.contains("Join the overlay network"),
                "{e}"
            );
        }
        let e = resolve_install_tokens(
            &store,
            Role::DaemonUser,
            server,
            "eyJ.same.sig".into(),
            Some("eyJ.same.sig ".into()),
            None,
            Layout::TwoRows,
        )
        .unwrap_err();
        assert!(e.contains("same token"), "{e}");

        // No root half: a second paste goes nowhere.
        let (t, _) = resolve_install_tokens(
            &store,
            Role::DaemonUser,
            server,
            "eyJ.user.sig".into(),
            Some("eyJ.root.sig".into()),
            None,
            Layout::Device,
        )
        .unwrap();
        assert_eq!(
            t,
            crate::pairing::InstallTokens::Device("eyJ.user.sig".into())
        );

        // Paired: the two the approval delivered, in order.
        let generation = store.begin(
            server.to_string(),
            Role::DaemonUser,
            Layout::TwoRows,
            started_pairing(),
        );
        store.apply_poll(generation, approved_with(&["eyJ.p1.sig", "eyJ.p2.sig"]), 5);
        let (t, paired) = resolve_install_tokens(
            &store,
            Role::DaemonUser,
            server,
            String::new(),
            None,
            Some(true),
            Layout::TwoRows,
        )
        .unwrap();
        assert!(paired);
        assert_eq!(
            t,
            crate::pairing::InstallTokens::TwoRows {
                person: "eyJ.p1.sig".into(),
                root: "eyJ.p2.sig".into(),
            }
        );
    }

    /// FR-141 P2, rules 1 and 3 — the paste is the one-row form's kill-switch
    /// and offline-mint fallback, so it must make the same Mac a pairing
    /// makes: its ONE token is root's, and a second paste goes nowhere (the
    /// field is gone). Paired, the approval's one token goes to root just the
    /// same.
    #[test]
    fn a_one_row_install_gives_its_one_token_to_root_pasted_or_paired() {
        use crate::pairing::InstallTokens;
        let store = crate::pairing::PairStore::new();
        let server = "https://example.invalid";
        for second in [None, Some("eyJ.second.sig".to_string())] {
            let (t, paired) = resolve_install_tokens(
                &store,
                Role::DaemonUser,
                server,
                "eyJ.root.sig".into(),
                second,
                None,
                Layout::OneRow,
            )
            .unwrap();
            assert!(!paired);
            assert_eq!(
                t,
                InstallTokens::OneRow {
                    root: "eyJ.root.sig".into()
                }
            );
        }

        let generation = store.begin(
            server.to_string(),
            Role::DaemonUser,
            Layout::OneRow,
            started_pairing(),
        );
        store.apply_poll(generation, approved_with(&["eyJ.paired.sig"]), 5);
        let (t, paired) = resolve_install_tokens(
            &store,
            Role::DaemonUser,
            server,
            String::new(),
            None,
            Some(true),
            Layout::OneRow,
        )
        .unwrap();
        assert!(paired);
        assert_eq!(
            t,
            InstallTokens::OneRow {
                root: "eyJ.paired.sig".into()
            }
        );
    }

    #[test]
    fn default_server_url_is_roomler_ai() {
        assert_eq!(cmd_default_server_url(), "https://roomler.ai");
    }

    #[tokio::test]
    async fn detect_install_returns_consistent_shape() {
        // Real probe on whatever host runs the tests: contract is a
        // valid discriminator + `supported` matching the compile
        // target — NOT a specific install state (dev boxes may have
        // real installs). The server named is a closed loopback port, so
        // off Windows the features fetch fails at once and the switch reads
        // off, as it must (FR-129 B1): no test reaches the network.
        let r = cmd_detect_install(Some("http://127.0.0.1:9".to_string()))
            .await
            .unwrap();
        assert!(
            matches!(
                r.agent.kind.as_str(),
                "clean" | "peruser" | "permachine" | "ambiguous"
            ),
            "unexpected agent kind {:?}",
            r.agent.kind
        );
        assert_eq!(r.agent.supported, cfg!(target_os = "windows"));
        assert_eq!(r.agent.os, crate::role::HostOs::current().wire());
        if !r.tunnel.installed {
            assert!(r.tunnel.config_path.is_none());
        }
    }
}
