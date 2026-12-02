// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
// RETIRED-NAME-ANCHOR(4): names the two wizards retired in P4c-2 — history, not a live
// path.
//! Roomler Setup — the unified 5-step Tauri 2 wizard.
//!
//! ONE downloadable EXE replacing the two legacy wizards retired in
//! P4c-2 (`roomler-installer` drove the daemon MSIs,
//! `roomler-tunnel-installer` the tunnel CLI). The operator picks a
//! role on the Welcome step
//! — three daemon flavours (Windows), two (Linux) or one (macOS) when
//! the chosen server allows them (FR-129 B1), or the tunnel client
//! (any OS) — and the wizard drives the matching install pipeline
//! end-to-end: detect → server + device → token → install (download /
//! MSI, the `install.sh` halves, or extract / enroll) → done.
//!
//! Architecture mirrors the rc.28 wizard lineage:
//!
//! - **Window-only**, no system-tray icon. Wizard exits on Finish or
//!   Cancel; it doesn't sit around after install.
//! - **Single-instance** via `tauri-plugin-single-instance`: a second
//!   launch focuses the existing window. While `cmd_install` is in
//!   flight (B9 + H4 from the rc.28 plan critique), the second launch
//!   instead surfaces a snackbar event and exits without flashing a
//!   window, so the operator can't accidentally double-trigger the
//!   MSI / download.
//! - **State persistence** via `wizard_shared::wizard_state` so a
//!   force-killed wizard resumes mid-flow. Token is NEVER persisted
//!   (H5).
//! - **Progress streaming** via `tauri::ipc::Channel<ProgressEvent>`
//!   (the unified `wizard_shared::progress` wire shape) from inside
//!   `cmd_install`; the replay log catches any events emitted before
//!   the listener attached (H1).
//!
//! See `wizard_app::{orchestrator_agent, orchestrator_tunnel}` for
//! the two pipelines and `src/front/app.js` for the SPA driver.

#![allow(clippy::doc_lazy_continuation, clippy::doc_overindented_list_items)]
#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use tauri::{Emitter, Manager};
use wizard_app::{INSTALL_IN_PROGRESS, commands};

fn main() {
    // FR-129 C — before anything can load a DLL by name: the EXE sits in the
    // person's Downloads and goes on to run elevated.
    wizard_shared::elevation::restrict_dll_search();
    // And before anything reads the environment or spawns a program: an
    // elevated run takes nothing from its user's own state.
    wizard_app::launch::start_clean();
    // #3246 — the elevated half of a limited wizard's machine-wide install, which
    // is all this copy is then: no window, no lock, no webview.
    if let Some(code) = wizard_app::package_step::run_if_asked() {
        std::process::exit(code);
    }

    // Stderr-only tracing. The wizard is a foreground EXE the
    // operator launches manually; persistent logging is the daemon's
    // job, not ours. Operators who want wizard-side logs run from a
    // terminal and observe stderr.
    #[expect(
        clippy::disallowed_methods,
        reason = "the wizard's console: its colour from roomlerd::logging::colour, asked of stderr (root clippy.toml, #3938)"
    )]
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        // #3938 — coloured only when stderr is a terminal and NO_COLOR is
        // unset or empty: the daemon's rule (`roomler_node_core::logging`).
        .with_ansi(roomlerd::logging::colour(
            std::io::IsTerminal::is_terminal(&std::io::stderr()),
            std::env::var_os("NO_COLOR").as_deref(),
        ))
        .try_init();

    // FR-129 C3 — an elevated relaunch waits for the limited copy that asked
    // for it to exit BEFORE the single-instance plugin below looks for a
    // running copy; otherwise it would hand its arguments to that dying copy
    // and quit.
    let launch = wizard_app::launch::LaunchArgs::from_env();
    wizard_app::launch::wait_for_parent(&launch);
    wizard_app::launch::refuse_if_no_session_folder(&launch);

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // Per the rc.28 plan's B9 fix: differentiate "install in
            // flight" from "idle re-launch". An in-flight cmd_install
            // must NOT pop a fresh window — operator could
            // accidentally trigger a duplicate msiexec / download via
            // Cancel-then-Retry.
            //
            // Callback runs in the FIRST process per
            // `tauri-plugin-single-instance` docs, so the atomic load
            // here observes the first-process's flag.
            if INSTALL_IN_PROGRESS.load(std::sync::atomic::Ordering::SeqCst) {
                // Surface a snackbar on the existing window via the
                // SPA's `installer-already-running` listener (event
                // name kept identical to both legacy wizards).
                // Front-end shows "Wizard already running"; new EXE
                // exits silently.
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.emit("installer-already-running", ());
                }
                return;
            }
            // Idle: focus the existing window + leave the persisted
            // step intact. Wizard state JSON drives the resume.
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        // FR-129 C3 — the one window, from its `tauri.conf.json` entry (which
        // says `"create": false`), so that an ELEVATED wizard can hand
        // WebView2 a user-data folder of its own: through the API, the only
        // channel an elevated host honours (`launch::webview_data_directory`
        // says why). A limited wizard passes nothing and keeps Tauri's folder.
        // A relaunch then takes the foreground: the limited copy held it and
        // has exited, so Windows gave it to the window behind (a browser, when
        // that is where the download was opened), and a new window stays
        // behind that unless it asks. `run_elevated` left it the right to.
        .setup(move |app| {
            let config = app
                .config()
                .app
                .windows
                .iter()
                .find(|w| w.label == wizard_app::launch::MAIN_WINDOW)
                .cloned()
                .ok_or("tauri.conf.json has no main window")?;
            let mut window = tauri::WebviewWindowBuilder::from_config(app.handle(), &config)?;
            if let Some(dir) = wizard_app::launch::webview_data_directory(&launch) {
                tracing::info!(dir = %dir.display(), "elevated: WebView2 keeps its own data folder");
                window = window.data_directory(dir);
            }
            // No window is the one failure nothing on screen can report, and
            // on an elevated run the copy that asked for it has already gone.
            let window = window.build().unwrap_or_else(|e| {
                tracing::error!(error = %e, "no main window");
                wizard_shared::elevation::show_fatal(&format!(
                    "Roomler Setup could not open its window ({e})."
                ));
                std::process::exit(1);
            });
            if launch.after_elevation.is_some() {
                let _ = window.set_focus();
            }
            Ok(())
        })
        // FR-129 B1 — the window's own close button: whatever a Linux/macOS
        // daemon install left in the private scratch directory (an enrolled
        // system-scope config kept for a Retry) is shredded before the
        // process goes. `cmd_exit_wizard` does the same for Finish/Cancel.
        // While the privileged half runs the window does not close at all:
        // the exit would remove that directory — the script a terminal step
        // has yet to run, the config a root half has yet to place — from
        // under a step that cannot be stopped from here. On Windows the same
        // holds while an elevated wizard writes this computer's configuration
        // (`orchestrator_agent`).
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if wizard_app::unix_daemon::privileged_running() {
                    use tauri_plugin_dialog::{DialogExt as _, MessageDialogKind};
                    api.prevent_close();
                    window
                        .dialog()
                        .message(STILL_RUNNING)
                        .title("Roomler Setup")
                        .kind(MessageDialogKind::Warning)
                        .show(|_| {});
                    return;
                }
                wizard_app::unix_daemon::clear_kept();
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::cmd_detect_install,
            commands::cmd_default_device_name,
            commands::cmd_default_server_url,
            commands::cmd_validate_token,
            commands::cmd_load_state,
            commands::cmd_save_state,
            commands::cmd_install,
            commands::cmd_cancel_in_progress,
            commands::cmd_force_kill_msi,
            commands::cmd_install_progress_replay,
            commands::cmd_exit_wizard,
            // FR-102 P3b — the opt-in diagnostics box and the page boundaries.
            commands::cmd_diagnostics_opt_in,
            commands::cmd_diagnostics_page,
            // FR-129 A3 — device pairing: start, poll, open the page, cancel.
            commands::cmd_pair_start,
            commands::cmd_pair_poll,
            commands::cmd_pair_open,
            commands::cmd_pair_cancel,
            // FR-129 B1 — the server's switches, and the terminal fallback's
            // "I've run it".
            commands::cmd_setup_features,
            commands::cmd_privileged_half_done,
            // #3116 — the Welcome page's elevation gate.
            commands::cmd_system_context_needs_elevation,
            // FR-129 C3 — "Restart as administrator", and what an elevated
            // relaunch was handed.
            commands::cmd_relaunch_elevated,
            commands::cmd_launch_options,
        ])
        .run(tauri::generate_context!())
        .expect("error while running roomler-setup");
}

/// What the wizard says when it is asked to close while a step it cannot
/// interrupt runs: the privileged half, or the terminal step that stands in
/// for it.
#[cfg(not(target_os = "windows"))]
const STILL_RUNNING: &str = "An install step is running as administrator and cannot be \
     interrupted. Cancel it from the wizard while the password prompt is \
     still open, or wait for it to finish; the wizard closes after that.";

/// What the wizard says when it is asked to close while it writes this
/// computer's configuration. It stays open, so it is closed again afterwards.
#[cfg(target_os = "windows")]
const STILL_RUNNING: &str = "An install step is writing this computer's configuration and \
     cannot be interrupted. Wait for it to finish, then close the wizard again.";
