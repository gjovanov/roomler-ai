// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4409 — a room's stored `member_count` is the number of its member rows.
//!
//! Until #4409 a new room was stored with a count of 1 and its creator's join
//! added another, so every room made before the fix reads one ahead. This
//! module keeps the count right with [`MemberCountRepair`]'s sweeps (its
//! module doc says how a pass is bounded and why it is safe beside live
//! traffic and beside another pass), on two jobs:
//!
//! - [`JOB`], a startup job on every boot of every pod: one pass, which goes
//!   on with a sweep under way or begins one at the first room.
//! - [`SWEEP_JOB`] (#4609), a periodic job on every pod, every
//!   [`roomler_ai_services::dao::room_member_count::TICK`]: one pass when one
//!   is due, so a sweep a pass's cap or budget stopped finishes without a
//!   deploy, and a finished sweep is begun again once a day. A count a lost
//!   join or leave left off its rows is so set right within a day, with no
//!   boot.
//!
//! Each pass sets each room's count to its member rows where the two differ,
//! bounded, on a compare with the count it read, and logs one line with its
//! counts. Once the stored rows are right a pass changes nothing.
//!
//! Neither job is leader-gated. Every write a pass makes is a compare on the
//! count it read, so it stays right beside a live pod's own joins and leaves
//! and beside a second pass, and in a roll the last pod to boot runs a pass
//! after the last process of the old code is gone: gated, the one pass would
//! run inside the first pod's lease while the old pod still makes rooms one
//! ahead. The host runs no leader-gated periodic job at all.

use std::time::Instant;

use bson::DateTime;
use roomler_ai_services::dao::room_member_count::{MemberCountPass, MemberCountRepair};
use tracing::{debug, info};

use crate::ChatState;

/// The startup job's name.
pub const JOB: &str = "room-member-count";
/// The periodic job's name.
pub const SWEEP_JOB: &str = "room-member-count-sweep";

/// At boot: one pass.
pub(crate) async fn repair(state: &ChatState) -> anyhow::Result<()> {
    let started = Instant::now();
    let pass = MemberCountRepair::new(&state.db).pass().await?;
    log(JOB, &pass, started);
    Ok(())
}

/// On the periodic tick: one pass, if one is due.
pub(crate) async fn tick(state: &ChatState) -> anyhow::Result<()> {
    let repair = MemberCountRepair::new(&state.db);
    if !repair.due(DateTime::now()).await? {
        debug!(job = SWEEP_JOB, "room member counts: no pass due");
        return Ok(());
    }
    let started = Instant::now();
    let pass = repair.pass().await?;
    log(SWEEP_JOB, &pass, started);
    Ok(())
}

/// A pass's one line.
fn log(job: &'static str, pass: &MemberCountPass, started: Instant) {
    info!(
        job,
        rooms_read = pass.read,
        changed = pass.changed,
        skipped = pass.skipped,
        more = pass.more,
        ms = started.elapsed().as_millis() as u64,
        "room member counts: a pass"
    );
}
