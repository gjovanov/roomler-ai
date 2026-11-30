// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4704 — each pod's round ends a device's control socket once its row is
//! removed or quarantined, and the presence writes leave the `status` of a
//! removed or a quarantined row as it is.
//!
//! The pods run their round every [`ROUND_SECS`] (`rc.presence_sweep_secs`,
//! never under 5 s). Each cell writes the row's change through the DAO and
//! reads the round's answer on the device's socket. A removed row's socket
//! hears the removal's goodbye and ends with `by=removed` within one round and
//! the removal's bound. A quarantined row's socket hears the upgrade's goodbye
//! and its close frame 4003 `agent_deleted`, and ends with `by=quarantined`.
//! A row that is gone ends its socket at the second round that does not read
//! it, not at the first. A live row's socket stays served, with the token
//! rotation off and on. With `rc.row_liveness_check` off or on, an entry below
//! its row's generation ends as the rotation's, with the rotation on.
//!
//! The last cells are the DAO's: a heartbeat on a live `offline` row sets it
//! `online` and hands back the row as it was; on a quarantined row or a
//! removed one it writes its other fields and leaves the `status`; and the
//! three writes of a `status` leave such a row as it was.

use std::time::Duration;

use bson::oid::ObjectId;
use bson::{Document, doc};
use futures::StreamExt;
use roomler_ai_mod_fleet::generation_check::goodbye;
use roomler_ai_mod_fleet::hub::{CancelReason, REMOVED_CLOSE_WITHIN, REMOVED_GOODBYE};
use roomler_ai_remote_control::models::AgentStatus;
use roomler_ai_remote_control::signaling::ServerMsg;
use serde_json::Value;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::agent_removal_tests::{Heard, Ws, listen, still_served, wait_registered};
use crate::fixtures::seed::SeededTenant;
use crate::fixtures::test_app::TestApp;
use crate::session_media_plan_tests::Logged;

/// How often the cells' pods run their round.
const ROUND_SECS: u64 = 5;
const ROUND: Duration = Duration::from_secs(ROUND_SECS);
/// What a cell allows on top of a bound: the round's read and the
/// teardown's own time on a loaded runner.
const SLACK: Duration = Duration::from_secs(4);
/// How often a cell reads the log.
const SAMPLE: Duration = Duration::from_millis(50);
/// The agent socket's disconnect line (#3517).
const DISCONNECTED: &str = "remote-control agent WS disconnected";
/// The round's line for a row it did not read.
const NO_ROW_READ: &str = "agent row check: no row read";

/// A pod that runs its round every [`ROUND_SECS`], with the token rotation
/// and the row check as given.
async fn spawn(rotation: bool, row_check: bool) -> TestApp {
    TestApp::spawn_with_settings(move |s| {
        s.rc.presence_sweep_secs = ROUND_SECS;
        s.rc.agent_token_rotation = rotation;
        s.rc.row_liveness_check = row_check;
    })
    .await
}

fn tenant_of(seeded: &SeededTenant) -> ObjectId {
    ObjectId::parse_str(&seeded.tenant_id).unwrap()
}

/// A device enrolled in `seeded`, its socket connected and registered.
async fn connected(app: &TestApp, seeded: &SeededTenant, machine: &str) -> (String, ObjectId, Ws) {
    let (agent_id, token) = enroll(app, seeded, machine).await;
    let ws = connect_agent(app, &token).await;
    let aid = wait_registered(app, &agent_id).await;
    (agent_id, aid, ws)
}

/// The device's row as the database holds it, a tombstone included.
async fn row(app: &TestApp, aid: ObjectId) -> Option<Document> {
    app.db
        .collection::<Document>("agents")
        .find_one(doc! { "_id": aid })
        .await
        .expect("the row's read")
}

/// The first line of the capture that holds both `what` and `agent_id`,
/// once it is logged, and when it was first seen; `None` after `within`.
async fn line_within(
    logged: &Logged,
    what: &str,
    agent_id: &str,
    within: Duration,
) -> Option<(String, Instant)> {
    let deadline = Instant::now() + within;
    loop {
        if let Some(line) = logged
            .text()
            .lines()
            .find(|l| l.contains(what) && l.contains(agent_id))
        {
            return Some((line.to_owned(), Instant::now()));
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(SAMPLE).await;
    }
}

/// The disconnect line of the device's connection, once it is logged.
async fn disconnect_line(logged: &Logged, agent_id: &str) -> String {
    match line_within(logged, DISCONNECTED, agent_id, SLACK).await {
        Some((line, _)) => line,
        None => panic!("no disconnect line for {agent_id}"),
    }
}

/// The device hears `rc:goodbye AgentDeleted` with `message` within
/// `within`.
async fn assert_told(ws: &mut Ws, message: &str, within: Duration, case: &str) {
    match listen(ws, within).await {
        Heard::Goodbye(v) => {
            assert_eq!(v["reason"], "agent_deleted", "{case}: {v}");
            assert_eq!(v["message"], message, "{case}: {v}");
        }
        other => panic!("{case}: the device hears rc:goodbye AgentDeleted; heard {other:?}"),
    }
}

/// The socket ends within `within`, with no second goodbye: the close frame
/// it heard on the way, if any.
async fn ends_within(ws: &mut Ws, within: Duration, case: &str) -> Option<(u16, String)> {
    let deadline = Instant::now() + within;
    let mut close = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, ws.next()).await {
            Err(_) => panic!("{case}: the socket ends within {within:?}"),
            Ok(None) | Ok(Some(Err(_))) => return close,
            Ok(Some(Ok(Message::Close(frame)))) => {
                close = frame.map(|f| (u16::from(f.code), f.reason.as_str().to_owned()));
            }
            Ok(Some(Ok(Message::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap_or_default();
                assert_ne!(v["t"], "rc:goodbye", "{case}: one goodbye only: {v}");
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

/// The text of the goodbye the round queues for `reason`.
fn told(reason: CancelReason) -> String {
    match goodbye(reason, true) {
        Some(ServerMsg::Goodbye { message, .. }) => message,
        other => panic!("a goodbye for {reason:?}; got {other:?}"),
    }
}

/// A removed row's socket hears the removal's goodbye and ends with
/// `by=removed` within one round and the removal's bound, with the token
/// rotation off and on. The row's removal is the DAO's own write.
#[tokio::test]
async fn a_removed_rows_socket_ends_within_one_round_and_the_removals_bound() {
    let logged = Logged::default();
    let _log = logged.install();
    for rotation in [false, true] {
        let case = format!("rotation {rotation}");
        let app = spawn(rotation, true).await;
        let seeded = app
            .seed_tenant(&format!("rrrm{}", u8::from(rotation)))
            .await;
        let (agent_id, aid, mut ws) =
            connected(&app, &seeded, &format!("mach-rrrm-{rotation}")).await;

        let at = Instant::now();
        assert!(
            app.state
                .fleet()
                .agents
                .soft_delete(tenant_of(&seeded), aid)
                .await
                .expect("the removal"),
            "{case}: the row is removed"
        );
        assert_told(&mut ws, REMOVED_GOODBYE, ROUND + SLACK, &case).await;
        ends_within(&mut ws, REMOVED_CLOSE_WITHIN + SLACK, &case).await;
        assert!(
            at.elapsed() < ROUND + REMOVED_CLOSE_WITHIN + SLACK,
            "{case}: within one round and the bound: {:?}",
            at.elapsed()
        );
        let line = disconnect_line(&logged, &agent_id).await;
        assert!(
            line.contains(" cause=cancelled") && line.contains(" by=removed"),
            "{case}: {line}"
        );
        assert!(
            !app.state.fleet().rc_hub.is_agent_online(aid),
            "{case}: the Hub holds no entry for the device"
        );
    }
}

/// A quarantined row's socket hears the upgrade's goodbye, then its close
/// frame 4003 `agent_deleted`, and ends with `by=quarantined` within one
/// round and the bound, with the token rotation off and on. The row reads
/// quarantined after it.
#[tokio::test]
async fn a_quarantined_rows_socket_ends_with_the_upgrades_goodbye_and_close() {
    let logged = Logged::default();
    let _log = logged.install();
    for rotation in [false, true] {
        let case = format!("rotation {rotation}");
        let app = spawn(rotation, true).await;
        let seeded = app
            .seed_tenant(&format!("rrrq{}", u8::from(rotation)))
            .await;
        let (agent_id, aid, mut ws) =
            connected(&app, &seeded, &format!("mach-rrrq-{rotation}")).await;

        let at = Instant::now();
        assert!(
            app.state
                .fleet()
                .agents
                .mark_status(aid, AgentStatus::Quarantined)
                .await
                .expect("the quarantine"),
            "{case}: the row is quarantined"
        );
        let upgrades = told(CancelReason::Quarantined);
        assert_ne!(
            upgrades, REMOVED_GOODBYE,
            "the upgrade's goodbye is its own"
        );
        assert_told(&mut ws, &upgrades, ROUND + SLACK, &case).await;
        assert_eq!(
            ends_within(&mut ws, REMOVED_CLOSE_WITHIN + SLACK, &case).await,
            Some((4003, "agent_deleted".to_owned())),
            "{case}: the upgrade's close frame"
        );
        assert!(
            at.elapsed() < ROUND + REMOVED_CLOSE_WITHIN + SLACK,
            "{case}: within one round and the bound: {:?}",
            at.elapsed()
        );
        let line = disconnect_line(&logged, &agent_id).await;
        assert!(
            line.contains(" cause=cancelled") && line.contains(" by=quarantined"),
            "{case}: {line}"
        );
        assert!(!app.state.fleet().rc_hub.is_agent_online(aid), "{case}");
        let row = row(&app, aid).await.expect("the row");
        assert_eq!(
            row.get_str("status").ok(),
            Some("quarantined"),
            "{case}: the row reads quarantined after its socket's end"
        );
    }
}

/// A row that is gone ends its socket at the second round that does not
/// read it, with `by=removed`, and not at the first: right after the first
/// round's line the socket is still served.
#[tokio::test]
async fn a_row_not_returned_ends_its_socket_at_the_second_round_not_the_first() {
    let logged = Logged::default();
    let _log = logged.install();
    let app = spawn(false, true).await;
    let seeded = app.seed_tenant("rrrg").await;
    let (agent_id, aid, mut ws) = connected(&app, &seeded, "mach-rrrg").await;
    let agents = &app.state.fleet().agents;
    agents
        .set_ephemeral(aid, Some(60))
        .await
        .expect("mark the device temporary");
    assert!(
        agents
            .hard_delete_ephemeral(tenant_of(&seeded), aid)
            .await
            .expect("the row's delete"),
        "the row is gone"
    );

    let (_, first) = line_within(&logged, NO_ROW_READ, &agent_id, ROUND + SLACK)
        .await
        .expect("the first round logs the row it did not read");
    assert!(
        still_served(&mut ws).await,
        "after the first round, the socket is still served"
    );
    assert_told(&mut ws, REMOVED_GOODBYE, ROUND + SLACK, "the second round").await;
    assert!(
        first.elapsed() > ROUND - Duration::from_secs(1),
        "the goodbye comes with the second round: {:?} after the first",
        first.elapsed()
    );
    ends_within(&mut ws, REMOVED_CLOSE_WITHIN + SLACK, "gone").await;
    let line = disconnect_line(&logged, &agent_id).await;
    assert!(line.contains(" by=removed"), "{line}");
}

/// A live row's socket stays served through two rounds and the bound, with
/// the token rotation off and on, and no disconnect line is written.
#[tokio::test]
async fn a_live_rows_socket_stays_served_through_the_rounds() {
    let logged = Logged::default();
    let _log = logged.install();
    let mut served = Vec::new();
    for rotation in [false, true] {
        let app = spawn(rotation, true).await;
        let seeded = app
            .seed_tenant(&format!("rrrl{}", u8::from(rotation)))
            .await;
        let (agent_id, _, ws) = connected(&app, &seeded, &format!("mach-rrrl-{rotation}")).await;
        served.push((rotation, app, agent_id, ws));
    }
    tokio::time::sleep(2 * ROUND + REMOVED_CLOSE_WITHIN).await;
    for (rotation, app, agent_id, mut ws) in served {
        assert!(still_served(&mut ws).await, "rotation {rotation}: served");
        let aid = ObjectId::parse_str(&agent_id).unwrap();
        assert!(app.state.fleet().rc_hub.is_agent_online(aid));
        assert!(
            !logged
                .text()
                .lines()
                .any(|l| l.contains(DISCONNECTED) && l.contains(&agent_id)),
            "rotation {rotation}: no disconnect line"
        );
    }
}

/// With the token rotation on, an entry below its row's generation ends as
/// the rotation's within one round, with no goodbye and `by=rotated`, with
/// `rc.row_liveness_check` off and on. The row's generation is raised in
/// the database, as a rotation's commit writes it.
#[tokio::test]
async fn an_entry_below_its_rows_generation_ends_as_the_rotations_with_the_row_check_off_or_on() {
    let logged = Logged::default();
    let _log = logged.install();
    for row_check in [false, true] {
        let case = format!("row check {row_check}");
        let app = spawn(true, row_check).await;
        let seeded = app
            .seed_tenant(&format!("rrrr{}", u8::from(row_check)))
            .await;
        let (agent_id, aid, mut ws) =
            connected(&app, &seeded, &format!("mach-rrrr-{row_check}")).await;
        app.db
            .collection::<Document>("agents")
            .update_one(doc! { "_id": aid }, doc! { "$inc": { "token_gen": 1 } })
            .await
            .expect("the row's generation");

        match listen(&mut ws, ROUND + SLACK).await {
            Heard::Closed => {}
            other => panic!("{case}: the rotation's end, with no goodbye; heard {other:?}"),
        }
        let line = disconnect_line(&logged, &agent_id).await;
        assert!(line.contains(" by=rotated"), "{case}: {line}");
    }
}

/// The equal case of the heartbeat: on a live `offline` row it sets `online`
/// with its other fields, and hands back the row as it was.
#[tokio::test]
async fn a_heartbeat_sets_a_live_offline_row_online_and_hands_back_the_row_as_it_was() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rrhb").await;
    let (agent_id, _) = enroll(&app, &seeded, "mach-rrhb").await;
    let aid = ObjectId::parse_str(&agent_id).unwrap();
    let agents = &app.state.fleet().agents;
    assert!(agents.mark_status(aid, AgentStatus::Offline).await.unwrap());
    let name = row(&app, aid)
        .await
        .unwrap()
        .get_str("name")
        .unwrap()
        .to_owned();

    let before = agents
        .touch_heartbeat(aid, Some("203.0.113.7:3478"), Some("0.4.1"), None, None)
        .await
        .expect("the heartbeat")
        .expect("the row as it was");
    assert_eq!(before.name, name);
    let after = row(&app, aid).await.unwrap();
    assert_eq!(after.get_str("status").ok(), Some("online"));
    assert_eq!(
        after.get_str("warm_relay_endpoint").ok(),
        Some("203.0.113.7:3478")
    );
    assert_eq!(after.get_str("companion_version").ok(), Some("0.4.1"));
}

/// How a cell takes the row out of the ones a registration admits.
#[derive(Debug, Clone, Copy)]
enum NotAdmitted {
    Quarantined,
    Removed,
}

/// A heartbeat on a quarantined or a removed row writes its other fields,
/// leaves the `status`, and hands back the row as it was; then the three
/// writes of a `status` leave the row as it was and answer that they wrote
/// nothing. A quarantined row reads quarantined after the four.
#[tokio::test]
async fn a_quarantined_or_removed_row_keeps_its_status_through_the_four_presence_writes() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rrpw").await;
    let agents = &app.state.fleet().agents;
    for how in [NotAdmitted::Quarantined, NotAdmitted::Removed] {
        let case = format!("{how:?}");
        let (agent_id, _) = enroll(&app, &seeded, &format!("mach-rrpw-{how:?}")).await;
        let aid = ObjectId::parse_str(&agent_id).unwrap();
        app.db
            .collection::<Document>("agents")
            .update_one(
                doc! { "_id": aid },
                doc! { "$set": { "conn_id": "this-connection" } },
            )
            .await
            .expect("the hello's connection on the row");
        assert!(agents.mark_status(aid, AgentStatus::Offline).await.unwrap());
        match how {
            NotAdmitted::Quarantined => assert!(
                agents
                    .mark_status(aid, AgentStatus::Quarantined)
                    .await
                    .unwrap()
            ),
            NotAdmitted::Removed => {
                assert!(agents.soft_delete(tenant_of(&seeded), aid).await.unwrap())
            }
        }
        let status = row(&app, aid)
            .await
            .unwrap()
            .get_str("status")
            .unwrap()
            .to_owned();
        let name = row(&app, aid)
            .await
            .unwrap()
            .get_str("name")
            .unwrap()
            .to_owned();

        let before = agents
            .touch_heartbeat(aid, Some("203.0.113.9:3478"), Some("0.4.2"), None, None)
            .await
            .expect("the heartbeat")
            .expect("the row as it was");
        assert_eq!(before.name, name, "{case}");
        let beat = row(&app, aid).await.unwrap();
        assert_eq!(beat.get_str("status").ok(), Some(status.as_str()), "{case}");
        assert_eq!(
            beat.get_str("warm_relay_endpoint").ok(),
            Some("203.0.113.9:3478"),
            "{case}: the beat's other fields"
        );
        assert_eq!(
            beat.get_str("companion_version").ok(),
            Some("0.4.2"),
            "{case}"
        );

        assert!(
            !agents
                .mark_offline_if_conn(aid, "this-connection")
                .await
                .unwrap(),
            "{case}: the teardown's write"
        );
        assert!(
            !agents.mark_status(aid, AgentStatus::Online).await.unwrap(),
            "{case}: one status"
        );
        assert_eq!(
            agents
                .mark_status_many(&[aid], AgentStatus::Online)
                .await
                .unwrap(),
            0,
            "{case}: the shutdown's write"
        );
        assert_eq!(
            row(&app, aid).await.as_ref(),
            Some(&beat),
            "{case}: the row stays as it was"
        );
        if matches!(how, NotAdmitted::Quarantined) {
            assert_eq!(beat.get_str("status").ok(), Some("quarantined"));
        }
    }
}
