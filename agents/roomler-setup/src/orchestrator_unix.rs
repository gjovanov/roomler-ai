// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-129 B1 — the daemon install on Linux and macOS (`cmd_install` with a
//! daemon [`Role`] off Windows): a GUI front end to the embedded
//! `install.sh` halves, under the desktop's own administrator prompt, with
//! the enrollment in this process. The mechanics are in
//! [`crate::unix_daemon`]; this is the order.
//!
//! **The order** (B0's finding, recorded in the spec):
//!
//! 1. preflight — the role's scope on this OS, what is installed, and the
//!    chosen server's daemon switch for this OS (`wizard_linux_daemon` or
//!    `wizard_macos_daemon`, or an older server's `wizard_unix_daemon`;
//!    [`crate::features::SetupFeatures::daemon_offered`]), re-read now
//!    because the server is picked after the role;
//! 2. **a root-owned config, when there is one:** enroll in-process, into a
//!    private 0600 file in the scratch directory. That is the Linux system
//!    scope's config, and — FR-129 B2 — the macOS **root half**'s, the root
//!    LaunchDaemon that owns the overlay's utun: a device of its own (FR-43:
//!    the hub keys sessions on `agent_id`), enrolled with the second token of
//!    the same approval under a machine id taken from the hardware
//!    (`machine::root_half_machine_id`). The person cannot read root's
//!    config, so the fold into an existing one (#2338) happens in the next
//!    step, as root, through `roomlerd adopt-enrollment`. The running root
//!    daemon is asked first which device it is ([`crate::root_identity`]),
//!    so a new device row (a renamed host, a cloned VM) is said here too;
//! 3. the **privileged half** — `--privileged-steps --role daemon --server …
//!    --name … --desktop`, plus `--config-from <file>` for that root-owned
//!    config (and `--system` for the Linux system scope; on macOS the flag
//!    also requests the root half) — under ONE native prompt: `pkexec` on
//!    Linux, `osascript` with administrator privileges on macOS. The half's
//!    output streams into the progress channel. A dismissed prompt ends the
//!    install as *cancelled*; a prompt that cannot be shown turns into the
//!    terminal command (no secret on it) and a wait for the person to say it
//!    ran;
//! 4. **per-user scope:** enroll in-process now, as the person, folded into
//!    the config already at the path (#2338) — how Windows does it;
//! 5. `--user-steps --role daemon` (`--system` answers "no user half"), as
//!    the person: the systemd user unit, the LaunchAgent kickstart.
//!
//! **A one-row Mac** (FR-141 P2, [`Layout::OneRow`]; FR-43) takes steps 1-3
//! alone. The preflight reads the one-row form again
//! ([`crate::one_row_form::read_here`]) and makes the person's folders as the
//! person (D5-A, [`ud::make_person_folders`]), both before the token is spent.
//! Step 2 enrolls ROOT's config with the one token, under the device's own
//! name and with the two one-row switches; step 3 places it with
//! `--one-row` before the one package run, whose guard starts root's service.
//! There is no person's enrollment and no user half: the root service starts
//! the screen worker, and nothing here starts a LaunchAgent beside it (#4092).
//!
//! **Secrets.** The tokens stay in this process: never in argv, never in a
//! URL, never in a line. The root-owned config file holds the agent JWT and
//! the WireGuard key; it is shredded the moment the privileged half has
//! placed it, kept for a Retry when that half failed (the enrollment already
//! happened and the single-use token is spent — the B0 property), and
//! shredded at the wizard's exit at the latest.
//!
//! **Cancel** (F1). Before the prompt is answered the prompt client is
//! killed, the dialog goes away, and *cancelled* means nothing ran. After it
//! the half runs as root and cannot be stopped from here: the cancel is
//! reported, the half waited out, and the install stops after it, saying
//! what the half did. A Retry then picks up where it stopped (F5): a half
//! that ran to its end is not run again — no second password, no second
//! enrollment with a token already spent, for either of a Mac's two halves.

use std::ffi::OsString;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use roomler_ai_remote_control::setup_diagnostics::ErrorCode;
use tauri::ipc::Channel;
use wizard_shared::progress::{ProgressEvent, replay_log};

use crate::commands::{DoneReport, RootHalfReport};
use crate::diagnostics::{Diagnostics, cancel_requested, enroll_error_code};
use crate::failure::{Failure, Said};
use crate::orchestrator_agent::AdvancedOptions;
use crate::pairing::InstallTokens;
use crate::role::{HostOs, Layout, Role, Scope, scope_for};
use crate::steps::{OrFail, StepId, Steps};
use crate::unix_daemon::{self as ud, Half, HalfOutcome, KeptEnrollment, Scratch, Tool};

/// The `EnrollOk` kind of the macOS root half's enrollment: a device of its
/// own beside the person's (`agent`), shown on its own row.
pub const ROOT_HALF_PRINCIPAL_KIND: &str = "agent_root_half";

/// Drive a full daemon install on Linux or macOS. Streams ProgressEvent
/// over the channel; mirrors every emit into the replay log.
///
/// `tokens` hold the install's [`Layout`]: one device's token, or on a Mac
/// the root half's beside the person's (FR-129 B2: the pairing's second, or
/// the second one pasted), or a one-row Mac's one token, root's (FR-141 P2).
pub async fn run_install(
    role: Role,
    server: String,
    tokens: InstallTokens,
    device_name: String,
    advanced: AdvancedOptions,
    on_event: Channel<ProgressEvent>,
) -> Result<DoneReport, Failure> {
    crate::INSTALL_IN_PROGRESS.store(true, Ordering::SeqCst);
    crate::CANCEL_REQUESTED.store(false, Ordering::SeqCst);
    crate::ACTIVE_MSI_PID.store(0, Ordering::SeqCst);
    replay_log().reset();

    Diagnostics::global().server_known(&crate::orchestrator_agent::diagnostics_server(&server));
    // #3590: the steps every run takes; the enrolls get their rows when they
    // begin. A one-row Mac has no user half (FR-141 P2).
    let plan: &[StepId] = if tokens.layout() == Layout::OneRow {
        &[StepId::Preflight, StepId::Package]
    } else {
        &[StepId::Preflight, StepId::Package, StepId::UserSteps]
    };
    Steps::global().started(plan, Some(crate::steps::to_page(&on_event)));

    let outcome = run_install_inner(role, server, tokens, device_name, advanced, &on_event).await;

    crate::INSTALL_IN_PROGRESS.store(false, Ordering::SeqCst);

    // #3432 — the terminal event names the step that failed, to the page,
    // the replay log (a late-attached listener sees it) and the wizard's log.
    if let Err(failure) = &outcome {
        crate::failure::conclude(&on_event, failure);
    }
    outcome
}

/// The overlay box's default for a role on this OS when the person never
/// touched it: ON for a Linux system daemon (root, the TUN) and for a Linux
/// per-user daemon (the userspace netstack, which needs no privilege);
/// untouched — the agent's own default, off — for the macOS per-user half,
/// whose mesh is the root half's (FR-129 B2).
pub fn overlay_default(os: HostOs, scope: Scope) -> Option<bool> {
    match (os, scope) {
        (HostOs::Linux, _) => Some(true),
        _ => None,
    }
}

/// FR-129 B2 — the Advanced keys that belong to the overlay, and so on macOS
/// to the root half: the mesh switch and the overlay's own subnet routes.
/// The rest (the tunnel mesh's subnets and routes, session consent) stay the
/// person's device's, as B1 left them.
pub const ROOT_HALF_KEYS: [&str; 2] = ["overlay_enabled", "overlay_advertised_routes"];

/// FR-129 B2 — the Advanced options for the device the role installs. On
/// macOS that is the per-user half, whose mesh is the root half's: the
/// overlay's keys never land on it (its `overlay_enabled` stays as B1 left
/// it), whether or not this install adds the root half. Elsewhere they are
/// all its own.
pub fn device_options(os: HostOs, advanced: &AdvancedOptions) -> AdvancedOptions {
    if os != HostOs::Macos {
        return advanced.clone();
    }
    AdvancedOptions {
        overlay_enabled: None,
        overlay_advertised_routes: None,
        touched: advanced
            .touched
            .iter()
            .filter(|k| !ROOT_HALF_KEYS.contains(&k.trim()))
            .cloned()
            .collect(),
        ..advanced.clone()
    }
}

/// FR-129 B2 — the Advanced options for the macOS root half: the overlay ON
/// (the one reason the half exists — what `--overlay` writes on a terminal)
/// and the overlay's subnet routes as the person gave them; nothing of the
/// person's device's, which keep the agent's defaults there, as the
/// terminal's root half does. A touched key is taken onto an existing root
/// config too (`--config-take`), an untouched one only onto a fresh one.
pub fn root_half_options(advanced: &AdvancedOptions) -> AdvancedOptions {
    AdvancedOptions {
        overlay_enabled: Some(true),
        overlay_advertised_routes: advanced.overlay_advertised_routes.clone(),
        advertise_local_subnets: None,
        auto_grant_session: None,
        advertise_routes: None,
        touched: advanced
            .touched
            .iter()
            .filter(|k| ROOT_HALF_KEYS.contains(&k.trim()))
            .cloned()
            .collect(),
    }
}

/// F5 — what an earlier attempt with the same server, name and scope left,
/// and what this attempt can therefore skip.
#[derive(Debug, Default)]
struct Resume {
    /// The device the server holds for this machine, `(agent, tenant)`: the
    /// system scope's, or the person's.
    ids: Option<(String, String)>,
    /// FR-129 B2: the macOS root half's device.
    root_half_ids: Option<(String, String)>,
    /// The root-owned config (system scope, root half) the privileged half
    /// never placed.
    scratch: Option<Scratch>,
    /// The privileged half ran to its end and its work is still in place:
    /// it is not run again.
    privileged_done: bool,
}

/// Is a finished privileged half's work still in place? The daemon binary,
/// and for a system scope or a Mac's root config (the root half's, or a
/// one-row Mac's) the placed config.
fn privileged_work_in_place(os: HostOs, scope: Scope, root_config: bool) -> bool {
    ud::daemon_binary(os).is_file()
        && ((scope == Scope::PerUser && !root_config) || ud::system_config_path().is_file())
}

/// F5 — read what was kept, against what is on disk now (`in_place`:
/// [`privileged_work_in_place`]).
fn resume_from(
    kept: Option<KeptEnrollment>,
    scope: Scope,
    in_place: bool,
) -> (Resume, Option<String>) {
    let Some(k) = kept else {
        return (Resume::default(), None);
    };
    if k.privileged_done && !in_place {
        // Removed in between: run it all again. A token the earlier attempt
        // spent on a root-owned config cannot enroll again — say so before
        // the server does. The person's own enrollment is another matter: it
        // lives in the person's config, and the per-user step reuses it
        // whenever that config still holds its device.
        let spent = (scope == Scope::System && k.ids.is_some()) || k.root_half_ids.is_some();
        let note = spent.then(|| {
            "The previous attempt's install is no longer in place, so it runs again from the start. Its root service's enrollment token was already used: if that enroll is refused, get a new token or pair again.".to_string()
        });
        return (
            Resume {
                ids: if scope == Scope::PerUser { k.ids } else { None },
                ..Resume::default()
            },
            note,
        );
    }
    (
        Resume {
            ids: k.ids,
            root_half_ids: k.root_half_ids,
            scratch: k.scratch,
            privileged_done: k.privileged_done,
        },
        None,
    )
}

/// F5 — is the device a kept enrollment names still in this config? It is the
/// primary's or, for an org the attempt added beside the primary, that org
/// entry's ([`roomlerd::enrollment::enrolled_identity`]).
fn enrollment_in(cfg: Option<&roomlerd::config::AgentConfig>, agent_id: &str) -> bool {
    cfg.is_some_and(|cfg| {
        cfg.agent_id == agent_id || cfg.orgs.iter().any(|o| o.agent_id == agent_id)
    })
}

/// What this attempt has enrolled so far, for what a Retry finds.
struct Made {
    /// The system scope's device, or the person's.
    ids: Option<(String, String)>,
    /// The macOS root half's: beside the person's (FR-129 B2), or the Mac's
    /// one row (FR-141 P2).
    root_half_ids: Option<(String, String)>,
}

async fn run_install_inner(
    role: Role,
    server: String,
    tokens: InstallTokens,
    device_name: String,
    advanced: AdvancedOptions,
    on_event: &Channel<ProgressEvent>,
) -> Result<DoneReport, Failure> {
    emit(on_event, ProgressEvent::Started);
    let steps = Steps::global();
    let os = HostOs::current();
    // The install's layout, and its tokens: the device's own (the person's
    // or a system scope's), and root's on a Mac.
    let layout = tokens.layout();
    let (token, root_token) = match tokens {
        InstallTokens::Device(token) => (token, None),
        InstallTokens::TwoRows { person, root } => (person, Some(root)),
        // FR-141 P2: no person's enrollment, so no token of its own.
        InstallTokens::OneRow { root } => (String::new(), Some(root)),
    };
    // FR-129 B2: the root half beside the person's device.
    let root_half = layout == Layout::TwoRows;
    // FR-141 P2: root's service is this Mac's one row.
    let one_row = layout == Layout::OneRow;
    // Either way this install enrolls a root-owned config on a Mac.
    let root_config = root_half || one_row;

    // --- Step 1: preflight -----------------------------------------------
    steps.begin(StepId::Preflight);
    check_cancel()?;
    advanced
        .validate()
        .map_err(Said)
        .or_fail(ErrorCode::AdvancedOptions)?;
    let scope = scope_for(os, role)
        .ok_or_else(|| Said(format!("role {role:?} installs no daemon on {}", os.wire())))
        .or_fail(ErrorCode::UnsupportedPlatform)?;
    if root_config && !(os == HostOs::Macos && scope == Scope::PerUser) {
        return Err(steps.fail(
            ErrorCode::UnsupportedPlatform,
            Said(format!(
                "the root half is a macOS daemon install's; this is {} ({})",
                os.wire(),
                scope.wire()
            )),
        ));
    }
    let tool = ud::elevation_tool(os)
        .ok_or_else(|| {
            Said(format!(
                "no administrator prompt is known for {}",
                os.wire()
            ))
        })
        .or_fail(ErrorCode::UnsupportedPlatform)?;
    emit(on_event, ProgressEvent::PreflightStarted);
    let detected = ud::detect(os);
    emit(
        on_event,
        ProgressEvent::PreflightOk {
            existing: label_existing(&detected, os),
        },
    );
    if let Some(message) = other_scope_warning(&detected, scope, os) {
        warn(on_event, message);
    }
    if root_half {
        warn(on_event, two_devices_note(&device_name));
    }
    // The server's word for this OS, for the server the person chose (after
    // the role).
    // #3432: a server that could not be asked fails here with its cause; only
    // its answer can say it does not offer the install.
    let features = crate::features::fetch(&server)
        .await
        .map_err(|e| steps.fail(ErrorCode::Preflight, e))?;
    if !features.daemon_offered(os) {
        return Err(steps.fail(
            ErrorCode::UnsupportedPlatform,
            Said(format!(
                "{server} does not offer the daemon install from this wizard on {} (its setup \
                 features say so, or it is an older server). Install from a terminal with \
                 `curl -fsSL {}/api/setup/install.sh | sh -s -- --role daemon …`, pick the \
                 tunnel client, or choose another server.",
                os.wire(),
                server.trim_end_matches('/')
            )),
        ));
    }
    // FR-141 P3 — a Mac that is one row already: nothing is installed, and the
    // token the person brought is not used (D2-A).
    if let Some(stop) = crate::reinstall_guard::stop(
        os,
        features.reinstall_guard_on(),
        crate::reinstall_guard::one_row_here().await.as_ref(),
        &server,
    ) {
        return Err(steps.fail(ErrorCode::Preflight, Said(stop)));
    }
    if one_row {
        // FR-141 P2 — the one-row form read again, on the answer this install
        // runs under, before the one token is spent: a form closed since the
        // page (or the pairing) read it makes nothing.
        if let Err(closed) =
            crate::one_row_form::read_here(&server, features, ud::kept_one_row(&server)).await
        {
            return Err(steps.fail(
                ErrorCode::Preflight,
                Said(crate::one_row_form::closed_since_read(&closed)),
            ));
        }
        // D5-A — the person's folders, made by this process as the person
        // before root's enroll: nothing as root makes one in a home (FR-147).
        ud::make_person_folders()
            .map_err(Said)
            .or_fail(ErrorCode::ConfigWrite)?;
    }
    steps.ok();

    // Between two steps, so a failure here is the preflight's (#3432), and
    // the diagnostics record none, as before.
    let config_path = match scope {
        Scope::System => ud::system_config_path(),
        Scope::PerUser => ud::per_user_config_path().or_fail(ErrorCode::ConfigWrite)?,
    };
    let install_info = |scope: Scope| {
        let mut install = roomlerd::enrollment::InstallInfo::new(
            roomlerd::enrollment::InstallMethod::Wizard,
            match scope {
                Scope::System => roomlerd::enrollment::InstallScope::System,
                Scope::PerUser => roomlerd::enrollment::InstallScope::PerUser,
            },
        );
        install.run = Diagnostics::global().run_id();
        install
    };
    // F5 — an earlier attempt's work, for the same server, name and scope.
    let (resume, resume_note) = resume_from(
        ud::take_kept(scope, &server, &device_name, layout),
        scope,
        privileged_work_in_place(os, scope, root_config),
    );
    if let Some(message) = resume_note {
        warn(on_event, message);
    }
    let skip_privileged = resume.privileged_done;
    if skip_privileged {
        warn(
            on_event,
            match (scope, layout) {
                (Scope::System, _) => "Picking up the previous attempt: its administrator steps already ran to the end (the package is installed and this device enrolled, its service running), so neither the password nor the token is asked for again.",
                (Scope::PerUser, Layout::TwoRows) => "Picking up the previous attempt: its administrator steps already ran to the end (the package is installed and the private network's root half enrolled, its service running), so neither the password nor that half's token is asked for again.",
                (Scope::PerUser, Layout::OneRow) => "Picking up the previous attempt: its administrator steps already ran to the end (the package is installed and this Mac enrolled as one device, its root service running), so neither the password nor the token is asked for again.",
                (Scope::PerUser, Layout::Device) => "Picking up the previous attempt: its administrator steps already ran to the end (the package is installed), so the password is not asked for again.",
            }
            .to_string(),
        );
    }
    let mut made = Made {
        ids: resume.ids.clone(),
        root_half_ids: resume.root_half_ids.clone(),
    };
    let kept_ids = resume.ids;
    let kept_scratch = resume.scratch;
    // What a Retry finds when this attempt stops before the end.
    let keep_unplaced = |scratch: Scratch, made: &Made| {
        if made.ids.is_some() || made.root_half_ids.is_some() {
            ud::keep(KeptEnrollment {
                scope,
                server: server.clone(),
                device_name: device_name.clone(),
                layout,
                ids: made.ids.clone(),
                root_half_ids: made.root_half_ids.clone(),
                config_path: config_path.clone(),
                scratch: Some(scratch),
                privileged_done: false,
            });
        }
    };
    let keep_after_privileged = |made: &Made| {
        ud::keep(KeptEnrollment {
            scope,
            server: server.clone(),
            device_name: device_name.clone(),
            layout,
            ids: made.ids.clone(),
            root_half_ids: made.root_half_ids.clone(),
            config_path: config_path.clone(),
            scratch: None,
            privileged_done: true,
        });
    };

    // --- Step 2: a root-owned config — enroll in-process, into the scratch
    //     file: the Linux system scope's, the macOS root half's, or a
    //     one-row Mac's -------------------------------------------------------
    let mut scratch: Option<Scratch> = None;
    let mut take: Vec<String> = Vec::new();
    if (scope == Scope::System || root_config) && !skip_privileged {
        steps.begin(if root_half {
            StepId::RootHalf
        } else {
            StepId::Enroll
        });
        if let Err(e) = check_cancel() {
            // A kept enrollment goes back for the next attempt: dropping its
            // scratch would shred a config whose token is already spent.
            if let Some(s) = kept_scratch {
                keep_unplaced(s, &made);
            }
            return Err(e);
        }
        emit(on_event, ProgressEvent::EnrollStarted);
        // The kept enrollment for THIS config: the system device's, or the
        // root half's (a one-row Mac's included).
        let kept_root_ids = if root_config {
            made.root_half_ids.clone()
        } else {
            kept_ids.clone()
        };
        let root_options = match layout {
            Layout::TwoRows => root_half_options(&advanced),
            Layout::OneRow => one_row_options(&advanced),
            Layout::Device => advanced.clone(),
        };
        let enrolled = match (kept_scratch, kept_root_ids) {
            (Some(s), Some((agent_id, tenant_id))) if s.config_from().is_file() => {
                warn(
                    on_event,
                    if root_half {
                        "reusing the private network's enrollment from the previous attempt (its token was already spent)"
                    } else {
                        "reusing the enrollment from the previous attempt (its token was already spent)"
                    }
                    .to_string(),
                );
                (s, (agent_id, tenant_id))
            }
            _ => {
                let (s, ids) = if root_config {
                    enroll_root_half(
                        &server,
                        root_token.as_deref().unwrap_or_default(),
                        &device_name,
                        install_info(Scope::System),
                        &root_options,
                        one_row,
                        on_event,
                    )
                    .await?
                } else {
                    enroll_system(
                        &server,
                        &token,
                        &device_name,
                        &config_path,
                        install_info(Scope::System),
                        &root_options,
                        overlay_default(os, scope),
                        on_event,
                    )
                    .await?
                };
                (s, ids)
            }
        };
        let (s, ids) = enrolled;
        if root_config {
            // A one-row Mac's root service is the device itself.
            let kind = if one_row {
                "agent"
            } else {
                ROOT_HALF_PRINCIPAL_KIND
            };
            emit_enrolled(on_event, kind, &ids.0, &ids.1);
            made.root_half_ids = Some(ids);
        } else {
            emit_enrolled(on_event, "agent", &ids.0, &ids.1);
            made.ids = Some(ids);
        }
        // A one-row Mac's config is placed whole: nothing to fold (the
        // script refuses `--config-take` beside `--one-row`).
        if !one_row {
            take = root_options.touched_keys();
        }
        scratch = Some(s);
        steps.ok();
    }
    let has_root_config = scratch.is_some();
    let scratch = match scratch {
        Some(s) => s,
        None => Scratch::create().or_fail(ErrorCode::ConfigWrite)?,
    };

    // --- Step 3: the privileged half, under ONE native prompt ------------
    if !skip_privileged {
        steps.begin(StepId::Package);
        if let Err(e) = check_cancel() {
            keep_unplaced(scratch, &made);
            return Err(e);
        }
        let config_from = has_root_config.then(|| scratch.config_from());
        let args = ud::privileged_args(&ud::PrivilegedSpec {
            script: &scratch.script,
            server: &server,
            device_name: &device_name,
            scope,
            config_from: config_from.as_deref(),
            take: &take,
            one_row,
        });
        let done = {
            // The window refuses to close while this runs: the wizard's exit
            // would remove the scratch directory from under it.
            let _running = ud::PrivilegedRunning::begin();
            let half = HalfFor {
                scope,
                layout,
                server: &server,
                device_name: &device_name,
            };
            run_privileged(tool, &args, &scratch, os, half, on_event).await
        };
        let done = match done {
            Ok(done) => done,
            Err(stopped) => {
                // FR-141 P2's follow-up — a refusal the script words itself
                // keeps nothing: a Retry would meet it again, and its words
                // may tell the person to delete the device it enrolled.
                if stopped.keep {
                    keep_unplaced(scratch, &made);
                }
                return Err(stopped.failure);
            }
        };
        // FR-129 B2 — the half's success is not the config's placement: on
        // macOS the script skips the root half with only a warning when the
        // package installed no LaunchDaemon. A root-owned config this attempt
        // enrolled must be where its daemon reads it, or the token spent on it
        // bought nothing; kept for a Retry, never shredded unplaced.
        if let Some(problem) =
            placement_problem(has_root_config, ud::system_config_path().is_file())
        {
            keep_unplaced(scratch, &made);
            return Err(steps.fail(ErrorCode::MsiFatal, Said(problem)));
        }
        steps.ok();
        // Placed: the file has done its job.
        scratch.shred_config();
        // F1 — a cancel that came while the half ran (or the moment after):
        // it ran to its end, and the install stops here, saying so.
        if done.cancelled_late || cancel_requested() {
            match cancelled_after_privileged(scope, layout) {
                LateCancel::Stop(words) => {
                    keep_after_privileged(&made);
                    return Err(steps.cancelled_with(words));
                }
                // FR-141 P2's follow-up — a one-row Mac's half was its whole
                // install, so it ends as done, keeping nothing: no Retry then
                // meets the reinstall guard (#4133) over its own Mac.
                LateCancel::Finish(words) => warn(on_event, words),
            }
        }
    }

    // --- FR-141 P2: a one-row Mac is done here ------------------------------
    // No person's enrollment and no user half: the package's guard started
    // root's service, which starts the screen worker in the person's session,
    // and a LaunchAgent started beside it would serve the row twice (#4092).
    if one_row {
        let (agent_id, tenant_id) = made
            .root_half_ids
            .clone()
            .ok_or_else(|| {
                Said(
                    "this Mac's root service was not enrolled (a bug: the one-row install \
                     reached its end without it)"
                        .to_string(),
                )
            })
            .or_fail(ErrorCode::Other)?;
        return Ok(finish_install(
            on_event,
            os,
            role,
            scope,
            (agent_id, tenant_id),
            ud::SYSTEM_CONFIG.to_string(),
            None,
            true,
            scratch,
        ));
    }

    // --- Step 4 (per-user): enroll in-process, as the person -------------
    if scope == Scope::PerUser {
        steps.begin(StepId::Enroll);
        if let Err(e) = check_cancel() {
            keep_after_privileged(&made);
            return Err(e);
        }
        emit(on_event, ProgressEvent::EnrollStarted);
        // F4 — a config there that does not load is said, recovered from its
        // last good copy when it can be, and kept aside. #3116 — one this
        // person may not read (left root's by an old `sudo` install) stops
        // the install here, before the enroll spends the token.
        let existing = match crate::enroll_step::read_existing(&config_path) {
            Ok(existing) => existing,
            Err(said) => {
                keep_after_privileged(&made);
                return Err(steps.fail(
                    ErrorCode::ConfigWrite,
                    Said(format!(
                        "{said} It belongs to another account: give it back to yours (sudo chown \
                         \"$USER\" '{}') or remove it, then retry. Nothing was enrolled, and the \
                         enrollment token is still unused.",
                        config_path.display()
                    )),
                ));
            }
        };
        if let Some(message) = existing.warning.clone() {
            warn(on_event, message);
        }
        let reusable =
            kept_ids.filter(|(agent_id, _)| enrollment_in(existing.cfg.as_ref(), agent_id));
        match reusable {
            Some((agent_id, tenant_id)) => {
                warn(
                    on_event,
                    "reusing the enrollment from the previous attempt (its token was already spent)".to_string(),
                );
                emit_enrolled(on_event, "agent", &agent_id, &tenant_id);
                made.ids = Some((agent_id, tenant_id));
            }
            None => {
                let enrolled = crate::enroll_step::enroll_folded(
                    &config_path,
                    existing.cfg,
                    &server,
                    &token,
                    &device_name,
                    install_info(Scope::PerUser),
                    crate::enroll_step::ENROLL,
                )
                .await;
                let crate::enroll_step::Enrolled {
                    mut cfg,
                    outcome,
                    previous_row,
                } = match enrolled {
                    Ok(e) => e,
                    Err(e) => {
                        keep_after_privileged(&made);
                        let advice = enroll_advice(&e, root_half);
                        return Err(steps.fail(enroll_error_code(&e), e).advise(advice));
                    }
                };
                let note = crate::enroll_step::finish(
                    &mut cfg,
                    &outcome,
                    false,
                    &device_options(os, &advanced),
                    overlay_default(os, scope),
                )
                .map_err(Said)
                .or_fail(ErrorCode::AdvancedOptions)?;
                if let Some(message) = note {
                    warn(on_event, message);
                }
                if let Some(row) = &previous_row {
                    warn(
                        on_event,
                        roomlerd::enrollment::describe_previous_row(row, &cfg.agent_id),
                    );
                }
                if let Some(message) = give_netstack_port(os, &mut cfg) {
                    warn(on_event, message);
                }
                roomlerd::config::save(&config_path, &cfg)
                    .context("write config.toml")
                    .or_fail(ErrorCode::ConfigWrite)?;
                // The device this install enrolled: on an org added beside the
                // primary, that org's row, never the primary's.
                let (agent_id, tenant_id) = roomlerd::enrollment::enrolled_identity(&cfg, &outcome);
                emit_enrolled(on_event, "agent", &agent_id, &tenant_id);
                made.ids = Some((agent_id, tenant_id));
            }
        }
        steps.ok();
    }

    // --- Step 5: the user half, as the person ----------------------------
    // (No diagnostics step of its own: #3432's tracker names it.)
    steps.begin(StepId::UserSteps);
    let (agent_id, tenant_id) = made
        .ids
        .clone()
        .ok_or_else(|| {
            Said(
                "no enrollment was made (a bug: the pipeline reached the user half without one)"
                    .to_string(),
            )
        })
        .or_fail(ErrorCode::Other)?;
    if root_half && made.root_half_ids.is_none() {
        return Err(steps.fail(
            ErrorCode::Other,
            Said(
                "the root half was not enrolled (a bug: the pipeline reached the user half \
                 without it)"
                    .to_string(),
            ),
        ));
    }
    if let Err(e) = check_cancel() {
        keep_after_privileged(&made);
        return Err(e);
    }
    // The per-user unit cannot start, wherever its sandbox applies, until the
    // daemon's folders exist; `roomlerd enroll` would have made them, this
    // process's enrollment does not (`ud::unit_folders`). Here rather than at
    // the save, so that a Retry that reuses the enrollment makes them too.
    if scope == Scope::PerUser
        && let Err(e) = ud::make_unit_folders()
    {
        warn(
            on_event,
            format!(
                "{e}. The service cannot start where its sandbox applies until that folder exists."
            ),
        );
    }
    emit(
        on_event,
        ProgressEvent::ScriptHalfStarted {
            half: Half::User.wire().to_string(),
            tool: Tool::Sh.wire().to_string(),
        },
    );
    let user_args = ud::user_args(&scratch.script, scope);
    let run = match ud::run_half(
        &user_args,
        Half::User,
        on_event,
        ud::USER_BUDGET,
        &crate::CANCEL_REQUESTED,
    )
    .await
    {
        Ok(run) => run,
        Err(e) => {
            keep_after_privileged(&made);
            let yourself = format!(
                "The daemon is installed and enrolled; run `sh {} --user-steps --role daemon{}` \
                 yourself.",
                scratch.script.display(),
                if scope == Scope::System {
                    " --system"
                } else {
                    ""
                }
            );
            return Err(steps
                .fail(
                    ErrorCode::Other,
                    anyhow::Error::from(e).context("the user steps could not start"),
                )
                .advise(yourself.as_str()));
        }
    };
    match ud::classify(Tool::Sh, &run) {
        HalfOutcome::Exited(0) => emit(
            on_event,
            ProgressEvent::ScriptHalfDone {
                half: Half::User.wire().to_string(),
                code: 0,
            },
        ),
        HalfOutcome::Exited(code) => {
            emit(
                on_event,
                ProgressEvent::ScriptHalfDone {
                    half: Half::User.wire().to_string(),
                    code,
                },
            );
            keep_after_privileged(&made);
            check_cancel()?;
            return Err(steps.fail(
                ErrorCode::Other,
                Said(format!(
                    "the user steps failed (exit {code}): {}. The daemon is installed and enrolled; Retry runs the steps again without enrolling twice.",
                    last_line(&run.stderr_tail)
                )),
            ));
        }
        HalfOutcome::Cancelled | HalfOutcome::Unavailable(_) => {
            keep_after_privileged(&made);
            return Err(check_cancel().err().unwrap_or_else(|| {
                steps.fail(
                    ErrorCode::Other,
                    Said("the user steps did not run".to_string()),
                )
            }));
        }
    }
    steps.ok();

    // --- Done ------------------------------------------------------------
    let root_half_report = made
        .root_half_ids
        .map(|(principal_id, tenant_id)| RootHalfReport {
            principal_id,
            tenant_id,
            name: crate::role::root_half_name(&device_name),
            config_path: ud::SYSTEM_CONFIG.to_string(),
        });
    Ok(finish_install(
        on_event,
        os,
        role,
        scope,
        (agent_id, tenant_id),
        config_path.display().to_string(),
        root_half_report,
        false,
        scratch,
    ))
}

/// The end of an install that ran to it: the page told, the steps closed,
/// nothing kept for a Retry, and the report. `principal` is the device the
/// install made: the person's or a system scope's, or a one-row Mac's root
/// service (FR-141 P2, `one_row`), whose config is root's and whose flavour
/// is the system's; `root_half` is FR-129 B2's second device.
#[allow(clippy::too_many_arguments)]
fn finish_install(
    on_event: &Channel<ProgressEvent>,
    os: HostOs,
    role: Role,
    scope: Scope,
    (principal_id, tenant_id): (String, String),
    config_path: String,
    root_half: Option<RootHalfReport>,
    one_row: bool,
    scratch: Scratch,
) -> DoneReport {
    emit(on_event, ProgressEvent::Done);
    Steps::global().done();
    ud::clear_kept();
    let binary = ud::daemon_binary(os);
    let tag = ud::installed_version(&binary)
        .map(|v| format!("agent-v{v}"))
        .unwrap_or_else(|| "(unknown)".to_string());
    let cli = ud::cli_binary(os).filter(|p| p.is_file());
    let cli_included = match os {
        HostOs::Linux => Some(cli.is_some()),
        _ => None,
    };
    drop(scratch);
    let flavour = if one_row { Scope::System } else { scope };

    DoneReport {
        warnings: Steps::global().warnings(),
        principal_kind: "agent".to_string(),
        principal_id,
        tenant_id,
        tag,
        role,
        flavour: Some(flavour.wire().to_string()),
        binary_path: cli.map(|p| p.display().to_string()),
        config_path: Some(config_path),
        path_updated: None,
        shortcut_created: None,
        cli_included,
        desktop_installed: Some(ud::companion_present(os)),
        anchored: None,
        root_half,
        one_row,
    }
}

/// Step 2 for a Linux system scope: the enroll B1 made, into a fresh scratch
/// file — the running root daemon asked first which device it is, the machine
/// id derived from the system config's path, the fresh config finished with
/// the person's options, and a new device row said.
#[allow(clippy::too_many_arguments)]
async fn enroll_system(
    server: &str,
    token: &str,
    device_name: &str,
    config_path: &std::path::Path,
    install: roomlerd::enrollment::InstallInfo,
    options: &AdvancedOptions,
    overlay_default: Option<bool>,
    on_event: &Channel<ProgressEvent>,
) -> Result<(Scratch, (String, String)), Failure> {
    let steps = Steps::global();
    let s = Scratch::create().or_fail(ErrorCode::ConfigWrite)?;
    // F3 — which device the root daemon here is, before the enroll makes one
    // (it may make ANOTHER: see below).
    let root = if ud::system_config_path().is_file() {
        crate::root_identity::query().await
    } else {
        None
    };
    // `existing: None` on purpose — root's config is unreadable here; the
    // privileged half folds into it (#2338).
    let crate::enroll_step::Enrolled {
        mut cfg, outcome, ..
    } = crate::enroll_step::enroll_folded(
        config_path,
        None,
        server,
        token,
        device_name,
        install,
        crate::enroll_step::ENROLL,
    )
    .await
    .map_err(|e| {
        let advice = enroll_advice(&e, false);
        steps.fail(enroll_error_code(&e), e).advise(advice)
    })?;
    crate::enroll_step::finish(&mut cfg, &outcome, false, options, overlay_default)
        .map_err(Said)
        .or_fail(ErrorCode::AdvancedOptions)?;
    roomlerd::config::save(&s.config_from(), &cfg)
        .context("write the enrolled config")
        .or_fail(ErrorCode::ConfigWrite)?;
    if let Some(message) = root
        .as_ref()
        .and_then(|r| r.new_row_warning(&cfg.agent_id, &cfg.tenant_id))
    {
        // The privileged half retires the key the previous row still claims
        // (`adopt-enrollment`); this says so first.
        warn(on_event, message);
    }
    let ids = (cfg.agent_id.clone(), cfg.tenant_id.clone());
    Ok((s, ids))
}

/// FR-129 B2 — step 2 for the macOS root half: its own enrollment, with its
/// own token, under its own name (`<name>-daemon`, as the terminal names it)
/// and a machine id from the hardware, so a reinstall finds its row however
/// the network has renamed the Mac since; the fresh config finished with the
/// overlay on, and saved to the scratch file the privileged half places (and
/// folds into the root half's existing config on a reinstall). Nothing here
/// reads or copies the person's config: the two halves never share a key
/// (`wg_key_taken_by_other` would refuse the second), and the root daemon
/// mints its own at its first start.
///
/// FR-141 P2 — `one_row`: root's daemon is the Mac's ONE row, so it enrolls
/// with the install's one token under the device's own name (D9-A, as the
/// terminal's `install.sh --one-row` names it) and its config carries the two
/// one-row switches ([`root_half_config`]); the machine id is the root
/// half's, from the hardware, for the same reasons.
async fn enroll_root_half(
    server: &str,
    token: &str,
    device_name: &str,
    install: roomlerd::enrollment::InstallInfo,
    options: &AdvancedOptions,
    one_row: bool,
    on_event: &Channel<ProgressEvent>,
) -> Result<(Scratch, (String, String)), Failure> {
    let steps = Steps::global();
    let s = Scratch::create().or_fail(ErrorCode::ConfigWrite)?;
    let id = roomlerd::machine::resolve_root_half_machine_id(
        roomlerd::machine::read_mac_hardware(),
        random_bytes,
    );
    tracing::info!(
        from_hardware = id.from_hardware,
        "the root half's machine fingerprint"
    );
    if let Some(note) = &id.note {
        warn(on_event, note.clone());
    }
    let name = if one_row {
        device_name.to_string()
    } else {
        crate::role::root_half_name(device_name)
    };
    let crate::enroll_step::Enrolled { cfg, .. } = crate::enroll_step::enroll_fresh_as(
        server,
        token,
        &name,
        &id.machine_id,
        install,
        crate::enroll_step::ENROLL,
    )
    .await
    .map_err(|e| {
        let advice = enroll_advice(&e, false);
        let failed = steps.fail(enroll_error_code(&e), e).advise(advice);
        // A one-row Mac's enroll is the install's only one: no half
        // of it came first or comes after (rule 5).
        if one_row {
            failed
        } else {
            failed.advise(ROOT_HALF_STOPPED)
        }
    })?;
    let cfg = root_half_config(cfg, options, one_row)
        .map_err(Said)
        .or_fail(ErrorCode::AdvancedOptions)?;
    roomlerd::config::save(&s.config_from(), &cfg)
        .context("write the root half's enrolled config")
        .or_fail(ErrorCode::ConfigWrite)?;
    let ids = (cfg.agent_id.clone(), cfg.tenant_id.clone());
    Ok((s, ids))
}

/// FR-129 B2 — the root half's config, from ITS OWN fresh enrollment and the
/// root half's options only: the overlay on, the overlay's routes as given.
/// It takes no config to start from, so it cannot inherit the person's
/// WireGuard key; the key is minted by the root daemon at its first
/// overlay-enabled start (or kept from the root half's own previous config by
/// the fold in the privileged half).
///
/// FR-141 P2 — `one_row` adds what `roomlerd enroll --one-row` writes beside
/// the enrollment (FR-43 P3d), so root's first start is already the Mac's
/// one row: its supervisor on (`macos_supervise_gui_worker`) and the worker
/// holding no enrollment of its own (`macos_one_row`).
fn root_half_config(
    fresh: roomlerd::config::AgentConfig,
    options: &AdvancedOptions,
    one_row: bool,
) -> Result<roomlerd::config::AgentConfig, String> {
    let mut cfg = fresh;
    crate::enroll_step::finish(
        &mut cfg,
        &roomlerd::enrollment::EnrollOutcome::FreshPrimary,
        false,
        options,
        Some(true),
    )?;
    if one_row {
        cfg.macos_supervise_gui_worker = true;
        cfg.macos_one_row = true;
    }
    Ok(cfg)
}

/// FR-141 P2 — the Advanced options for a one-row Mac's root service: ALL of
/// them, since it is the one device (the session consent and the tunnel
/// mesh's subnets with the overlay's), and the overlay on, the reason the
/// form exists. B2 split them between two devices
/// ([`device_options`], [`root_half_options`]).
pub fn one_row_options(advanced: &AdvancedOptions) -> AdvancedOptions {
    AdvancedOptions {
        overlay_enabled: Some(true),
        ..advanced.clone()
    }
}

/// 32 bytes from the OS's generator, for a one-time machine id: two v4 UUIDs
/// (each `getrandom`'s), the only generator this crate already links.
fn random_bytes() -> [u8; 32] {
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    out[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    out
}

/// FR-129 B2 — said at the preflight when the install adds the root half: a
/// Mac is two devices, and each counts against the plan.
fn two_devices_note(device_name: &str) -> String {
    format!(
        "This Mac joins as two devices: \"{device_name}\" for the screen (your session) and \"{}\" for the private network (a root service that owns the mesh's interface). Each counts as a device on the organization's plan.",
        crate::role::root_half_name(device_name)
    )
}

/// FR-129 B2 — after a privileged half that reported success: the root-owned
/// config this attempt enrolled (`enrolled_root_config`) is not where its
/// daemon reads it (`placed` is false). Said, so the person knows the
/// enrollment is kept for a Retry rather than lost. A belt: on a reinstall
/// the previous config stands there and this cannot tell the two apart.
fn placement_problem(enrolled_root_config: bool, placed: bool) -> Option<String> {
    (enrolled_root_config && !placed).then(|| {
        format!(
            "the administrator steps finished, but the enrolled config was not placed at {} — see \
             the lines above (on a Mac: did the package install its LaunchDaemon?). The \
             enrollment is kept: Retry places it without enrolling again.",
            ud::SYSTEM_CONFIG
        )
    })
}

/// F1 — what a cancel that came after the administrator steps had started
/// does to the install: they ran to the end either way.
#[derive(Debug, PartialEq, Eq)]
pub enum LateCancel {
    /// The install stops here, and the words say what the steps left.
    Stop(String),
    /// FR-141 P2's follow-up — the steps were the whole install (a one-row
    /// Mac's): it ends as done, and the words are its warning.
    Finish(String),
}

/// F1 — the install stopped by a cancel that came after the administrator
/// steps had started: they ran to the end, and this says what that left.
///
/// FR-141 P2's follow-up (F2) — on a one-row Mac those steps were the whole
/// install ([`finish_install`] only reports), so it ends as done, with these
/// words as its warning, and keeps nothing. Stopped, it kept the attempt for
/// a Retry, and that Retry met the reinstall guard (#4133) over the Mac this
/// run had just made one device: the Done page never showed.
pub fn cancelled_after_privileged(scope: Scope, layout: Layout) -> LateCancel {
    match (scope, layout) {
        (Scope::System, _) => LateCancel::Stop("Cancelled after the administrator steps had started. A step running as root cannot be stopped from here, so they ran to the end: the package is installed and this device is enrolled, its service running. Nothing else was done. Retry finishes the install without asking for the password or a token again.".to_string()),
        (Scope::PerUser, Layout::TwoRows) => LateCancel::Stop("Cancelled after the administrator steps had started. A step running as root cannot be stopped from here, so they ran to the end: the package is installed and this Mac's private network (its root half) is enrolled, its service running, but the screen half is not enrolled yet. Retry finishes the install without asking for the password or the private network's token again.".to_string()),
        (Scope::PerUser, Layout::OneRow) => LateCancel::Finish("Cancelled after the administrator steps had started. A step running as root cannot be stopped from here, so they ran to the end, and they were this Mac's whole install: the package is installed and this Mac is enrolled as one device, its root service running. Nothing was left to stop, so the install is done.".to_string()),
        (Scope::PerUser, Layout::Device) => LateCancel::Stop("Cancelled after the administrator steps had started. A step running as root cannot be stopped from here, so they ran to the end: the package is installed, but this device is not enrolled yet. Retry finishes the install without asking for the password again.".to_string()),
    }
}

/// What the administrator steps' words name: the install they ran for.
#[derive(Clone, Copy, Debug)]
pub struct HalfFor<'a> {
    pub scope: Scope,
    pub layout: Layout,
    /// The server the person chose, for a command they can paste.
    pub server: &'a str,
    /// The device's name, for a device the words tell them to delete.
    pub device_name: &'a str,
}

/// The words when the person cancelled the administrator prompt: nothing was
/// installed.
///
/// FR-141 P2's follow-up (F3) — where the enrollment came before the prompt (a
/// system scope's device, a Mac's root half, a one-row Mac), it used its token
/// already. The attempt is kept, so a Retry in this window reuses it; closing
/// the window drops it ([`ud::clear_kept`]), and the next install then needs a
/// new token. A person's own device enrolls after the prompt: its words stay.
pub fn prompt_cancelled(scope: Scope, layout: Layout) -> String {
    const RETRY: &str = "Retry in this window and enter your password: it reuses that \
                         enrollment, with no new token. Closing the window drops that \
                         enrollment, and the next install then needs a new";
    match (scope, layout) {
        (Scope::PerUser, Layout::Device) => "cancelled at the administrator prompt — nothing \
             was installed. Try again and enter your password, or pick the tunnel client, which \
             needs none."
            .to_string(),
        (Scope::PerUser, Layout::TwoRows) => format!(
            "cancelled at the administrator prompt — nothing was installed, but the enrollment \
             before it used the private network's token: this Mac's root half is enrolled, not \
             installed yet, and the screen's token is not used yet. {RETRY} private-network \
             token."
        ),
        // One device (rule 5): no half, and no second token.
        (Scope::PerUser, Layout::OneRow) => format!(
            "cancelled at the administrator prompt — nothing was installed, but the enrollment \
             before it used the token: this Mac is enrolled as one device, not installed yet. \
             {RETRY} token."
        ),
        (Scope::System, _) => format!(
            "cancelled at the administrator prompt — nothing was installed, but the enrollment \
             before it used the token: this device is enrolled, not installed yet. {RETRY} token."
        ),
    }
}

/// What the person reads when the administrator steps exited with a failure,
/// and whether the attempt is kept for a Retry.
#[derive(Debug)]
pub struct ExitWords {
    pub words: String,
    pub keep: bool,
}

/// The words for the administrator steps' exit with `code` (not 0), from the
/// last lines they wrote to stderr; `cancelled` when a cancel came while they
/// ran.
///
/// FR-141 P2's follow-up — a refusal the script words itself
/// ([`ud::HalfRefusal`], F1 and F3) is said as its own case and keeps
/// nothing: the steps stopped before they changed anything, and a Retry would
/// meet the refusal again. Any other failure keeps the attempt for a Retry,
/// and where the enrollment came before the steps, the words say what it used
/// (F3): a Retry in this window reuses it, and a close drops it.
pub fn privileged_exit(half: &HalfFor, code: i32, cancelled: bool, stderr_tail: &str) -> ExitWords {
    if let Some(words) = ud::HalfRefusal::read(stderr_tail).and_then(|r| half_refused(half, r)) {
        return ExitWords { words, keep: false };
    }
    // What the enrollment before the steps used, and what a new start then
    // needs. A person's own device enrolls after them.
    let used = match (half.scope, half.layout) {
        (Scope::PerUser, Layout::Device) => None,
        (Scope::PerUser, Layout::TwoRows) => Some((
            "the private network's token (the screen's is not used yet)",
            "a new private-network token",
        )),
        _ => Some(("the token", "a new token")),
    };
    let words = match (cancelled, used) {
        (true, _) => format!(
            "Cancelled while the administrator steps were running — a step running as root cannot be stopped from here — and they failed (exit {code}): see the lines above. Retry runs them again{}.",
            if used.is_some() {
                " with the same enrollment"
            } else {
                ""
            }
        ),
        (false, None) => format!(
            "the privileged install steps failed (exit {code}) — see the lines above. Nothing was enrolled on this side that a Retry cannot reuse."
        ),
        (false, Some((used, new))) => format!(
            "the privileged install steps failed (exit {code}) — see the lines above. The enrollment before them used {used}: Retry in this window runs them again with that enrollment and needs no new token. Closing the window drops it, and the next install then needs {new}."
        ),
    };
    ExitWords { words, keep: true }
}

/// FR-141 P2's follow-up (F1, F3) — the words for a refusal the script words
/// itself, by this install's layout: the steps stopped before they changed
/// anything, so a Retry will not help; what the enrollment before them used;
/// and the person's road, as commands for the server they chose. `None` for a
/// refusal this layout's half never writes, which then reads as any failure.
fn half_refused(half: &HalfFor, refusal: ud::HalfRefusal) -> Option<String> {
    let script = format!(
        "curl -fsSL {}/api/setup/install.sh | sh -s --",
        crate::reinstall_guard::terminal_server(half.server)
    );
    let name = half.device_name;
    match (half.layout, refusal) {
        // F1 — the two-row half (FR-129 B2) over a root config that is one
        // row already: an attempt left half-placed, a one-row Mac removed with
        // --keep-config, or one whose daemon missed the reinstall guard. In
        // one organization its enrollment took that Mac's own row (both use
        // the hardware's machine id), which comes back online when the Mac is
        // finished as one device; in another it made a row that stays offline.
        (Layout::TwoRows, ud::HalfRefusal::OneRowAlready) => Some(format!(
            "This Mac is set up as one device already: its root config makes the root service hold the enrollment and start the screen worker in your session, so the two devices this install adds cannot run beside it. The administrator steps stopped before they changed anything. Retrying will not help. To finish this Mac as one device, run `{script} --role daemon --one-row` in Terminal: with no token, it installs only the package. To remove it instead, run `{script} --uninstall`, then start Roomler Setup again. The enrollment before these steps used the private network's token (the screen's is not used): if the device «{}» stays offline after that, delete it in the device list.",
            crate::role::root_half_name(name)
        )),
        // F3 — the one-row half's two refusals (`install_macos_one_row_half`).
        // One device in the words (rule 5).
        (Layout::OneRow, ud::HalfRefusal::OneRowAlready) => Some(format!(
            "This Mac is one device already, under another enrollment (another organization, or one made in Terminal), so the administrator steps stopped before they changed anything, and it stays as it was. Retrying will not help. The enrollment before these steps used the token, for a device this Mac will not run: delete the offline device «{name}» in the device list. To install this Mac here instead, remove Roomler with `{script} --uninstall` in Terminal, then start Roomler Setup again with a new token."
        )),
        (Layout::OneRow, ud::HalfRefusal::RowOfItsOwn) => Some(format!(
            "This Mac's root service is enrolled already, as a device of its own, so the Mac keeps the layout it has: the administrator steps stopped before they changed anything. Retrying will not help. The enrollment before these steps used the token, for a device this Mac will not run: delete the offline device «{name}» in the device list. To make the Mac one device as it is, run `sudo roomlerd one-row` in Terminal: it says its plan and asks first, and `sudo roomlerd one-row --revert` puts the Mac back."
        )),
        _ => None,
    }
}

/// What a refused enrollment adds to its words for this install (#3432).
/// Keyed on the server's answer as a type (`EnrollRejected` and its status),
/// never on its text; the server's own sentence is in the words already. A 401
/// is the token: one works once (a Retry of an attempt that spent it, a token
/// used twice) and expires. A 403 after a Mac's root half took a device is
/// most likely the plan's device limit (FR-129 B2): a Mac is two devices, and
/// the second may not fit.
fn enroll_advice(e: &anyhow::Error, after_root_half: bool) -> Option<&'static str> {
    let rejected = e
        .chain()
        .find_map(|c| c.downcast_ref::<roomlerd::enrollment::EnrollRejected>())?;
    match rejected.status {
        reqwest::StatusCode::UNAUTHORIZED => Some(
            "An enrollment token works once, and expires: get a new one (or pair again) and Retry.",
        ),
        reqwest::StatusCode::FORBIDDEN if after_root_half => Some(
            "If it is the plan's device limit: this Mac is two devices, and its private-network \
             half took the last free one. Remove a device or upgrade the plan, then Retry, which \
             reuses the private network's enrollment.",
        ),
        _ => None,
    }
}

/// FR-129 B2 — the root half's enroll refused: said as the private network's,
/// since it comes first — before the administrator steps, and before the
/// person's own half is enrolled.
const ROOT_HALF_STOPPED: &str =
    "This was the private network's root half: the install stopped before the administrator steps.";

/// What the privileged half did, when it did not fail.
#[derive(Debug)]
struct PrivilegedDone {
    /// A cancel came after the half had started: it ran to its end anyway.
    cancelled_late: bool,
}

/// The privileged half did not finish: the failure, and whether the attempt
/// is kept for a Retry.
struct HalfStopped {
    failure: Failure,
    keep: bool,
}

impl From<Failure> for HalfStopped {
    fn from(failure: Failure) -> Self {
        HalfStopped {
            failure,
            keep: true,
        }
    }
}

/// The privileged half under the prompt tool, with the terminal fallback.
async fn run_privileged(
    tool: Tool,
    args: &[OsString],
    scratch: &Scratch,
    os: HostOs,
    half: HalfFor<'_>,
    on_event: &Channel<ProgressEvent>,
) -> Result<PrivilegedDone, HalfStopped> {
    let files = scratch.half_files();
    let cmd = ud::prompt_command(tool, &files, args);
    emit(
        on_event,
        ProgressEvent::ScriptHalfStarted {
            half: Half::Privileged.wire().to_string(),
            tool: tool.wire().to_string(),
        },
    );
    let (outcome, cancelled_late, stderr_tail) = match ud::run_privileged_half(
        &cmd,
        &files,
        on_event,
        ud::PRIVILEGED_BUDGET,
        &crate::CANCEL_REQUESTED,
    )
    .await
    {
        Ok(run) => (
            ud::classify(tool, &run),
            run.cancelled_late,
            run.stderr_tail,
        ),
        Err(e) => (
            HalfOutcome::Unavailable(ud::spawn_failure(tool, &e)),
            false,
            String::new(),
        ),
    };
    match outcome {
        HalfOutcome::Exited(0) => {
            emit(
                on_event,
                ProgressEvent::ScriptHalfDone {
                    half: Half::Privileged.wire().to_string(),
                    code: 0,
                },
            );
            Ok(PrivilegedDone { cancelled_late })
        }
        HalfOutcome::Exited(code) => {
            emit(
                on_event,
                ProgressEvent::ScriptHalfDone {
                    half: Half::Privileged.wire().to_string(),
                    code,
                },
            );
            // `fail` records a cancel when the flag is set; the message
            // says both, since the half ran on and failed regardless.
            let exit = privileged_exit(
                &half,
                code,
                cancelled_late || cancel_requested(),
                &stderr_tail,
            );
            Err(HalfStopped {
                failure: Steps::global().fail(ErrorCode::MsiFatal, Said(exit.words)),
                keep: exit.keep,
            })
        }
        HalfOutcome::Cancelled => {
            emit(
                on_event,
                ProgressEvent::ElevationCancelled {
                    half: Half::Privileged.wire().to_string(),
                },
            );
            Err(Steps::global()
                .cancelled_with(prompt_cancelled(half.scope, half.layout))
                .into())
        }
        HalfOutcome::Unavailable(reason) => terminal_fallback(
            args,
            reason,
            os,
            half.scope,
            half.layout != Layout::Device,
            on_event,
        )
        .await
        .map(|()| PrivilegedDone {
            cancelled_late: false,
        })
        .map_err(HalfStopped::from),
    }
}

/// No prompt could be shown: the same half as a command the person runs in
/// a terminal (no secret on it), then a wait for their word, then a check
/// that the daemon is there.
async fn terminal_fallback(
    args: &[OsString],
    reason: String,
    os: HostOs,
    scope: Scope,
    root_config: bool,
    on_event: &Channel<ProgressEvent>,
) -> Result<(), Failure> {
    let steps = Steps::global();
    let command = ud::terminal_command(args);
    tracing::warn!(%reason, "no administrator prompt; showing the terminal command");
    emit(
        on_event,
        ProgressEvent::ElevationUnavailable { command, reason },
    );
    emit(
        on_event,
        ProgressEvent::ScriptHalfStarted {
            half: Half::Privileged.wire().to_string(),
            tool: Tool::Terminal.wire().to_string(),
        },
    );
    let mut confirmed = ud::confirm_arm();
    let started = Instant::now();
    loop {
        tokio::select! {
            res = &mut confirmed => {
                if res.is_err() {
                    return Err(steps.fail(
                        ErrorCode::Other,
                        Said("the terminal step was abandoned".to_string()),
                    ));
                }
                break;
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                check_cancel()?;
                if started.elapsed() > ud::TERMINAL_BUDGET {
                    return Err(steps.fail(
                        ErrorCode::Other,
                        Said(format!(
                            "no confirmation within {} minutes that the terminal command ran",
                            ud::TERMINAL_BUDGET.as_secs() / 60
                        )),
                    ));
                }
            }
        }
    }
    // Their word, checked.
    let binary = ud::daemon_binary(os);
    if !binary.is_file() {
        return Err(steps.fail(
            ErrorCode::Other,
            Said(format!(
                "the daemon is not installed yet ({} is missing): run the command shown, then click Continue",
                binary.display()
            )),
        ));
    }
    if (scope == Scope::System || root_config) && !ud::system_config_path().is_file() {
        return Err(steps.fail(
            ErrorCode::Other,
            Said(format!(
                "the enrolled config was not placed ({} is missing): run the command shown, then click Continue",
                ud::SYSTEM_CONFIG
            )),
        ));
    }
    emit(
        on_event,
        ProgressEvent::ScriptHalfDone {
            half: Half::Privileged.wire().to_string(),
            code: 0,
        },
    );
    Ok(())
}

/// A Linux per-user daemon that joins the overlay needs the userspace
/// netstack's loopback port: it has no CAP_NET_ADMIN under its unit, and
/// without the port it joins nothing (#2493's lesson for secondaries,
/// applied to the primary). Picked as the secondaries' are; a band with no
/// free port is said, never silently skipped. A note for the person when
/// something is worth saying.
fn give_netstack_port(os: HostOs, cfg: &mut roomlerd::config::AgentConfig) -> Option<String> {
    if os != HostOs::Linux || !cfg.overlay_enabled || cfg.netstack_socks_port.is_some() {
        return None;
    }
    match roomlerd::org_join::pick_primary_netstack_port(cfg) {
        Some(port) => {
            if let Err(e) =
                roomlerd::config_surface::apply(cfg, "netstack_socks_port", Some(&port.to_string()))
            {
                return Some(format!(
                    "could not set the overlay's loopback port ({e}); the mesh will not come up until `netstack_socks_port` is set"
                ));
            }
            tracing::info!(port, "per-user Linux daemon: overlay through the netstack on 127.0.0.1");
            None
        }
        None => Some(
            "no free loopback port for the overlay's SOCKS5 front (10800–10899 all taken); the mesh will not come up until `netstack_socks_port` is set"
                .to_string(),
        ),
    }
}

/// The preflight row's words: what is here already and what this install
/// does to it, as a person reads them. The package is replaced; an
/// enrollment of the other scope stays beside it, which
/// [`other_scope_warning`] says. On macOS the root config is the root
/// half's (FR-129 B2).
pub fn label_existing(d: &ud::UnixDetect, os: HostOs) -> String {
    let version = match d.daemon_version.as_deref() {
        Some(v) => format!("version {v}"),
        None => "version unknown".to_string(),
    };
    let root = if os == HostOs::Macos {
        "in its root half (the private network)"
    } else {
        "as a system daemon"
    };
    let enrolled = match (d.per_user_config, d.system_config) {
        (true, true) => format!("enrolled for you and {root}"),
        (true, false) => "enrolled for you".to_string(),
        (false, true) => format!("enrolled {root}"),
        (false, false) => "not enrolled".to_string(),
    };
    match (d.daemon_installed, d.per_user_config || d.system_config) {
        (false, false) => "Roomler is not installed here yet".to_string(),
        (false, true) => format!("Roomler was removed from here, but it is still {enrolled}"),
        (true, _) => {
            format!("Roomler is installed here ({version}), {enrolled}: this install replaces it")
        }
    }
}

/// Installing one scope beside an enrollment of the other: said, not
/// refused — the person may want exactly that, or may be about to run two
/// daemons on one machine without knowing it. Not on macOS, where the two
/// are the design: the person's half and the root half (FR-129 B2).
pub fn other_scope_warning(d: &ud::UnixDetect, scope: Scope, os: HostOs) -> Option<String> {
    if os == HostOs::Macos {
        return None;
    }
    match scope {
        Scope::System if d.per_user_config => Some(
            "A per-user daemon is already enrolled on this machine. The system daemon installs beside it, as a second device; stop or uninstall the per-user one if you want only one."
                .to_string(),
        ),
        Scope::PerUser if d.system_config => Some(
            "A system (root) daemon is already enrolled on this machine. The per-user daemon installs beside it, as a second device; stop or uninstall the system one if you want only one."
                .to_string(),
        ),
        _ => None,
    }
}

fn emit_enrolled(
    on_event: &Channel<ProgressEvent>,
    principal_kind: &str,
    agent_id: &str,
    tenant_id: &str,
) {
    emit(
        on_event,
        ProgressEvent::EnrollOk {
            principal_kind: principal_kind.into(),
            principal_id: agent_id.to_string(),
            tenant_id: tenant_id.to_string(),
        },
    );
}

fn warn(on_event: &Channel<ProgressEvent>, message: String) {
    emit(on_event, ProgressEvent::PreflightWarning { message });
}

fn last_line(text: &str) -> &str {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("(no output)")
}

fn emit(channel: &Channel<ProgressEvent>, event: ProgressEvent) {
    replay_log().push(event.clone());
    // #3590: the checklist hears it (a warning gets its row, a step its words).
    Steps::global().saw(&event);
    let _ = channel.send(event);
}

fn check_cancel() -> Result<(), Failure> {
    if crate::CANCEL_REQUESTED.load(Ordering::SeqCst) {
        Err(Steps::global().cancelled())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The overlay box per OS and scope: on for both Linux scopes, untouched
    /// on macOS.
    #[test]
    fn overlay_default_per_os_and_scope() {
        assert_eq!(overlay_default(HostOs::Linux, Scope::System), Some(true));
        assert_eq!(overlay_default(HostOs::Linux, Scope::PerUser), Some(true));
        assert_eq!(overlay_default(HostOs::Macos, Scope::PerUser), None);
    }

    /// The preflight's words, and the warning for the other scope.
    #[test]
    fn existing_label_and_other_scope_warning() {
        let clean = ud::UnixDetect::default();
        assert_eq!(
            label_existing(&clean, HostOs::Linux),
            "Roomler is not installed here yet"
        );
        assert!(other_scope_warning(&clean, Scope::System, HostOs::Linux).is_none());
        let per_user = ud::UnixDetect {
            daemon_installed: true,
            daemon_version: Some("0.4.181".into()),
            per_user_config: true,
            system_config: false,
        };
        assert_eq!(
            label_existing(&per_user, HostOs::Linux),
            "Roomler is installed here (version 0.4.181), enrolled for you: this install replaces it"
        );
        let removed = ud::UnixDetect {
            daemon_installed: false,
            daemon_version: None,
            per_user_config: true,
            system_config: false,
        };
        assert_eq!(
            label_existing(&removed, HostOs::Linux),
            "Roomler was removed from here, but it is still enrolled for you"
        );
        assert!(
            other_scope_warning(&per_user, Scope::System, HostOs::Linux)
                .unwrap()
                .contains("per-user")
        );
        assert!(other_scope_warning(&per_user, Scope::PerUser, HostOs::Linux).is_none());
        let system = ud::UnixDetect {
            daemon_installed: true,
            daemon_version: None,
            per_user_config: false,
            system_config: true,
        };
        assert_eq!(
            label_existing(&system, HostOs::Linux),
            "Roomler is installed here (version unknown), enrolled as a system daemon: this \
             install replaces it"
        );
        assert!(
            other_scope_warning(&system, Scope::PerUser, HostOs::Linux)
                .unwrap()
                .contains("system")
        );
        assert!(other_scope_warning(&system, Scope::System, HostOs::Linux).is_none());
    }

    /// FR-129 B2 — on macOS the root config is the root half's: named so on
    /// the Welcome page, and never warned about as "another daemon".
    #[test]
    fn on_macos_the_root_config_is_the_root_half() {
        let both = ud::UnixDetect {
            daemon_installed: true,
            daemon_version: Some("0.4.183".into()),
            per_user_config: true,
            system_config: true,
        };
        assert_eq!(
            label_existing(&both, HostOs::Macos),
            "Roomler is installed here (version 0.4.183), enrolled for you and in its root half \
             (the private network): this install replaces it"
        );
        assert!(other_scope_warning(&both, Scope::PerUser, HostOs::Macos).is_none());
        assert!(other_scope_warning(&both, Scope::PerUser, HostOs::Linux).is_some());
    }

    /// A Linux per-user daemon with the overlay on gets a netstack port; one
    /// with the overlay off, or on macOS, or with a port already, is left
    /// alone.
    #[test]
    fn a_linux_per_user_overlay_gets_a_netstack_port() {
        let mut cfg = roomlerd::config::test_fixture();
        cfg.overlay_enabled = true;
        cfg.netstack_socks_port = None;
        assert!(give_netstack_port(HostOs::Linux, &mut cfg).is_none());
        let port = cfg.netstack_socks_port.expect("a port");
        assert!((10800..=10899).contains(&port), "{port}");

        let mut cfg = roomlerd::config::test_fixture();
        cfg.overlay_enabled = true;
        cfg.netstack_socks_port = Some(10850);
        give_netstack_port(HostOs::Linux, &mut cfg);
        assert_eq!(
            cfg.netstack_socks_port,
            Some(10850),
            "an existing port is kept"
        );

        let mut cfg = roomlerd::config::test_fixture();
        cfg.overlay_enabled = false;
        cfg.netstack_socks_port = None;
        give_netstack_port(HostOs::Linux, &mut cfg);
        assert_eq!(cfg.netstack_socks_port, None, "no overlay, no port");

        let mut cfg = roomlerd::config::test_fixture();
        cfg.overlay_enabled = true;
        cfg.netstack_socks_port = None;
        give_netstack_port(HostOs::Macos, &mut cfg);
        assert_eq!(
            cfg.netstack_socks_port, None,
            "macOS: the mesh is the root half's"
        );
    }

    fn advanced(touched: &[&str]) -> AdvancedOptions {
        AdvancedOptions {
            overlay_enabled: Some(true),
            advertise_local_subnets: Some(false),
            auto_grant_session: Some(false),
            overlay_advertised_routes: Some("192.168.7.0/24".into()),
            advertise_routes: Some("10.9.0.0/16".into()),
            touched: touched.iter().map(|k| k.to_string()).collect(),
        }
    }

    /// FR-129 B2 — the Advanced options split between a Mac's two halves:
    /// the overlay's keys are the root half's, and never land on the
    /// person's half (whose overlay stays as B1 left it, off); everything
    /// else is the person's device's. Off macOS nothing is split.
    #[test]
    fn the_advanced_options_split_between_a_macs_two_halves() {
        let all = advanced(&[
            "overlay_enabled",
            "auto_grant_session",
            "overlay_advertised_routes",
            "advertise_routes",
        ]);
        let device = device_options(HostOs::Macos, &all);
        assert_eq!(device.overlay_enabled, None);
        assert_eq!(device.overlay_advertised_routes, None);
        assert_eq!(device.auto_grant_session, Some(false));
        assert_eq!(device.advertise_local_subnets, Some(false));
        assert_eq!(device.advertise_routes.as_deref(), Some("10.9.0.0/16"));
        assert_eq!(
            device.touched_keys(),
            vec!["advertise_routes", "auto_grant_session"]
        );

        let root = root_half_options(&all);
        assert_eq!(root.overlay_enabled, Some(true));
        assert_eq!(
            root.overlay_advertised_routes.as_deref(),
            Some("192.168.7.0/24")
        );
        assert_eq!(root.auto_grant_session, None);
        assert_eq!(root.advertise_local_subnets, None);
        assert_eq!(root.advertise_routes, None);
        assert_eq!(
            root.touched_keys(),
            vec!["overlay_advertised_routes", "overlay_enabled"]
        );

        // The root half's overlay is on whatever the box said: it exists for
        // the mesh (the box decides WHETHER it is installed, upstream).
        let mut off = all.clone();
        off.overlay_enabled = Some(false);
        assert_eq!(root_half_options(&off).overlay_enabled, Some(true));

        for os in [HostOs::Linux, HostOs::Windows] {
            let same = device_options(os, &all);
            assert_eq!(same.overlay_enabled, Some(true), "{os:?}");
            assert_eq!(same.touched_keys(), all.touched_keys(), "{os:?}");
        }
    }

    /// FR-129 B2 — the person's half on macOS never has the overlay written
    /// on by the box, fresh or refreshed; the root half's fresh config always
    /// has it on, with the routes, and carries no WireGuard key of anyone's:
    /// it is built from its own enrollment only, so it cannot hold the
    /// person's key (no `wg_key_taken_by_other` between the halves), and the
    /// root daemon mints its own.
    #[test]
    fn the_halves_configs_keep_the_overlay_and_the_keys_apart() {
        let all = advanced(&["overlay_enabled", "overlay_advertised_routes"]);

        // The person's half, fresh and refreshed: the overlay untouched.
        let mut person = roomlerd::config::test_fixture();
        person.overlay_enabled = false;
        person.overlay_wg_secret_key = Some("PERSON-KEY".into());
        crate::enroll_step::finish(
            &mut person,
            &roomlerd::enrollment::EnrollOutcome::FreshPrimary,
            false,
            &device_options(HostOs::Macos, &all),
            overlay_default(HostOs::Macos, Scope::PerUser),
        )
        .unwrap();
        assert!(!person.overlay_enabled);
        assert!(person.overlay_advertised_routes.is_empty());
        let mut refreshed = roomlerd::config::test_fixture();
        refreshed.overlay_enabled = false;
        crate::enroll_step::finish(
            &mut refreshed,
            &roomlerd::enrollment::EnrollOutcome::RefreshedPrimary,
            false,
            &device_options(HostOs::Macos, &all),
            None,
        )
        .unwrap();
        assert!(
            !refreshed.overlay_enabled,
            "a touched box does not reach the person's half"
        );

        // The root half: its own fresh enrollment, the overlay on.
        let mut fresh = roomlerd::config::test_fixture();
        fresh.agent_id = "aid-root".into();
        fresh.overlay_enabled = false;
        fresh.overlay_wg_secret_key = None;
        let root = root_half_config(fresh, &root_half_options(&all), false).unwrap();
        assert!(root.overlay_enabled);
        assert_eq!(root.overlay_advertised_routes, vec!["192.168.7.0/24"]);
        assert_eq!(
            root.overlay_wg_secret_key, None,
            "minted by the root daemon"
        );
        assert_ne!(root.agent_id, person.agent_id);
        assert!(
            !root.macos_supervise_gui_worker && !root.macos_one_row,
            "B2's root half is a row of its own"
        );
    }

    /// FR-141 P2 — a one-row Mac's root config: its own fresh enrollment with
    /// the overlay on, ALL the Advanced options (it is the one device), and
    /// the two switches `roomlerd enroll --one-row` writes, so its first start
    /// is one row. No WireGuard key: the root daemon mints it.
    #[test]
    fn a_one_row_macs_root_config_is_the_whole_device() {
        let all = AdvancedOptions {
            overlay_enabled: None,
            auto_grant_session: Some(true),
            ..advanced(&["auto_grant_session"])
        };
        let options = one_row_options(&all);
        assert_eq!(options.overlay_enabled, Some(true), "the reason it exists");
        assert_eq!(options.auto_grant_session, Some(true), "not split off");
        assert_eq!(options.advertise_routes, all.advertise_routes);
        assert_eq!(options.touched, all.touched);

        let mut fresh = roomlerd::config::test_fixture();
        fresh.agent_id = "aid-one".into();
        fresh.overlay_enabled = false;
        fresh.overlay_wg_secret_key = None;
        let cfg = root_half_config(fresh, &options, true).unwrap();
        assert!(cfg.macos_supervise_gui_worker && cfg.macos_one_row);
        assert!(cfg.overlay_enabled);
        assert_eq!(cfg.overlay_advertised_routes, vec!["192.168.7.0/24"]);
        assert_eq!(cfg.overlay_wg_secret_key, None);
        assert_eq!(cfg.agent_id, "aid-one");
    }

    fn kept(scope: Scope, privileged_done: bool, scratch: Option<Scratch>) -> KeptEnrollment {
        KeptEnrollment {
            scope,
            server: "https://example.invalid".into(),
            device_name: "lab".into(),
            layout: Layout::Device,
            ids: Some(("aid".into(), "tid".into())),
            root_half_ids: None,
            config_path: std::path::PathBuf::from(ud::SYSTEM_CONFIG),
            scratch,
            privileged_done,
        }
    }

    fn kept_root_half(privileged_done: bool, scratch: Option<Scratch>) -> KeptEnrollment {
        KeptEnrollment {
            scope: Scope::PerUser,
            server: "https://example.invalid".into(),
            device_name: "lab".into(),
            layout: Layout::TwoRows,
            ids: None,
            root_half_ids: Some(("aid-root".into(), "tid".into())),
            config_path: std::path::PathBuf::from("/Users/lab/config.toml"),
            scratch,
            privileged_done,
        }
    }

    /// F5 — a system-scope attempt cancelled after its privileged half ran
    /// to the end kept the placed enrollment with no scratch file. Before
    /// the fix the Retry fell through to "enroll again" and posted a token
    /// already spent; now it reads as a half that need not run again — as
    /// long as its work is still in place — and anything else is said.
    #[test]
    fn a_retry_picks_up_after_a_finished_privileged_half() {
        // The work still in place: the half is not run again, and its
        // enrollment carries the run.
        let (resume, note) =
            resume_from(Some(kept(Scope::System, true, None)), Scope::System, true);
        assert!(resume.privileged_done, "not run again");
        assert_eq!(resume.ids, Some(("aid".into(), "tid".into())));
        assert!(note.is_none());

        // The work gone since (removed in between): it all runs again, and the
        // person is told the spent token may be refused.
        let (resume, note) =
            resume_from(Some(kept(Scope::System, true, None)), Scope::System, false);
        assert!(!resume.privileged_done);
        assert!(resume.ids.is_none());
        let note = note.expect("said");
        assert!(
            note.contains("already used") && note.contains("new token"),
            "{note}"
        );

        // An attempt whose half never finished keeps its unplaced config for
        // the half to place.
        let scratch = Scratch::create().unwrap();
        std::fs::write(scratch.config_from(), "agent_id = \"aid\"").unwrap();
        let (resume, note) = resume_from(
            Some(kept(Scope::System, false, Some(scratch))),
            Scope::System,
            false,
        );
        assert!(!resume.privileged_done);
        assert!(note.is_none());
        assert!(resume.scratch.expect("kept").config_from().is_file());
        assert_eq!(resume.ids, Some(("aid".into(), "tid".into())));

        // Nothing kept: nothing to skip.
        let (resume, note) = resume_from(None, Scope::System, true);
        assert!(!resume.privileged_done && resume.ids.is_none() && note.is_none());
    }

    /// FR-129 B2 — F5 with two enrollments. A Mac's attempt that stopped at
    /// the password prompt (the root half enrolled, its config unplaced) hands
    /// the Retry that config and the root half's device, so the Retry places
    /// it without posting the root half's spent token; one that stopped after
    /// the privileged half hands the root half's device and skips the half;
    /// one whose work was removed since says the root half's token was spent,
    /// and keeps the person's enrollment for the per-user step to reuse from
    /// the person's config.
    #[test]
    fn a_retry_with_two_halves_reposts_neither_token() {
        // Stopped before the privileged half ran: the unplaced root config.
        let scratch = Scratch::create().unwrap();
        std::fs::write(scratch.config_from(), "agent_id = \"aid-root\"").unwrap();
        let (resume, note) = resume_from(
            Some(kept_root_half(false, Some(scratch))),
            Scope::PerUser,
            false,
        );
        assert!(note.is_none());
        assert!(!resume.privileged_done);
        assert_eq!(
            resume.root_half_ids,
            Some(("aid-root".into(), "tid".into()))
        );
        assert!(resume.scratch.expect("kept").config_from().is_file());

        // Stopped after it (a late cancel, a failed person's enroll): the
        // root half is done, and so is the half that placed it.
        let mut after = kept_root_half(true, None);
        after.ids = Some(("aid-user".into(), "tid".into()));
        let (resume, note) = resume_from(Some(after), Scope::PerUser, true);
        assert!(note.is_none());
        assert!(resume.privileged_done);
        assert_eq!(
            resume.root_half_ids,
            Some(("aid-root".into(), "tid".into()))
        );
        assert_eq!(resume.ids, Some(("aid-user".into(), "tid".into())));

        // Removed in between: from the start, the root half's spent token
        // said; the person's enrollment kept for the per-user step.
        let mut gone = kept_root_half(true, None);
        gone.ids = Some(("aid-user".into(), "tid".into()));
        let (resume, note) = resume_from(Some(gone), Scope::PerUser, false);
        assert!(!resume.privileged_done);
        assert!(resume.root_half_ids.is_none());
        assert_eq!(resume.ids, Some(("aid-user".into(), "tid".into())));
        let note = note.expect("said");
        assert!(
            note.contains("already used") && note.contains("new token"),
            "{note}"
        );

        // A per-user attempt without the root half, its work removed: nothing
        // root-owned was spent, so nothing to say.
        let mut plain = kept(Scope::PerUser, true, None);
        plain.config_path = std::path::PathBuf::from("/Users/lab/config.toml");
        let (resume, note) = resume_from(Some(plain), Scope::PerUser, false);
        assert!(note.is_none());
        assert_eq!(resume.ids, Some(("aid".into(), "tid".into())));
    }

    /// FR-141 P2 — F5 for a one-row Mac: one enrollment, root's, kept as the
    /// root half's is. Its unplaced config goes to the Retry with its device;
    /// after the privileged half nothing is run again; with the work removed
    /// the spent token is said, and no person's enrollment is handed on (there
    /// is none). Its work in place is the binary AND root's config.
    #[test]
    fn a_retry_of_a_one_row_mac_reposts_no_token() {
        let one_row = |privileged_done, scratch| KeptEnrollment {
            layout: Layout::OneRow,
            ..kept_root_half(privileged_done, scratch)
        };
        let scratch = Scratch::create().unwrap();
        std::fs::write(scratch.config_from(), "agent_id = \"aid-root\"").unwrap();
        let (resume, note) =
            resume_from(Some(one_row(false, Some(scratch))), Scope::PerUser, false);
        assert!(note.is_none() && !resume.privileged_done);
        assert_eq!(
            resume.root_half_ids,
            Some(("aid-root".into(), "tid".into()))
        );
        assert!(resume.scratch.expect("kept").config_from().is_file());

        let (resume, note) = resume_from(Some(one_row(true, None)), Scope::PerUser, true);
        assert!(note.is_none() && resume.privileged_done);
        assert!(resume.ids.is_none(), "no person's enrollment");

        let (resume, note) = resume_from(Some(one_row(true, None)), Scope::PerUser, false);
        assert!(!resume.privileged_done && resume.ids.is_none() && resume.root_half_ids.is_none());
        let note = note.expect("said");
        assert!(note.contains("already used"), "{note}");
    }

    /// The words of a late cancel that stops the install.
    fn stops(scope: Scope, layout: Layout) -> String {
        match cancelled_after_privileged(scope, layout) {
            LateCancel::Stop(words) => words,
            LateCancel::Finish(words) => panic!("{scope:?} {layout:?} finishes: {words}"),
        }
    }

    /// F1 — what a cancel after the start reports: never "nothing was
    /// installed"; the state the half left, per scope, and that a Retry does
    /// not ask again.
    #[test]
    fn a_late_cancel_says_what_the_half_left() {
        let system = stops(Scope::System, Layout::Device);
        assert!(system.contains("ran to the end"), "{system}");
        assert!(system.contains("enrolled"), "{system}");
        assert!(!system.contains("nothing was installed"), "{system}");
        assert!(system.contains("password or a token"), "{system}");
        let per_user = stops(Scope::PerUser, Layout::Device);
        assert!(per_user.contains("not enrolled yet"), "{per_user}");
        assert!(!per_user.contains("nothing was installed"), "{per_user}");
        // FR-129 B2: a Mac's root half was placed by that half; the screen
        // half was not enrolled yet, and neither the password nor the root
        // half's token is asked again.
        let mac = stops(Scope::PerUser, Layout::TwoRows);
        assert!(
            mac.contains("private network") && mac.contains("is enrolled"),
            "{mac}"
        );
        assert!(mac.contains("screen half is not enrolled yet"), "{mac}");
        assert!(
            mac.contains("password or the private network's token"),
            "{mac}"
        );
    }

    /// FR-141 P2's follow-up (F2) — a cancel that came while a one-row Mac's
    /// administrator steps ran: they were its whole install, so the install
    /// ends as done, with a warning that says so, and nothing is kept for a
    /// Retry, which would meet the reinstall guard (#4133) over its own Mac.
    /// It is one device (rule 5).
    #[test]
    fn a_late_cancel_of_a_one_row_install_ends_as_done() {
        match cancelled_after_privileged(Scope::PerUser, Layout::OneRow) {
            LateCancel::Finish(words) => {
                assert!(words.contains("ran to the end"), "{words}");
                assert!(words.contains("enrolled as one device"), "{words}");
                assert!(words.contains("the install is done"), "{words}");
                for not in ["Retry", "half", "two devices", "second"] {
                    assert!(!words.contains(not), "{not}: {words}");
                }
            }
            LateCancel::Stop(words) => panic!("a one-row Mac's late cancel stops: {words}"),
        }
    }

    const SERVER: &str = "https://roomler.example";

    /// The install the words are for, on a device named "studio".
    fn half_for(scope: Scope, layout: Layout) -> HalfFor<'static> {
        HalfFor {
            scope,
            layout,
            server: SERVER,
            device_name: "studio",
        }
    }

    /// The layouts whose enrollment comes before the administrator steps.
    const ENROLLED_FIRST: [(Scope, Layout); 3] = [
        (Scope::System, Layout::Device),
        (Scope::PerUser, Layout::TwoRows),
        (Scope::PerUser, Layout::OneRow),
    ];

    /// FR-141 P2's follow-up (F3) — a cancel at the administrator prompt
    /// after the enrollment that comes before it: nothing is installed, but
    /// its token is used, and only a Retry in this window reuses it. A
    /// person's own device enrolls after the prompt, so its words stay.
    #[test]
    fn a_prompt_cancel_after_the_enroll_says_the_token_is_used() {
        let device = prompt_cancelled(Scope::PerUser, Layout::Device);
        assert_eq!(
            device,
            "cancelled at the administrator prompt — nothing was installed. Try again and enter \
             your password, or pick the tunnel client, which needs none."
        );
        for (scope, layout) in ENROLLED_FIRST {
            let words = prompt_cancelled(scope, layout);
            assert!(words.contains("nothing was installed"), "{words}");
            assert!(
                words.contains("used the") && words.contains("token"),
                "{words}"
            );
            assert!(
                words.contains("Retry in this window") && words.contains("no new token"),
                "{words}"
            );
            assert!(
                words.contains("Closing the window") && words.contains("needs a new"),
                "{words}"
            );
        }
        let two = prompt_cancelled(Scope::PerUser, Layout::TwoRows);
        assert!(
            two.contains("the private network's token") && two.contains("screen's token is not"),
            "{two}"
        );
        let one = prompt_cancelled(Scope::PerUser, Layout::OneRow);
        assert!(one.contains("enrolled as one device"), "{one}");
        for not in ["half", "two devices", "second"] {
            assert!(!one.contains(not), "{not}: {one}");
        }
    }

    /// FR-141 P2's follow-up (F3) — the administrator steps failed after the
    /// enrollment that comes before them: what it used, that a Retry in this
    /// window reuses it, and that a close does not. Kept for that Retry. A
    /// person's own device, and a cancel while they ran, read as before.
    #[test]
    fn a_failed_half_after_the_enroll_says_the_token_is_used() {
        let failed = "error: the package did not install /Library/Roomler/roomlerd.app/Contents/MacOS/roomlerd";
        let device = privileged_exit(&half_for(Scope::PerUser, Layout::Device), 1, false, failed);
        assert!(device.keep);
        assert_eq!(
            device.words,
            "the privileged install steps failed (exit 1) — see the lines above. Nothing was \
             enrolled on this side that a Retry cannot reuse."
        );
        for (scope, layout) in ENROLLED_FIRST {
            let exit = privileged_exit(&half_for(scope, layout), 1, false, failed);
            assert!(exit.keep, "{scope:?} {layout:?}");
            let words = &exit.words;
            assert!(
                words.starts_with(
                    "the privileged install steps failed (exit 1) — see the lines above."
                ),
                "{words}"
            );
            assert!(
                words.contains("used the") && words.contains("token"),
                "{words}"
            );
            assert!(
                words.contains("Retry in this window") && words.contains("no new token"),
                "{words}"
            );
            assert!(words.contains("Closing the window"), "{words}");
            assert!(!words.contains("Retrying will not help"), "{words}");
        }
        let late = privileged_exit(&half_for(Scope::PerUser, Layout::OneRow), 1, true, failed);
        assert!(late.keep);
        assert!(
            late.words
                .starts_with("Cancelled while the administrator steps were running")
                && late
                    .words
                    .ends_with("Retry runs them again with the same enrollment."),
            "{}",
            late.words
        );
    }

    /// FR-141 P2's follow-up (F1) — the two-row half (FR-129 B2) refused a
    /// Mac whose root config is one row already. Nothing changed and a Retry
    /// will not help, so nothing is kept; the words name the roads that
    /// finish or remove the Mac as commands for the person's server, and the
    /// token the enrollment before it used. A late cancel reads the same.
    #[test]
    fn a_two_row_install_over_a_one_row_mac_names_its_roads() {
        let tail = "==> resolving the latest roomlerd release from https://roomler.example\nerror: this Mac is one row already (/etc/roomler/config.toml): its root service holds its one row";
        for cancelled in [false, true] {
            let exit = privileged_exit(
                &half_for(Scope::PerUser, Layout::TwoRows),
                1,
                cancelled,
                tail,
            );
            assert!(!exit.keep, "a refusal keeps nothing");
            let words = &exit.words;
            assert!(words.contains("one device already"), "{words}");
            assert!(
                words.contains("stopped before they changed anything")
                    && words.contains("Retrying will not help"),
                "{words}"
            );
            assert!(
                words.contains(
                    "`curl -fsSL https://roomler.example/api/setup/install.sh | sh -s -- --role daemon --one-row`"
                ),
                "{words}"
            );
            assert!(
                words.contains(
                    "`curl -fsSL https://roomler.example/api/setup/install.sh | sh -s -- --uninstall`"
                ),
                "{words}"
            );
            assert!(
                words.contains("the private network's token") && words.contains("«studio-daemon»"),
                "{words}"
            );
        }
    }

    /// FR-141 P2's follow-up (F3) — the one-row half's two refusals: nothing
    /// changed and a Retry will not help, so nothing is kept; the token was
    /// used for a device this Mac will not run, and each names its road. One
    /// device in the words (rule 5).
    #[test]
    fn the_one_row_halfs_refusals_say_a_retry_will_not_help() {
        let one = half_for(Scope::PerUser, Layout::OneRow);
        let other = privileged_exit(
            &one,
            1,
            false,
            "error: this Mac is one row already (/etc/roomler/config.toml), under another enrollment, so this install changes nothing",
        );
        let own = privileged_exit(
            &one,
            1,
            false,
            "error: this Mac's root half is enrolled already (/etc/roomler/config.toml), as a row of its own, so it keeps its layout",
        );
        for exit in [&other, &own] {
            assert!(!exit.keep, "a refusal keeps nothing");
            let words = &exit.words;
            assert!(
                words.contains("stopped before they changed anything")
                    && words.contains("Retrying will not help"),
                "{words}"
            );
            assert!(
                words.contains("used the token") && words.contains("«studio»"),
                "{words}"
            );
            for not in ["half", "two devices", "second"] {
                assert!(!words.contains(not), "{not}: {words}");
            }
        }
        assert!(
            other.words.contains("under another enrollment")
                && other.words.contains(
                    "`curl -fsSL https://roomler.example/api/setup/install.sh | sh -s -- --uninstall`"
                ),
            "{}",
            other.words
        );
        assert!(
            own.words.contains("`sudo roomlerd one-row`")
                && own.words.contains("`sudo roomlerd one-row --revert`"),
            "{}",
            own.words
        );
    }

    /// F5 — a kept enrollment is reused when its device is still in the
    /// config: the primary's, or the entry of an org the attempt added beside
    /// it. Without the second, a Retry after an install into another org
    /// enrolled again with the token the attempt had spent.
    #[test]
    fn a_kept_enrollment_is_found_in_an_added_org_too() {
        let mut cfg = roomlerd::config::test_fixture(); // primary "aid"
        assert!(enrollment_in(Some(&cfg), "aid"), "the primary");
        assert!(!enrollment_in(Some(&cfg), "aid-other"));
        let (merged, outcome) = roomlerd::enrollment::apply_enrollment(
            Some(cfg.clone()),
            {
                let mut other = roomlerd::config::test_fixture();
                other.server_url = "https://other.invalid".into();
                other.tenant_id = "tid-other".into();
                other.agent_id = "aid-other".into();
                other
            },
            None,
            false,
        )
        .unwrap();
        assert!(roomlerd::enrollment::is_added_org(&outcome));
        cfg = merged;
        let (kept, _) = roomlerd::enrollment::enrolled_identity(&cfg, &outcome);
        assert_eq!(kept, "aid-other", "the added org's own row");
        assert!(enrollment_in(Some(&cfg), &kept), "found in the added org");
        assert!(!enrollment_in(None, "aid"), "no config: nothing kept");
    }

    /// The server's refusal, as the enroll raises it: a type.
    fn rejected(status: reqwest::StatusCode, body: &str) -> anyhow::Error {
        roomlerd::enrollment::EnrollRejected {
            status,
            body: body.to_string(),
        }
        .into()
    }

    /// F5 — a spent token's refusal names the remedy. #3432: the server's
    /// typed answer decides, never its text: the same sentence as plain text
    /// gets no advice.
    #[test]
    fn a_spent_token_names_the_remedy() {
        let e = rejected(
            reqwest::StatusCode::UNAUTHORIZED,
            "This enrollment token has already been used",
        );
        let advice = enroll_advice(&e, false).expect("a 401 is the token");
        assert!(
            advice.contains("works once") && advice.contains("pair again"),
            "{advice}"
        );
        let words = crate::failure::Failure::build(
            crate::steps::StepId::Enroll,
            ErrorCode::EnrollRejected,
            false,
            &e,
        )
        .advise(advice)
        .words;
        assert!(
            words.contains("already been used") && words.ends_with(advice),
            "{words}"
        );
        let as_text = anyhow::anyhow!(
            "enrollment rejected (status 401 Unauthorized): This enrollment token has already been used"
        );
        assert_eq!(enroll_advice(&as_text, false), None);
        assert_eq!(
            enroll_advice(&anyhow::anyhow!("connection refused"), false),
            None
        );
    }

    /// FR-129 B2 — the refusals of a Mac's two enrollments. The root half's
    /// comes first, before anything is installed, and says so. The person's
    /// comes after the root half took a device; at the plan's limit that is
    /// the likely reason, and the Retry reuses the root half.
    #[test]
    fn a_macs_two_refusals_say_which_half_and_why() {
        let e = rejected(
            reqwest::StatusCode::FORBIDDEN,
            "Device limit reached for the Free plan (100 of 100 devices used). Upgrade the plan or remove a device first.",
        );
        assert!(
            ROOT_HALF_STOPPED.contains("private network's root half")
                && ROOT_HALF_STOPPED.contains("stopped before the administrator steps"),
            "{ROOT_HALF_STOPPED}"
        );
        let person = enroll_advice(&e, true).expect("a 403 after the root half");
        assert!(
            person.contains("two devices") && person.contains("reuses the private network"),
            "{person}"
        );
        assert_eq!(enroll_advice(&e, false), None);
        let other = anyhow::anyhow!("connection refused");
        assert_eq!(enroll_advice(&other, true), None);
        let note = two_devices_note("studio");
        assert!(
            note.contains("\"studio\"") && note.contains("\"studio-daemon\""),
            "{note}"
        );
    }

    /// The one-time id's bytes are random: two draws differ.
    #[test]
    fn random_bytes_differ() {
        assert_ne!(random_bytes(), random_bytes());
    }

    /// FR-129 B2 — an enrolled root-owned config that the half did not place
    /// is said (and kept for the Retry); a placed one, or none enrolled, is
    /// nothing to say.
    #[test]
    fn an_unplaced_root_config_is_said() {
        let said = placement_problem(true, false).expect("said");
        assert!(
            said.contains("was not placed") && said.contains("Retry places it"),
            "{said}"
        );
        assert!(placement_problem(true, true).is_none());
        assert!(placement_problem(false, false).is_none());
    }
}
