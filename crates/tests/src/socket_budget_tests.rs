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

use bson::{Document, doc, oid::ObjectId};
use roomler_core::ws::budget::{Level, Policy, Role};
use roomler_core::ws::budget_record::{HOUR_MS, RECORD_VERSION, record_now};

use crate::fixtures::test_app::TestApp;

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

#[tokio::test]
async fn a_pods_status_shows_its_sockets_and_its_hour_is_written() {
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
