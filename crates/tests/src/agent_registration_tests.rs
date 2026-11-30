// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4685 — a device's control socket registers only while its row is live,
//! in any order with the device's removal.
//!
//! Every registration reads the device's row on the primary after the Hub
//! admits the connection, and before the connection is announced. A row the
//! upgrade refuses (removed or quarantined), or a row that is gone, ends that
//! connection: its own entry leaves the Hub, the device hears `rc:goodbye
//! AgentDeleted`, then the close frame 4003 `agent_deleted`, and the socket
//! ends, with no Online event and no presence. A live row registers as
//! before: in the Hub, `online` on its row, present. With the token rotation
//! off and on.
//!
//! The row changes while the registration waits at a test's pause right
//! after the admit (`rc.registration_row_check_pause`, which no deployment
//! can set): through the DAO, or through the admin's removal, whose kick
//! takes the entry the admit made.
//!
//! Before the admit, the hello's write of the row matches only a row a
//! registration admits: it writes nothing on a quarantined row or on a
//! removed one (the last cell, at the DAO).

use std::time::Duration;

use bson::doc;
use bson::oid::ObjectId;
use futures::StreamExt;
use roomler_ai_remote_control::models::{AgentCaps, AgentStatus};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::agent_removal_tests::{Heard, Ws, listen, still_served, wait_registered};
use crate::fixtures::seed::SeededTenant;
use crate::fixtures::test_app::TestApp;
use crate::session_media_plan_tests::Logged;

/// The registration's pause after its admit, which a cell changes the row in.
const PAUSE: Duration = Duration::from_secs(3);
/// What a cell gives the server on top of the pause.
const SLACK: Duration = Duration::from_secs(5);
/// How far into the pause a cell's change of the row may land: the admit is
/// seen up to one poll after it is made.
const WITHIN: Duration = Duration::from_secs(2);

const DISCONNECTED: &str = "remote-control agent WS disconnected";

/// The pod's settings for a cell: the pause, and the token rotation.
fn paused(rotation: bool) -> impl FnOnce(&mut roomler_ai_config::Settings) {
    move |s| {
        s.rc.registration_row_check_pause = Some(PAUSE);
        s.rc.agent_token_rotation = rotation;
    }
}

/// Connect the device and wait for the Hub's admit: its registration then
/// waits at the pause, before its read of the row. Returns when the admit
/// was seen.
async fn connect_admitted(app: &TestApp, agent_id: &str, token: &str) -> (Ws, ObjectId, Instant) {
    let ws = connect_agent(app, token).await;
    let aid = wait_registered(app, agent_id).await;
    (ws, aid, Instant::now())
}

/// The cell changed the row inside the pause, so the registration reads the
/// row as the change left it.
fn assert_inside_the_pause(seen: Instant, case: &str) {
    assert!(
        seen.elapsed() < WITHIN,
        "{case}: precondition: the row changed {:?} after the admit was seen, \
         inside the {PAUSE:?} pause",
        seen.elapsed()
    );
}

/// The device hears `rc:goodbye AgentDeleted`, then the close frame 4003
/// `agent_deleted`, and its socket ends.
async fn assert_answered_with_the_goodbye(ws: &mut Ws, case: &str) {
    match listen(ws, PAUSE + SLACK).await {
        Heard::Goodbye(v) => assert_eq!(v["reason"], "agent_deleted", "{case}: {v}"),
        other => panic!("{case}: the device hears rc:goodbye AgentDeleted; heard {other:?}"),
    }
    match tokio::time::timeout(SLACK, ws.next()).await {
        Ok(Some(Ok(Message::Close(Some(frame))))) => {
            assert_eq!(u16::from(frame.code), 4003, "{case}: {frame:?}");
            assert_eq!(frame.reason.as_str(), "agent_deleted", "{case}: {frame:?}");
        }
        other => panic!("{case}: then the close frame 4003 agent_deleted; got {other:?}"),
    }
    match tokio::time::timeout(SLACK, ws.next()).await {
        Ok(None) | Ok(Some(Err(_))) => {}
        other => panic!("{case}: then the socket ends; got {other:?}"),
    }
}

/// Whether a pod claims the device's presence: `None` with no Redis.
async fn present(app: &TestApp, aid: ObjectId) -> Option<bool> {
    let redis = app.state.redis_pubsub.as_ref()?;
    Some(
        redis
            .agent_presence_exists(&aid.to_hex())
            .await
            .expect("the presence lookup"),
    )
}

/// The device's row as the database holds it, a tombstone included.
async fn row(app: &TestApp, aid: ObjectId) -> Option<bson::Document> {
    app.db
        .collection::<bson::Document>("agents")
        .find_one(doc! { "_id": aid })
        .await
        .expect("the row's read")
}

/// The disconnect line of the device's connection, once it is logged.
async fn disconnect_line(logged: &Logged, agent_id: &str) -> String {
    let deadline = Instant::now() + SLACK;
    loop {
        if let Some(line) = logged
            .text()
            .lines()
            .find(|l| l.contains(DISCONNECTED) && l.contains(agent_id))
        {
            return line.to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "no disconnect line for {agent_id}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The admin's `DELETE …/agent/{id}`, through `app`.
async fn remove(app: &TestApp, seeded: &SeededTenant, agent_id: &str) {
    let resp = app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the removal itself");
}

/// How a cell removes the device's row.
#[derive(Debug, Clone, Copy)]
enum Removal {
    /// A permanent device's row is tombstoned.
    Tombstoned,
    /// A temporary device's row is deleted.
    Deleted,
}

/// A row removed while the registration waits: the registration's read finds
/// it removed, or gone, and the connection ends through the socket's
/// teardown, whose disconnect line says `cause=refused`.
#[tokio::test]
async fn a_registration_whose_row_is_removed_by_its_check_is_answered_with_the_goodbye() {
    let logged = Logged::default();
    let _log = logged.install();
    for rotation in [false, true] {
        let app = TestApp::spawn_with_settings(paused(rotation)).await;
        let seeded = app
            .seed_tenant(&format!("rgrm{}", u8::from(rotation)))
            .await;
        let tenant_id = ObjectId::parse_str(&seeded.tenant_id).unwrap();
        let agents = &app.state.fleet().agents;
        for removal in [Removal::Tombstoned, Removal::Deleted] {
            let case = format!("rotation {rotation}, {removal:?}");
            let (agent_id, token) =
                enroll(&app, &seeded, &format!("mach-rgrm-{rotation}-{removal:?}")).await;
            if matches!(removal, Removal::Deleted) {
                let aid = ObjectId::parse_str(&agent_id).unwrap();
                agents
                    .set_ephemeral(aid, Some(60))
                    .await
                    .expect("mark the device temporary");
            }
            let (mut ws, aid, seen) = connect_admitted(&app, &agent_id, &token).await;
            let removed = match removal {
                Removal::Tombstoned => agents.soft_delete(tenant_id, aid).await,
                Removal::Deleted => agents.hard_delete_ephemeral(tenant_id, aid).await,
            };
            assert!(
                removed.expect("the row's removal"),
                "{case}: the row is removed"
            );
            assert_inside_the_pause(seen, &case);

            assert_answered_with_the_goodbye(&mut ws, &case).await;
            assert!(
                !app.state.fleet().rc_hub.is_agent_online(aid),
                "{case}: the Hub holds no entry for the device"
            );
            assert_ne!(present(&app, aid).await, Some(true), "{case}: no presence");
            let row = row(&app, aid).await;
            match removal {
                Removal::Tombstoned => assert!(
                    row.is_some_and(|r| r.get_datetime("deleted_at").is_ok()),
                    "{case}: the tombstone stands"
                ),
                Removal::Deleted => assert!(row.is_none(), "{case}: the row stays gone"),
            }
            let line = disconnect_line(&logged, &agent_id).await;
            assert!(line.contains(" cause=refused"), "{case}: {line}");
        }
    }
}

/// A row quarantined while the registration waits is answered as a removed
/// one, and the refusal writes nothing on the row.
#[tokio::test]
async fn a_registration_whose_row_is_quarantined_by_its_check_is_answered_with_the_goodbye() {
    for rotation in [false, true] {
        let case = format!("rotation {rotation}");
        let app = TestApp::spawn_with_settings(paused(rotation)).await;
        let seeded = app
            .seed_tenant(&format!("rgrq{}", u8::from(rotation)))
            .await;
        let (agent_id, token) = enroll(&app, &seeded, &format!("mach-rgrq-{rotation}")).await;
        let (mut ws, aid, seen) = connect_admitted(&app, &agent_id, &token).await;
        let quarantined = app
            .state
            .fleet()
            .agents
            .mark_status(aid, AgentStatus::Quarantined)
            .await;
        assert!(
            quarantined.expect("the quarantine"),
            "{case}: the row is quarantined"
        );
        assert_inside_the_pause(seen, &case);

        assert_answered_with_the_goodbye(&mut ws, &case).await;
        assert!(
            !app.state.fleet().rc_hub.is_agent_online(aid),
            "{case}: the Hub holds no entry for the device"
        );
        assert_ne!(present(&app, aid).await, Some(true), "{case}: no presence");
        let row = row(&app, aid).await.expect("the row");
        assert_eq!(
            row.get_str("status").ok(),
            Some("quarantined"),
            "{case}: the refusal writes nothing on the row"
        );
        assert_ne!(
            row.get_str("last_presence").ok(),
            Some("online"),
            "{case}: no Online event"
        );
    }
}

/// The same pause with the row left live: the connection registers as it
/// does with no pause, and is announced once the read admits it.
#[tokio::test]
async fn a_registration_whose_row_is_live_registers_as_before() {
    for rotation in [false, true] {
        let case = format!("rotation {rotation}");
        let app = TestApp::spawn_with_settings(paused(rotation)).await;
        let seeded = app
            .seed_tenant(&format!("rgrl{}", u8::from(rotation)))
            .await;
        let (agent_id, token) = enroll(&app, &seeded, &format!("mach-rgrl-{rotation}")).await;
        let (mut ws, aid, _) = connect_admitted(&app, &agent_id, &token).await;
        tokio::time::sleep(PAUSE).await;

        assert!(
            still_served(&mut ws).await,
            "{case}: the socket is served after the registration's read"
        );
        assert!(
            app.state.fleet().rc_hub.is_agent_online(aid),
            "{case}: registered"
        );
        let row = row(&app, aid).await.expect("the row");
        assert_eq!(row.get_str("status").ok(), Some("online"), "{case}");
        assert_eq!(
            row.get_str("last_presence").ok(),
            Some("online"),
            "{case}: the Online event"
        );
        if let Some(claimed) = present(&app, aid).await {
            assert!(claimed, "{case}: present");
        }
    }
}

/// The admin's removal while the registration waits: the removal's kick
/// takes the entry the admit made, and the registration's read then finds
/// the row removed. The device hears the goodbye once, then the close frame.
#[tokio::test]
async fn a_registered_connection_is_taken_by_its_devices_removal() {
    for rotation in [false, true] {
        let case = format!("rotation {rotation}");
        let app = TestApp::spawn_with_settings(paused(rotation)).await;
        let seeded = app
            .seed_tenant(&format!("rgrk{}", u8::from(rotation)))
            .await;
        let (agent_id, token) = enroll(&app, &seeded, &format!("mach-rgrk-{rotation}")).await;
        let (mut ws, aid, seen) = connect_admitted(&app, &agent_id, &token).await;
        remove(&app, &seeded, &agent_id).await;
        assert_inside_the_pause(seen, &case);
        assert!(
            !app.state.fleet().rc_hub.is_agent_online(aid),
            "{case}: the kick takes the entry"
        );

        assert_answered_with_the_goodbye(&mut ws, &case).await;
        assert!(
            !app.state.fleet().rc_hub.is_agent_online(aid),
            "{case}: the Hub holds no entry for the device"
        );
        assert_ne!(present(&app, aid).await, Some(true), "{case}: no presence");
    }
}

/// The same removal through the other pod: the control channel's kick on the
/// pod that holds the entry, or that pod's read of the row, ends the
/// connection, and the device hears the goodbye once, then the close frame.
#[tokio::test]
async fn a_registered_connection_is_taken_by_its_devices_removal_on_another_pod() {
    let (app1, app2) =
        TestApp::spawn_pair(|s| s.rc.registration_row_check_pause = Some(PAUSE)).await;
    if app1.state.redis_pubsub.is_none() {
        eprintln!("skipping: no Redis available");
        return;
    }
    let case = "removed through pod 2";
    let seeded = app1.seed_tenant("rgrk2").await;
    let (agent_id, token) = enroll(&app1, &seeded, "mach-rgrk2").await;
    let (mut ws, aid, seen) = connect_admitted(&app1, &agent_id, &token).await;
    assert!(
        !app2.state.fleet().rc_hub.is_agent_online(aid),
        "the entry is on pod 1 only"
    );
    remove(&app2, &seeded, &agent_id).await;
    assert_inside_the_pause(seen, case);

    assert_answered_with_the_goodbye(&mut ws, case).await;
    assert!(
        !app1.state.fleet().rc_hub.is_agent_online(aid),
        "{case}: the Hub holds no entry for the device on pod 1"
    );
    assert!(!app2.state.fleet().rc_hub.is_agent_online(aid), "{case}");
    assert_ne!(present(&app1, aid).await, Some(true), "{case}: no presence");
}

/// The hello's write of the row matches only a row a registration admits. On
/// a live row it writes `online`, the connection's id and what the device
/// reports. On a quarantined row and on a removed one it writes nothing and
/// answers `false`, as it does for a row that is gone, so the registration's
/// read finds each of them as it was.
#[tokio::test]
async fn a_hello_writes_only_on_a_row_a_registration_admits() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rghw").await;
    let tenant_id = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let agents = &app.state.fleet().agents;
    let hello = |aid: ObjectId, conn: &'static str| async move {
        agents
            .update_hello(
                aid,
                "9.9.9",
                &[],
                &AgentCaps::default(),
                &[],
                "",
                "",
                "",
                false,
                conn,
            )
            .await
            .expect("the hello's write")
    };

    let (agent_id, _) = enroll(&app, &seeded, "mach-rghw-live").await;
    let live = ObjectId::parse_str(&agent_id).unwrap();
    assert!(hello(live, "conn-live").await, "a live row is written");
    let written = row(&app, live).await.expect("the live row");
    assert_eq!(written.get_str("status").ok(), Some("online"));
    assert_eq!(written.get_str("conn_id").ok(), Some("conn-live"));
    assert_eq!(written.get_str("agent_version").ok(), Some("9.9.9"));

    let (agent_id, _) = enroll(&app, &seeded, "mach-rghw-quarantined").await;
    let quarantined = ObjectId::parse_str(&agent_id).unwrap();
    assert!(
        agents
            .mark_status(quarantined, AgentStatus::Quarantined)
            .await
            .expect("the quarantine"),
        "the row is quarantined"
    );
    let before = row(&app, quarantined).await.expect("the quarantined row");
    assert!(
        !hello(quarantined, "conn-quarantined").await,
        "a quarantined row is not written"
    );
    assert_eq!(
        row(&app, quarantined).await.as_ref(),
        Some(&before),
        "a quarantined row stays as it was"
    );

    let (agent_id, _) = enroll(&app, &seeded, "mach-rghw-removed").await;
    let removed = ObjectId::parse_str(&agent_id).unwrap();
    assert!(
        agents
            .soft_delete(tenant_id, removed)
            .await
            .expect("the removal"),
        "the row is removed"
    );
    let before = row(&app, removed).await.expect("the tombstone");
    assert!(
        !hello(removed, "conn-removed").await,
        "a removed row is not written"
    );
    assert_eq!(
        row(&app, removed).await.as_ref(),
        Some(&before),
        "a removed row stays as it was"
    );

    assert!(
        !hello(ObjectId::new(), "conn-gone").await,
        "a row that is gone is not written"
    );
}
