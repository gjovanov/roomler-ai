// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `roomler` library surface.
//!
//! Re-export of `tunnel_core` so consumers of the binary have one
//! import path, plus the CLI-specific helpers used by [`cli`].
//! End-to-end tests in `crates/tests/` drive this lib in-process
//! against a `TestApp`, mirroring how `roomlerd` is driven from
//! `crates/tests/src/remote_control.rs`.

/// The whole `roomler` command surface (clap definitions + dispatch).
///
/// Lives in the LIB, not in `main.rs`, so it has two callers: the
/// standalone `roomler` binary (tunnel-only hosts) and `roomlerd cli`
/// (daemon hosts, via the `roomler` shim). Before P3e lever D the MSI
/// shipped a second full binary for the latter — 22 MiB of which ~92 %
/// duplicated crates the daemon already contains.
pub mod cli;
pub mod config;
/// FR-103 — the tunnel client renews its own token, and the renewal rule
/// `roomlerd` shares.
pub mod credential;
pub mod forward;
/// FR-159 — a tunnel client's own id, and the two ids an enrollment sends:
/// `roomler enroll` and the setup wizard's tunnel role both take them here.
pub mod identity;
/// Thin-client read verbs (`status`/`peers`/`flows`) over the daemon LocalAPI.
pub mod localclient;
pub mod mesh;
/// Display names on the CLI: the peers↔devices join and the device-selector
/// rule for `ping` / `exec` / `ssh` (pure; `docs/device-naming.md`).
pub mod names;
/// #3898 — the note the read and config verbs add when a second daemon runs:
/// its words, and which of them (a one-row Mac's screen worker is no half).
mod other_daemon;
/// #4869 — the tests' server that takes a connection and never answers.
#[cfg(test)]
mod silent;
pub mod sshcmd;
pub mod update;

pub use tunnel_core::forward as core_forward;
pub use tunnel_core::{auth, mux, policy, signaling, socks5, transport, udp};
