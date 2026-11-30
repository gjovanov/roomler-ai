// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-155 P4 — a Mac converted by an earlier release gets its `rekey.json`
//! at root's daemon's start. This is the surface the cells drive; until the
//! start's look lands, a start records nothing.

use std::time::Duration;

/// The kill switch's name after the `ROOMLERD_` prefix.
pub const SWITCH: &str = "ONE_ROW_REKEY_EXISTING";

/// What a start reads once, at root's daemon's start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Switches {
    /// [`SWITCH`].
    pub existing: bool,
    /// `ROOMLERD_CREDENTIAL_ROTATION`, as root's daemon's loops read it.
    pub rotation: bool,
}

/// The clean-run gate, from now.
pub fn gate() -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_secs(crate::config::CLEAN_RUN_THRESHOLD_SECS)
}

/// The start's look. It records nothing yet.
pub async fn at_start<H: super::Host>(
    _host: &mut H,
    _lock: &dyn super::write::Lock,
    _on: Switches,
    _gate: tokio::time::Instant,
) {
}
