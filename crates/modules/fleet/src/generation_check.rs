// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-155 P1c, #4704 — every pod reads the rows of the device control sockets
//! it holds, once a period of `rc.presence_sweep_secs` (never under 5 s, 30 s
//! by default), and reads Mongo only: each pod checks its own hub on its own
//! loop, as `resume_scope::spawn_reconciler` does for the resume windows, so
//! this holds on a pod that no control event reaches too.
//!
//! A round collects this pod's entries ([`Hub::held_entries`], no guard held
//! past it) and reads their rows on the primary in one query with a
//! projection (`AgentDao::row_liveness_on_the_primary`). Then each entry
//! takes its [`verdict`]:
//!
//! * **Its row is removed or quarantined (#4704).** The connection ends
//!   through the step a removal's kick runs ([`Hub::end_for_its_row`]): its
//!   goodbye is queued at once, and its cancel fires once
//!   [`REMOVED_CLOSE_WITHIN`] has passed, so the disconnect line reads
//!   `by=removed` or `by=quarantined`. A removed row's goodbye is the
//!   removal's ([`removed_goodbye`], unless `rc.removal_goodbye` is off); a
//!   quarantined row's is the upgrade's, and its socket closes with the
//!   upgrade's 4003 (`crate::socket`). So the socket ends within one period
//!   plus that bound, plus the time of one read.
//! * **No row came back (#4704).** The first read that misses it logs at
//!   info, and the second in a row, on the same connection, ends it as for a
//!   removed row. A read that returns the row clears the count.
//! * **Its row names another tenant.** Logged at warn, never ended.
//! * **Its row is live, and the rotation is on (FR-155 P1c).** An entry below
//!   the row's `token_gen` ends through [`Hub::end_below_generation`], so the
//!   line reads `by=rotated`, the pod keeps the floor, and the sessions go as
//!   at a commit.
//!
//! Each end checks the entry again under its lock, by its connection, so a
//! connection registered after the read is left alone. Only a read that
//! answered ends anything: a failed read ends nothing and logs once, and the
//! next round reads again.
//!
//! `rc.row_liveness_check` is the kill switch. Off, the round is the
//! rotation's alone ([`run`]): spawned only while the rotation is on
//! ([`Hub::set_token_rotation`]), it reads the live rows' `token_gen` and
//! ends only an entry below its row's.
//!
//! [`Hub::held_entries`]: crate::hub::Hub::held_entries
//! [`Hub::end_for_its_row`]: crate::hub::Hub::end_for_its_row
//! [`Hub::end_below_generation`]: crate::hub::Hub::end_below_generation
//! [`Hub::set_token_rotation`]: crate::hub::Hub::set_token_rotation
//! [`REMOVED_CLOSE_WITHIN`]: crate::hub::REMOVED_CLOSE_WITHIN
//! [`removed_goodbye`]: crate::hub::removed_goodbye

use std::collections::HashMap;
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::session::ClientTx;
use roomler_ai_remote_control::signaling::ServerMsg;
use roomler_ai_services::dao::agent::RowLiveness;
use roomler_ai_services::dao::base::DaoResult;
use tracing::{info, warn};

use crate::FleetState;
use crate::hub::{CancelReason, HeldEntry, Hub, KickOutcome};

/// Whether a pod runs the round: while the rotation is on, and whatever the
/// rotation says while `rc.row_liveness_check` is on.
pub fn spawns(rotation: bool, row_liveness_check: bool) -> bool {
    rotation || row_liveness_check
}

/// Start this pod's round, unless neither of its parts runs ([`spawns`]).
/// The first round runs one period after the start.
pub fn spawn(state: FleetState) {
    let rows = state.settings.rc.row_liveness_check;
    if !spawns(state.rc_hub.token_rotation(), rows) {
        return;
    }
    let every = Duration::from_secs(state.settings.rc.presence_sweep_secs.max(5));
    tokio::spawn(async move {
        let mut absent = Absent::default();
        loop {
            tokio::time::sleep(every).await;
            if !rows {
                let ended = run(&state).await;
                if ended > 0 {
                    info!(
                        ended,
                        "agent generation check: entries below their row's generation ended"
                    );
                }
                continue;
            }
            let ended = run_rows(&state, &mut absent).await;
            if ended != Ended::default() {
                info!(
                    rotated = ended.rotated,
                    removed = ended.removed,
                    quarantined = ended.quarantined,
                    "agent row check: connections ended for their rows"
                );
            }
        }
    });
}

/// One round: how many entries it ended. A failed read ends nothing, and
/// the next round reads again.
pub async fn run(state: &FleetState) -> usize {
    let held = state.rc_hub.agent_generations();
    if held.is_empty() {
        return 0;
    }
    let ids: Vec<ObjectId> = held.iter().map(|(agent_id, _, _)| *agent_id).collect();
    let rows: HashMap<ObjectId, (ObjectId, u32)> =
        match state.agents.live_generations_on_the_primary(&ids).await {
            Ok(rows) => rows
                .into_iter()
                .map(|(agent_id, tenant_id, generation)| (agent_id, (tenant_id, generation)))
                .collect(),
            Err(e) => {
                warn!(
                    %e, entries = ids.len(),
                    "agent generation check: rows unreadable; the next round reads again"
                );
                return 0;
            }
        };
    let mut ended = 0;
    for (agent_id, tenant_id, generation) in held {
        if let Some(&(row_tenant, row_generation)) = rows.get(&agent_id)
            && row_tenant == tenant_id
            && generation < row_generation
            && state
                .rc_hub
                .end_below_generation(agent_id, tenant_id, row_generation)
        {
            ended += 1;
        }
    }
    ended
}

/// #4704 — one round with the row part on: what it ended.
pub async fn run_rows(state: &FleetState, absent: &mut Absent) -> Ended {
    let held = state.rc_hub.held_entries();
    if held.is_empty() {
        absent.0.clear();
        return Ended::default();
    }
    let ids: Vec<ObjectId> = held.iter().map(|entry| entry.agent_id).collect();
    let read = state.agents.row_liveness_on_the_primary(&ids).await;
    after_read(
        &state.rc_hub,
        held,
        read,
        Switches {
            rotation: state.rc_hub.token_rotation(),
            removal_goodbye: state.settings.rc.removal_goodbye,
        },
        absent,
    )
}

/// What a round ended, by why.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Ended {
    /// Entries below their row's generation (FR-155 P1c).
    pub rotated: usize,
    /// Connections whose row reads removed, or that two reads in a row did
    /// not return.
    pub removed: usize,
    /// Connections whose row reads quarantined.
    pub quarantined: usize,
}

/// The connections whose row the last read that answered did not return,
/// each by its channel. A failed read leaves it as it was.
#[derive(Debug, Default)]
pub struct Absent(HashMap<ObjectId, ClientTx>);

impl Absent {
    /// Whether the last read that answered missed this connection's row.
    fn missed(&self, entry: &HeldEntry) -> bool {
        self.0
            .get(&entry.agent_id)
            .is_some_and(|tx| tx.same_channel(&entry.tx))
    }

    /// How many connections the last read that answered missed.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the last read that answered missed none.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The two settings a round reads besides the rows.
#[derive(Debug, Clone, Copy)]
pub struct Switches {
    /// The token rotation is on ([`Hub::token_rotation`]): the generation
    /// part runs.
    pub rotation: bool,
    /// `rc.removal_goodbye`: a connection that ends as removed is told.
    pub removal_goodbye: bool,
}

/// What a round does with one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing: the row is live, and the entry is at its generation or above,
    /// or the rotation is off.
    Keep,
    /// The row names another tenant than the entry, or none that reads:
    /// logged, never ended.
    OtherTenant,
    /// The row is live and its generation is above the entry's, with the
    /// rotation on: the rotation's end, at the row's generation.
    BelowGeneration(u32),
    /// The connection ends for its row, with this reason.
    End(CancelReason),
    /// No row came back, and the last read that answered returned it, or
    /// held another connection of the device: logged and kept in mind.
    AbsentOnce,
}

/// What a round does with an entry of `tenant_id`, admitted at `generation`,
/// whose row the read returned as `row` (`None`: not returned). `rotation`
/// is whether the generation part runs, and `missed_before` whether the last
/// read that answered missed the row on the same connection. Removed comes
/// before quarantined, as in `refusal_reason`, and both before the
/// generation.
pub fn verdict(
    tenant_id: ObjectId,
    generation: u32,
    row: Option<&RowLiveness>,
    rotation: bool,
    missed_before: bool,
) -> Verdict {
    let Some(row) = row else {
        return if missed_before {
            Verdict::End(CancelReason::Removed)
        } else {
            Verdict::AbsentOnce
        };
    };
    if row.tenant_id != Some(tenant_id) {
        return Verdict::OtherTenant;
    }
    if row.removed {
        return Verdict::End(CancelReason::Removed);
    }
    if row.quarantined {
        return Verdict::End(CancelReason::Quarantined);
    }
    match row.token_gen {
        Some(row_generation) if rotation && generation < row_generation => {
            Verdict::BelowGeneration(row_generation)
        }
        _ => Verdict::Keep,
    }
}

/// The goodbye queued on a connection that ends for its row: the upgrade's
/// for a quarantined row, which has no switch, and the removal's for any
/// other, unless `rc.removal_goodbye` is off.
pub fn goodbye(reason: CancelReason, removal_goodbye: bool) -> Option<ServerMsg> {
    match reason {
        CancelReason::Quarantined => Some(crate::socket::refused_goodbye()),
        _ => removal_goodbye.then(crate::hub::removed_goodbye),
    }
}

/// Act on one read: a failed one ends nothing, logs once and leaves `absent`
/// as it was; one that answered ends what [`verdict`] says, and `absent`
/// becomes the connections it missed for the first time. No Mongo here: the
/// unit cells drive every arm.
pub fn after_read(
    hub: &Hub,
    held: Vec<HeldEntry>,
    read: DaoResult<Vec<RowLiveness>>,
    switches: Switches,
    absent: &mut Absent,
) -> Ended {
    let rows: HashMap<ObjectId, RowLiveness> = match read {
        Ok(rows) => rows.into_iter().map(|row| (row.agent_id, row)).collect(),
        Err(e) => {
            warn!(
                %e, entries = held.len(),
                "agent row check: rows unreadable; the next round reads again"
            );
            return Ended::default();
        }
    };
    let mut missed = HashMap::new();
    let mut ended = Ended::default();
    for entry in held {
        let row = rows.get(&entry.agent_id);
        let missed_before = absent.missed(&entry);
        match verdict(
            entry.tenant_id,
            entry.generation,
            row,
            switches.rotation,
            missed_before,
        ) {
            Verdict::Keep => {}
            Verdict::OtherTenant => warn!(
                agent_id = %entry.agent_id, tenant_id = %entry.tenant_id,
                row_tenant = ?row.and_then(|row| row.tenant_id),
                "agent row check: the row names another tenant; its socket is left as it is"
            ),
            Verdict::BelowGeneration(row_generation) => {
                if hub.end_below_generation(entry.agent_id, entry.tenant_id, row_generation) {
                    ended.rotated += 1;
                }
            }
            Verdict::AbsentOnce => {
                info!(
                    agent_id = %entry.agent_id,
                    "agent row check: no row read; a second read in a row ends its socket"
                );
                missed.insert(entry.agent_id, entry.tx);
            }
            Verdict::End(reason) => {
                let told = goodbye(reason, switches.removal_goodbye);
                let outcome = hub.end_for_its_row(entry.agent_id, &entry.tx, reason, told);
                if outcome != KickOutcome::NotRegistered {
                    match reason {
                        CancelReason::Quarantined => ended.quarantined += 1,
                        _ => ended.removed += 1,
                    }
                }
            }
        }
    }
    absent.0 = missed;
    ended
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use roomler_ai_remote_control::audit::AuditSink;
    use roomler_ai_remote_control::models::{AgentStatus, OsKind};
    use roomler_ai_remote_control::signaling::AgentCloseReason;
    use roomler_ai_services::dao::base::DaoError;
    use tokio::sync::mpsc;

    use crate::hub::{AgentCancel, REMOVED_CLOSE_WITHIN, REMOVED_GOODBYE, ResumeHello};

    async fn test_hub() -> Hub {
        // The driver connects lazily, and nothing here records audit.
        let client = mongodb::Client::with_uri_str("mongodb://localhost:27017")
            .await
            .expect("a lazy client");
        let (audit, _h) = AuditSink::spawn(client.database("rc_test"));
        Hub::new(audit, None)
    }

    /// A connection as the socket's handler holds it.
    struct Conn {
        cancel: Arc<AgentCancel>,
        rx: mpsc::Receiver<ServerMsg>,
    }

    /// A connection of `agent` in `tenant`, admitted at `generation`.
    fn connect(hub: &Hub, agent: ObjectId, tenant: ObjectId, generation: u32) -> Conn {
        let reg = hub
            .register_agent_resuming(
                agent,
                tenant,
                ObjectId::new(),
                OsKind::Linux,
                2,
                true,
                false,
                generation,
                ResumeHello::default(),
            )
            .expect("no floor here");
        Conn {
            cancel: reg.cancel,
            rx: reg.rx,
        }
    }

    /// A live row of `agent` in `tenant` at `token_gen`.
    fn live(agent: ObjectId, tenant: ObjectId, token_gen: u32) -> RowLiveness {
        RowLiveness {
            agent_id: agent,
            tenant_id: Some(tenant),
            token_gen: Some(token_gen),
            removed: false,
            quarantined: false,
        }
    }

    fn removed(row: RowLiveness) -> RowLiveness {
        RowLiveness {
            removed: true,
            ..row
        }
    }

    fn quarantined(row: RowLiveness) -> RowLiveness {
        RowLiveness {
            quarantined: true,
            ..row
        }
    }

    const ROTATION_ON: Switches = Switches {
        rotation: true,
        removal_goodbye: true,
    };
    const ROTATION_OFF: Switches = Switches {
        rotation: false,
        removal_goodbye: true,
    };

    /// Whether the connection's cancel has fired: a fired one holds a permit,
    /// which this takes.
    fn fired(cancel: &AgentCancel) -> bool {
        use futures::FutureExt;
        cancel.notified().now_or_never().is_some()
    }

    /// The goodbye's text, if `msg` is `rc:goodbye AgentDeleted`.
    fn agent_deleted(msg: Option<ServerMsg>) -> Option<String> {
        match msg {
            Some(ServerMsg::Goodbye {
                reason: AgentCloseReason::AgentDeleted,
                message,
            }) => Some(message),
            _ => None,
        }
    }

    /// The text of the upgrade's goodbye.
    fn upgrades_text() -> String {
        agent_deleted(Some(crate::socket::refused_goodbye())).expect("AgentDeleted")
    }

    // ─── the verdict, with no hub ───────────────────────────────────────

    /// A live row keeps its connection with the rotation on or off, at its
    /// generation or above, and with the rotation off below it too.
    #[test]
    fn a_live_row_keeps_its_connection_with_the_rotation_on_or_off() {
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let row = live(agent, tenant, 3);
        for rotation in [false, true] {
            for generation in [3, 4] {
                assert_eq!(
                    verdict(tenant, generation, Some(&row), rotation, false),
                    Verdict::Keep,
                    "rotation {rotation}, generation {generation}"
                );
            }
        }
        assert_eq!(
            verdict(tenant, 2, Some(&row), false, false),
            Verdict::Keep,
            "with the rotation off, the generation ends nothing"
        );
        let unknown = RowLiveness {
            token_gen: None,
            ..row
        };
        assert_eq!(
            verdict(tenant, 0, Some(&unknown), true, false),
            Verdict::Keep,
            "a generation that does not read ends nothing"
        );
    }

    /// With the rotation on, an entry below its live row's generation takes
    /// the rotation's end, at the row's generation.
    #[test]
    fn with_the_rotation_on_an_entry_below_its_live_rows_generation_takes_the_rotations_end() {
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        assert_eq!(
            verdict(tenant, 2, Some(&live(agent, tenant, 3)), true, false),
            Verdict::BelowGeneration(3)
        );
    }

    /// A removed row ends its connection whatever its status, the
    /// generation and the rotation say, and a quarantined one ends as
    /// quarantined.
    #[test]
    fn a_removed_or_quarantined_row_ends_its_connection_whatever_the_generation() {
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let row = live(agent, tenant, 3);
        for rotation in [false, true] {
            for generation in [2, 3, 4] {
                let case = format!("rotation {rotation}, generation {generation}");
                for (row, want) in [
                    (removed(row.clone()), CancelReason::Removed),
                    (removed(quarantined(row.clone())), CancelReason::Removed),
                    (quarantined(row.clone()), CancelReason::Quarantined),
                ] {
                    assert_eq!(
                        verdict(tenant, generation, Some(&row), rotation, false),
                        Verdict::End(want),
                        "{case}: {row:?}"
                    );
                }
            }
        }
    }

    /// The round ends exactly the rows a registration refuses, by the same
    /// rule (`refusal_reason`), and with the reason it names.
    #[test]
    fn the_round_ends_exactly_the_rows_a_registration_refuses() {
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        for deleted in [false, true] {
            for status in [
                AgentStatus::Online,
                AgentStatus::Offline,
                AgentStatus::Unenrolled,
                AgentStatus::Quarantined,
            ] {
                let row = RowLiveness {
                    removed: deleted,
                    quarantined: status == AgentStatus::Quarantined,
                    ..live(agent, tenant, 0)
                };
                let refused = crate::auth_agent::refusal_reason_parts(deleted, status);
                let want = match (deleted, status) {
                    (true, _) => Verdict::End(CancelReason::Removed),
                    (false, AgentStatus::Quarantined) => Verdict::End(CancelReason::Quarantined),
                    _ => Verdict::Keep,
                };
                assert_eq!(
                    refused.is_some(),
                    want != Verdict::Keep,
                    "{deleted} {status:?}"
                );
                assert_eq!(
                    verdict(tenant, 0, Some(&row), false, false),
                    want,
                    "{deleted} {status:?}"
                );
            }
        }
    }

    /// A row the read does not return ends its connection at the second
    /// read in a row that misses it, as removed, and not at the first.
    #[test]
    fn a_row_not_returned_ends_its_connection_at_the_second_read_in_a_row() {
        let tenant = ObjectId::new();
        for rotation in [false, true] {
            assert_eq!(
                verdict(tenant, 0, None, rotation, false),
                Verdict::AbsentOnce
            );
            assert_eq!(
                verdict(tenant, 0, None, rotation, true),
                Verdict::End(CancelReason::Removed)
            );
        }
    }

    /// A row that names another tenant, or none that reads, is never ended,
    /// removed or quarantined included.
    #[test]
    fn a_row_of_another_tenant_is_never_ended() {
        let (agent, tenant, other) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        for tenant_id in [Some(other), None] {
            let row = RowLiveness {
                tenant_id,
                ..live(agent, tenant, 3)
            };
            for row in [row.clone(), removed(row.clone()), quarantined(row)] {
                assert_eq!(
                    verdict(tenant, 2, Some(&row), true, true),
                    Verdict::OtherTenant,
                    "{row:?}"
                );
            }
        }
    }

    /// The upgrade's goodbye for a quarantined row, whatever
    /// `rc.removal_goodbye` says; the removal's for a removed one, unless it
    /// is off.
    #[test]
    fn a_quarantined_row_is_told_the_upgrades_goodbye_and_a_removed_one_the_removals() {
        for removal_goodbye in [false, true] {
            assert_eq!(
                agent_deleted(goodbye(CancelReason::Quarantined, removal_goodbye)),
                Some(upgrades_text()),
                "rc.removal_goodbye {removal_goodbye}"
            );
        }
        assert_eq!(
            agent_deleted(goodbye(CancelReason::Removed, true)),
            Some(REMOVED_GOODBYE.to_owned())
        );
        assert!(goodbye(CancelReason::Removed, false).is_none());
    }

    /// With `rc.row_liveness_check` off the round is spawned exactly when the
    /// rotation is on, and with it on whatever the rotation says.
    #[test]
    fn the_round_is_spawned_while_either_of_its_parts_runs() {
        assert!(!spawns(false, false));
        assert!(spawns(true, false));
        assert!(spawns(false, true));
        assert!(spawns(true, true));
    }

    // ─── a read, on a hub ───────────────────────────────────────────────

    /// A live row's connection is never ended, with the rotation on or off.
    #[tokio::test(start_paused = true)]
    async fn a_live_rows_connection_is_never_ended_by_a_round() {
        let hub = test_hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let conn = connect(&hub, agent, tenant, 3);
        let mut absent = Absent::default();
        for switches in [ROTATION_OFF, ROTATION_ON] {
            let read = Ok(vec![live(agent, tenant, 3)]);
            let ended = after_read(&hub, hub.held_entries(), read, switches, &mut absent);
            assert_eq!(ended, Ended::default(), "{switches:?}");
        }
        tokio::time::sleep(REMOVED_CLOSE_WITHIN * 2).await;
        assert!(hub.is_agent_online(agent));
        assert!(!fired(&conn.cancel));
        assert!(!conn.cancel.server_ended().get());
        assert!(absent.is_empty());
    }

    /// A removed row's connection leaves the hub at the round, is told the
    /// removal's goodbye at once, and its cancel fires as removed once the
    /// bound passes, and not before.
    #[tokio::test(start_paused = true)]
    async fn a_removed_rows_connection_ends_with_the_removals_goodbye_once_the_bound_passes() {
        let hub = test_hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let mut conn = connect(&hub, agent, tenant, 0);
        let read = Ok(vec![removed(live(agent, tenant, 1))]);
        let ended = after_read(
            &hub,
            hub.held_entries(),
            read,
            ROTATION_OFF,
            &mut Absent::default(),
        );
        assert_eq!(
            ended,
            Ended {
                removed: 1,
                ..Ended::default()
            }
        );
        assert!(!hub.is_agent_online(agent), "out of the hub at the round");
        assert!(
            conn.cancel.server_ended().get(),
            "an end the server decided"
        );
        assert_eq!(
            agent_deleted(conn.rx.try_recv().ok()),
            Some(REMOVED_GOODBYE.to_owned()),
            "the removal's goodbye, queued at the round"
        );
        tokio::time::sleep(REMOVED_CLOSE_WITHIN - Duration::from_millis(1)).await;
        assert!(!fired(&conn.cancel), "not before the bound");
        tokio::time::sleep(Duration::from_millis(2)).await;
        assert!(fired(&conn.cancel), "once the bound passes");
        assert_eq!(conn.cancel.reason(), Some(CancelReason::Removed));
    }

    /// A quarantined row's connection ends as quarantined, told the
    /// upgrade's goodbye.
    #[tokio::test(start_paused = true)]
    async fn a_quarantined_rows_connection_ends_with_the_upgrades_goodbye_as_quarantined() {
        let hub = test_hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let mut conn = connect(&hub, agent, tenant, 0);
        let read = Ok(vec![quarantined(live(agent, tenant, 0))]);
        let switches = Switches {
            rotation: true,
            removal_goodbye: false,
        };
        let ended = after_read(
            &hub,
            hub.held_entries(),
            read,
            switches,
            &mut Absent::default(),
        );
        assert_eq!(
            ended,
            Ended {
                quarantined: 1,
                ..Ended::default()
            }
        );
        assert!(!hub.is_agent_online(agent));
        assert_eq!(
            agent_deleted(conn.rx.try_recv().ok()),
            Some(upgrades_text())
        );
        tokio::time::sleep(REMOVED_CLOSE_WITHIN + Duration::from_millis(1)).await;
        assert!(fired(&conn.cancel));
        assert_eq!(conn.cancel.reason(), Some(CancelReason::Quarantined));
        assert_eq!(
            crate::socket_end::SocketEnd::Cancelled(conn.cancel.reason()).by(),
            Some("quarantined"),
            "the disconnect line names the quarantine"
        );
    }

    /// With `rc.removal_goodbye` off, a removed row's connection is not told,
    /// and ends all the same.
    #[tokio::test(start_paused = true)]
    async fn with_the_removal_goodbye_off_a_removed_rows_connection_ends_untold() {
        let hub = test_hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let mut conn = connect(&hub, agent, tenant, 0);
        let switches = Switches {
            rotation: false,
            removal_goodbye: false,
        };
        let read = Ok(vec![removed(live(agent, tenant, 1))]);
        after_read(
            &hub,
            hub.held_entries(),
            read,
            switches,
            &mut Absent::default(),
        );
        assert!(conn.rx.try_recv().is_err(), "nothing queued");
        tokio::time::sleep(REMOVED_CLOSE_WITHIN + Duration::from_millis(1)).await;
        assert!(fired(&conn.cancel));
        assert_eq!(conn.cancel.reason(), Some(CancelReason::Removed));
    }

    /// A row the read does not return ends its connection at the second
    /// read in a row that misses it, not at the first; a read that returns
    /// it again clears the count.
    #[tokio::test(start_paused = true)]
    async fn a_row_not_returned_ends_its_connection_at_the_second_read_not_the_first() {
        let hub = test_hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let conn = connect(&hub, agent, tenant, 0);
        let mut absent = Absent::default();
        let mut round = |read: Vec<RowLiveness>| {
            after_read(&hub, hub.held_entries(), Ok(read), ROTATION_ON, &mut absent)
        };

        assert_eq!(round(vec![]), Ended::default(), "the first miss");
        assert_eq!(round(vec![live(agent, tenant, 0)]), Ended::default());
        assert_eq!(round(vec![]), Ended::default(), "a first miss again");
        assert!(hub.is_agent_online(agent), "two misses, not in a row");
        assert_eq!(
            round(vec![]),
            Ended {
                removed: 1,
                ..Ended::default()
            },
            "the second miss in a row"
        );
        assert!(!hub.is_agent_online(agent));
        tokio::time::sleep(REMOVED_CLOSE_WITHIN + Duration::from_millis(1)).await;
        assert_eq!(conn.cancel.reason(), Some(CancelReason::Removed));
    }

    /// A failed read ends nothing and leaves the count as it was: the miss
    /// before it and the one after it are two reads in a row.
    #[tokio::test(start_paused = true)]
    async fn a_failed_read_ends_nothing() {
        let hub = test_hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let missing = ObjectId::new();
        let conn = connect(&hub, agent, tenant, 0);
        let gone = connect(&hub, missing, tenant, 0);
        let mut absent = Absent::default();
        let mut round = |read: DaoResult<Vec<RowLiveness>>| {
            after_read(&hub, hub.held_entries(), read, ROTATION_ON, &mut absent)
        };

        assert_eq!(round(Ok(vec![live(agent, tenant, 0)])), Ended::default());
        assert_eq!(round(Err(DaoError::NotFound)), Ended::default());
        assert!(hub.is_agent_online(missing), "a failed read ends nothing");
        assert!(hub.is_agent_online(agent));
        assert_eq!(
            round(Ok(vec![live(agent, tenant, 0)])),
            Ended {
                removed: 1,
                ..Ended::default()
            },
            "the second read in a row that misses the row"
        );
        assert!(!hub.is_agent_online(missing));
        assert!(hub.is_agent_online(agent));
        tokio::time::sleep(REMOVED_CLOSE_WITHIN + Duration::from_millis(1)).await;
        assert!(fired(&gone.cancel));
        assert!(!fired(&conn.cancel), "a live row's connection stays");
    }

    /// The end takes the entry only while it holds the connection the round
    /// collected: a connection registered after the read is left alone.
    #[tokio::test(start_paused = true)]
    async fn an_entry_replaced_after_the_read_is_left_alone() {
        let hub = test_hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let first = connect(&hub, agent, tenant, 0);
        let held = hub.held_entries();
        let newer = connect(&hub, agent, tenant, 0);

        for row in [
            removed(live(agent, tenant, 1)),
            quarantined(live(agent, tenant, 0)),
        ] {
            let read = Ok(vec![row]);
            let ended = after_read(
                &hub,
                held.clone(),
                read,
                ROTATION_ON,
                &mut Absent::default(),
            );
            assert_eq!(
                ended,
                Ended::default(),
                "the newer connection is left alone"
            );
        }
        let mut absent = Absent::default();
        for _ in 0..2 {
            after_read(&hub, held.clone(), Ok(vec![]), ROTATION_ON, &mut absent);
        }
        assert!(
            hub.is_agent_online(agent),
            "the newer connection holds the slot"
        );
        tokio::time::sleep(REMOVED_CLOSE_WITHIN * 2).await;
        assert!(!fired(&newer.cancel), "and its cancel never fires");
        assert_eq!(newer.cancel.reason(), None);
        assert!(!newer.cancel.server_ended().get());
        assert_eq!(
            first.cancel.reason(),
            Some(CancelReason::Replaced),
            "the first connection went as at any displacement"
        );
    }

    /// With the rotation on, an entry below its live row's generation ends
    /// as the rotation's, not the row's: no goodbye, `by=rotated`.
    #[tokio::test(start_paused = true)]
    async fn with_the_rotation_on_an_entry_below_its_rows_generation_ends_as_rotated() {
        let hub = test_hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let mut conn = connect(&hub, agent, tenant, 1);
        let ended = after_read(
            &hub,
            hub.held_entries(),
            Ok(vec![live(agent, tenant, 2)]),
            ROTATION_ON,
            &mut Absent::default(),
        );
        assert_eq!(
            ended,
            Ended {
                rotated: 1,
                ..Ended::default()
            }
        );
        assert!(fired(&conn.cancel));
        assert_eq!(conn.cancel.reason(), Some(CancelReason::Rotated));
        assert!(conn.rx.try_recv().is_err(), "no goodbye");
    }

    /// A row that names another tenant keeps its connection, removed or not.
    #[tokio::test(start_paused = true)]
    async fn a_row_of_another_tenant_keeps_its_connection() {
        let hub = test_hub().await;
        let (agent, tenant) = (ObjectId::new(), ObjectId::new());
        let conn = connect(&hub, agent, tenant, 0);
        let other = removed(live(agent, ObjectId::new(), 1));
        let ended = after_read(
            &hub,
            hub.held_entries(),
            Ok(vec![other]),
            ROTATION_ON,
            &mut Absent::default(),
        );
        assert_eq!(ended, Ended::default());
        tokio::time::sleep(REMOVED_CLOSE_WITHIN * 2).await;
        assert!(hub.is_agent_online(agent));
        assert!(!fired(&conn.cancel));
    }
}
