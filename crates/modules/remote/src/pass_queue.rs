// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 — the passes the access module runs at a change: **at most one per
//! key at a time on this pod, and none lost**. The queue is fleet's
//! (`crates/modules/fleet/src/pass_queue.rs`, with its cells), which fleet's
//! own pass over Fleet RPC calls uses too; it is re-exported here, where this
//! module's passes name it.

pub(crate) use roomler_ai_mod_fleet::pass_queue::{PASS_DELAY, PassQueue};
