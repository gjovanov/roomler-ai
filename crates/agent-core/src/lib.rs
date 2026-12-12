// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Daemon-free agent building blocks (P3e lever E).
//!
//! Everything a THIN client needs to cohabit with the daemon — config
//! load/save, enrollment, machine-id derivation, log files + tailing, the
//! needs-attention sentinel — without any of the daemon's data plane
//! (capture, encode, input, webrtc, overlay). `roomlerd` re-exports
//! each module under its old `crate::` path; the desktop companion depends
//! on this crate directly.
//!
//! Module notes:
//! * [`notify`] carries the sentinel primitives; the rc.53 worker-aware
//!   wrappers stayed in `roomlerd` (they probe the SystemContext
//!   worker role — daemon-only machinery).
//! * [`apps_config`] carries ONLY the `[virtual_desktop_apps]` serde shapes
//!   that [`config::AgentConfig`] embeds; the launch machinery stays in
//!   `roomlerd::apps` and re-exports them.
//! * [`acl`] evaluates over shapes canonical in
//!   `roomler_ai_remote_control::models` (where `dst_matches` also lives
//!   since this split).

pub mod acl;
pub mod appdirs;
pub mod apps_config;
pub mod boot_id;
/// FR-84 D6 — the companion's login-start registration (Run value, XDG
/// entry), shared so the daemon and the companion spell it identically.
pub mod companion_autostart;
pub mod config;
pub mod config_surface;
/// #3999 — the screen a consent question opens on, on a Mac with several
/// screens: the daemon's panel and the app's prompt choose by this one rule.
pub mod consent_screen;
pub mod crash_recorder;
/// FR-84 D6 — the companion's per-user state (Welcome done, login opt-out).
pub mod desktop_state;
pub mod enrollment;
/// FR-84 D4 — the `files_dir` validator: shape (shared with the config
/// surface), placement (the SYSTEM/root-inside-the-active-profile rule) and
/// writability, run by the daemon at set time and at every drop.
pub mod files_dir;
/// #3702 — `appdirs` is the one module that reads a folder variable.
#[cfg(test)]
mod folder_gate;
/// #4865 — the one place this crate builds an HTTP client, and the bound
/// every request it sends has.
pub mod http;
pub mod logging;
pub mod logs_upload;
pub mod machine;
/// FR-145 D8 — a write in the Windows machine folder goes through
/// `machine_tree::HeldPath`, or has a row with its reason.
#[cfg(test)]
mod machine_folder_gate;
/// #3737 — a machine registry key only SYSTEM and Administrators may change or
/// read: where the Windows SYSTEM service keeps its anchor and SSH host key.
pub mod machine_key;
/// #3609 — the chain a Windows background service loads its machine
/// enrollment from: repaired, then checked, and written only through new files.
pub mod machine_tree;
pub mod notify;
/// FR-129 — the device-pairing client (`/api/pair/start`, `/api/pair/poll`):
/// the wizard's half in A3, the daemon's `enroll --pair` in A4.
pub mod pairing;
/// FR-129 A4 — pairing from a terminal: the code on screen, the poll loop,
/// the `Join …? [y/N]` guard on `/dev/tty` or the Windows console, and
/// `--pair-org` for a terminal that has none.
pub mod pairing_terminal;
pub mod recording_dir;
/// #4865 — the gate on how this crate builds an HTTP client: by the one
/// builder, which takes a bound.
#[cfg(test)]
mod request_gate;
/// macOS privacy-permission probes. Here rather than in `roomlerd`
/// because the desktop companion needs them too and deliberately does NOT
/// depend on the agent (P3e lever E) — the whole point of that split is that
/// the tray links no transport crates. Re-exported by `roomlerd` under
/// `crate::tcc`, so existing call sites are unchanged.
#[cfg(target_os = "macos")]
pub mod tcc;
/// FR-103 — one enrollment's live agent token, read at the moment of use.
pub mod token_slot;
