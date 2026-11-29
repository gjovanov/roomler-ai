// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-162 P0 — the socket table on a real server.
//!
//! The table's own rules are unit-tested where it lives
//! (`crates/core/src/ws/budget.rs`), and the record's shape beside it
//! (`budget_record.rs`). These cells prove what only a server with a
//! database can: the pod's status shows what the table holds, an hour
//! reaches `stats_sockets` in the shape the reader reads, a second write of
//! one hour replaces the first, and the two switches do what they say.

use std::time::Duration;

use bson::{Document, doc, oid::ObjectId};
use roomler_core::ws::budget::{Gauges, Level, Policy, Role, SocketBudget, wall_ms};
use roomler_core::ws::budget_record::{HOUR_MS, RECORD_VERSION, record_now};
use tokio_tungstenite::connect_async;

use crate::agent_presence_tests::{enroll, open_agent_socket, say_hello, urlencode};
use crate::fixtures::test_app::TestApp;
use crate::tunnel_tests::{enroll_tunnel_client_with_token, wait_agent_online};

const SOCKETS: &str = "stats_sockets";

async fn rows(app: &TestApp) -> Vec<Document> {
    let mut found = Vec::new();
    let mut cursor = app
        .db
        .collection::<Document>(SOCKETS)
        .find(doc! {})
        .await
        .unwrap();
    while let Some(row) = futures::TryStreamExt::try_next(&mut cursor).await.unwrap() {
        found.push(row);
    }
    found
}

/// The pod's recorder takes the hour when the clock's hour ends. A cell that
/// reads an hour waits out the last minute of one before its pod starts, so
/// the hour it reads is whole: a cell is over in seconds, and its own waits
/// end at ten.
async fn clear_of_the_hours_end() {
    let left = HOUR_MS - wall_ms().rem_euclid(HOUR_MS);
    if left < 60_000 {
        tokio::time::sleep(Duration::from_millis(left.unsigned_abs() + 1_000)).await;
    }
}

#[tokio::test]
async fn a_pods_status_shows_its_sockets_and_its_hour_is_written() {
    clear_of_the_hours_end().await;
    let operator = ObjectId::new();
    let app = TestApp::spawn_with_settings(move |s| {
        s.stats.platform_admins = Some(operator.to_hex());
    })
    .await;
    let _tenant = app.seed_tenant("sockhour").await;
    let op = app
        .state
        .auth
        .generate_tokens(operator, "operator@sockhour.test", "sockhour_operator")
        .unwrap();
    let budget = &app.state.socket_budget;

    // A deployment that names nothing counts sockets and ends none.
    assert_eq!(budget.level(), Level::Shadow);

    // One identity takes three sockets against a number of two, the way an
    // upgrade takes them, and another role's identity takes one.
    let device = ObjectId::new();
    let before = budget.gauges(Role::Device);
    let held: Vec<_> = (0..3)
        .filter_map(|_| budget.admit(Role::Device, device, Policy::waiting_at_most(2)))
        .collect();
    assert_eq!(held.len(), 3, "a socket is never refused");
    let person = budget.admit(Role::Person, ObjectId::new(), Policy::COUNTED);
    assert!(person.is_some());

    let body: serde_json::Value = app
        .auth_get("/api/cluster/status", &op.access_token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sockets = &body["local"]["sockets"];
    assert_eq!(sockets["level"], "shadow", "{body}");
    for role in ["device", "person", "tunnel_client", "relay"] {
        assert!(sockets[role]["sockets"].is_u64(), "{role}: {sockets}");
    }
    let of = &sockets["device"];
    assert_eq!(of["sockets"], before.sockets as u64 + 3, "{of}");
    assert_eq!(of["identities"], before.identities as u64 + 1, "{of}");
    assert_eq!(of["most"], 3, "{of}");
    assert_eq!(of["would_end_total"], before.would_end_total + 1, "{of}");
    assert_eq!(of["ended_total"], 0, "{of}");
    assert!(
        !body.to_string().contains(&device.to_hex()),
        "counts, and no identity"
    );
    assert!(held.iter().all(|permit| !permit.is_ended()));

    // The hour so far, written the way a stopping pod writes its last one.
    assert!(rows(&app).await.is_empty(), "nothing before an hour ends");
    record_now(&app.state).await;
    let written = rows(&app).await;
    assert_eq!(written.len(), 1, "{written:?}");
    let row = &written[0];
    let id = row.get_str("_id").unwrap().to_string();
    let pod = &app.state.pod;
    assert!(
        id.starts_with(&format!("{}:{}:", pod.pod_id, pod.epoch)),
        "{id}"
    );
    assert_eq!(row.get_i32("v").unwrap(), RECORD_VERSION);
    assert_eq!(row.get_str("level").unwrap(), "shadow");
    let at = |key: &str| row.get_datetime(key).unwrap().timestamp_millis();
    assert_eq!(at("ts") % HOUR_MS, 0, "the start of a clock hour");
    assert!(at("ts") <= at("from") && at("from") <= at("to"), "{row}");
    assert!(at("from") - at("ts") < HOUR_MS, "{row}");
    let roles = row.get_document("roles").unwrap();
    let of = roles.get_document("device").unwrap();
    assert_eq!(of.get_i64("number").unwrap(), 2);
    assert_eq!(of.get_i64("most").unwrap(), 3);
    assert_eq!(of.get_i64("would_end").unwrap(), 1);
    assert_eq!(of.get_i64("would_end_then_worked").unwrap(), 0);
    assert_eq!(of.get_i64("ended").unwrap(), 0);
    assert!(of.get_i64("youngest_ms").is_ok(), "{of}");
    let peaks = of.get_document("peaks").unwrap();
    assert_eq!(peaks.get_i64("3-4").unwrap(), 1, "{peaks}");
    assert_eq!(
        roles.get_document("person").unwrap().get("number").unwrap(),
        &bson::Bson::Null,
        "a role that is counted only has no number"
    );
    assert!(!row.to_string().contains(&device.to_hex()));

    // A second write under the same name replaces the first: one hour of a
    // process is one document, however often it is written.
    app.state
        .stats
        .put_socket_hour(&id, doc! { "v": RECORD_VERSION, "level": "off" })
        .await
        .unwrap();
    let again = rows(&app).await;
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].get_str("level").unwrap(), "off");
    drop((held, person));
}

#[tokio::test]
async fn with_stats_off_an_hour_is_taken_and_not_written() {
    let app = TestApp::spawn_with_settings(|s| s.stats.enabled = false).await;
    let budget = &app.state.socket_budget;
    let held = budget.admit(Role::Device, ObjectId::new(), Policy::COUNTED);
    assert!(held.is_some(), "the count does not depend on stats");
    let began = budget.hour_began_ms();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    record_now(&app.state).await;
    assert!(rows(&app).await.is_empty());
    assert!(
        budget.hour_began_ms() > began,
        "the hour is taken all the same: the table keeps no identity for good"
    );
}

#[tokio::test]
async fn with_the_budget_off_no_socket_is_counted_and_nothing_is_written() {
    let app = TestApp::spawn_with_settings(|s| s.ws.socket_budget = "off".to_string()).await;
    let budget = &app.state.socket_budget;
    assert_eq!(budget.level(), Level::Off);
    assert!(
        budget
            .admit(Role::Device, ObjectId::new(), Policy::waiting_at_most(4))
            .is_none()
    );
    record_now(&app.state).await;
    assert!(rows(&app).await.is_empty());
}

/// P0's sockets count and never end one, so a deployment that names `act`
/// early still only counts. P1 lifts this for devices.
#[tokio::test]
async fn a_setting_of_act_runs_at_shadow_in_this_build() {
    let app = TestApp::spawn_with_settings(|s| s.ws.socket_budget = "act".to_string()).await;
    let budget = &app.state.socket_budget;
    assert_eq!(budget.level(), Level::Shadow);
    let who = ObjectId::new();
    let held: Vec<_> = (0..6)
        .filter_map(|_| budget.admit(Role::Device, who, Policy::waiting_at_most(4)))
        .collect();
    assert_eq!(held.len(), 6);
    assert!(held.iter().all(|permit| !permit.is_ended()));
}

// ---------------------------------------------------------------------------
// Through the real upgrades: each role's socket takes its permit where its
// credential has been checked, and gives it back when its task ends.
// ---------------------------------------------------------------------------

/// What `role` holds on the pod once `holds` says so, read for up to 10 s: a
/// socket's task ends a moment after its client has gone.
async fn eventually(budget: &SocketBudget, role: Role, holds: impl Fn(&Gauges) -> bool) -> Gauges {
    let mut now = budget.gauges(role);
    for _ in 0..400 {
        if holds(&now) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        now = budget.gauges(role);
    }
    now
}

#[tokio::test]
async fn a_devices_socket_waits_until_its_hello_and_leaves_the_table_with_its_task() {
    clear_of_the_hours_end().await;
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("sockdev").await;
    let (agent_id, agent_token) = enroll(&app, &seeded, "sockdev-machine").await;
    let budget = &app.state.socket_budget;

    // The upgrade has answered, so the permit is taken: one socket, waiting.
    let mut first = open_agent_socket(&app, &agent_token).await;
    let now = budget.gauges(Role::Device);
    assert_eq!(
        (now.sockets, now.identities, now.waiting),
        (1, 1, 1),
        "{now:?}"
    );

    // A second one of the same device, before any hello. Both wait, and
    // under the default number of four neither is ended or marked.
    let second = open_agent_socket(&app, &agent_token).await;
    let now = budget.gauges(Role::Device);
    assert_eq!(
        (now.sockets, now.identities, now.most_waiting),
        (2, 1, 2),
        "{now:?}"
    );
    assert_eq!(now.would_end_total, 0, "{now:?}");

    // Its hello registers: it carries work, and waits no longer.
    say_hello(&mut first).await;
    wait_agent_online(&app, &seeded, &agent_id).await;
    let now = eventually(budget, Role::Device, |g| g.waiting == 1).await;
    assert_eq!((now.sockets, now.waiting), (2, 1), "{now:?}");

    // Each socket leaves the table when its task ends.
    drop(second);
    drop(first);
    let now = eventually(budget, Role::Device, |g| g.sockets == 0).await;
    assert_eq!((now.sockets, now.identities), (0, 0), "{now:?}");

    // The hour remembers what the device held at most, and its number.
    let hour = budget.take_hour(wall_ms());
    assert_eq!(
        (
            hour.device.identities,
            hour.device.most,
            hour.device.most_waiting
        ),
        (1, 2, 2)
    );
    assert_eq!(hour.device.number, Some(4));
    assert_eq!(
        (hour.device.would_end, hour.device.ended),
        (0, 0),
        "at shadow, and under its number, nothing is marked or ended"
    );
}

#[tokio::test]
async fn a_persons_a_tunnel_clients_and_the_relays_sockets_are_counted_at_work() {
    clear_of_the_hours_end().await;
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("sockroles").await;
    let budget = &app.state.socket_budget;

    // Two tabs of one person.
    let person_url = format!("ws://{}/ws?token={}", app.addr, seeded.member.access_token);
    let (tab, _) = connect_async(&person_url).await.expect("a person's socket");
    let (tab_too, _) = connect_async(&person_url).await.expect("a second tab");
    let now = budget.gauges(Role::Person);
    assert_eq!(
        (now.sockets, now.identities, now.most, now.waiting),
        (2, 1, 2, 0),
        "{now:?}"
    );

    let (_client_id, client_token) =
        enroll_tunnel_client_with_token(&app, &seeded, "sockroles-cli", "sockroles cli").await;
    let client_url = format!(
        "ws://{}/ws?token={}&role=tunnel-client",
        app.addr,
        urlencode(&client_token)
    );
    let (client, _) = connect_async(&client_url)
        .await
        .expect("a tunnel client's socket");
    let now = budget.gauges(Role::TunnelClient);
    assert_eq!(
        (now.sockets, now.identities, now.waiting),
        (1, 1, 0),
        "{now:?}"
    );

    // The relay's, under the device's id and as a role of its own. This
    // device has joined no network, so its relay task may end at once: the
    // hour below is what says it was counted.
    let (_agent_id, agent_token) = enroll(&app, &seeded, "sockroles-machine").await;
    let relay_url = format!("ws://{}/derp?token={}", app.addr, urlencode(&agent_token));
    let (relay, _) = connect_async(&relay_url).await.expect("the relay's socket");
    assert_eq!(
        budget.gauges(Role::Device).sockets,
        0,
        "a device's relay socket is not one of its control sockets"
    );

    drop((tab, tab_too, client, relay));
    for role in [Role::Person, Role::TunnelClient, Role::Relay] {
        let now = eventually(budget, role, |g| g.sockets == 0).await;
        assert_eq!(now.sockets, 0, "{role:?}: {now:?}");
    }

    let hour = budget.take_hour(wall_ms());
    for (role, of, most) in [
        ("person", &hour.person, 2),
        ("tunnel_client", &hour.tunnel_client, 1),
        ("relay", &hour.relay, 1),
    ] {
        assert_eq!(
            (of.identities, of.most, of.most_waiting, of.number),
            (1, most, 0, None),
            "{role}"
        );
    }
    assert_eq!(hour.device.identities, 0);
}

/// The switch through a real socket: at `off` an upgrade takes no permit, and
/// the socket works as it does without the budget.
#[tokio::test]
async fn with_the_budget_off_a_real_socket_takes_no_permit() {
    let app = TestApp::spawn_with_settings(|s| s.ws.socket_budget = "off".to_string()).await;
    let seeded = app.seed_tenant("sockoff").await;
    let budget = &app.state.socket_budget;
    assert_eq!(budget.level(), Level::Off);

    let (agent_id, agent_token) = enroll(&app, &seeded, "sockoff-machine").await;
    let mut device = open_agent_socket(&app, &agent_token).await;
    say_hello(&mut device).await;
    wait_agent_online(&app, &seeded, &agent_id).await;
    let person_url = format!("ws://{}/ws?token={}", app.addr, seeded.member.access_token);
    let (_tab, _) = connect_async(&person_url).await.expect("a person's socket");

    for role in Role::ALL {
        assert_eq!(budget.gauges(role), Gauges::default(), "{role:?}");
    }
    let hour = budget.take_hour(wall_ms());
    assert_eq!(hour.device.identities + hour.person.identities, 0);
}
