// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-162 — the socket table on a real server (P0), and the budget at `act`
//! for a device's sockets (P1).
//!
//! The table's own rules are unit-tested where it lives
//! (`crates/core/src/ws/budget.rs`), and the record's shape beside it
//! (`budget_record.rs`). These cells prove what only a server with a
//! database can: the pod's status shows what the table holds, an hour
//! reaches `stats_sockets` in the shape the reader reads, a second write of
//! one hour replaces the first, and the two switches do what they say. P1's
//! cell goes through the real upgrade and the real socket task: a device
//! over its number holds the number at most, and its newest socket registers.

use std::time::Duration;

use bson::{Document, doc, oid::ObjectId};
use futures::StreamExt;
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

/// P1 — a deployment that names `act` runs at `act`: an identity over its
/// number has its oldest waiting sockets told to end, one for each socket
/// over the number, and no socket is refused.
#[tokio::test]
async fn a_setting_of_act_runs_at_act() {
    let app = TestApp::spawn_with_settings(|s| s.ws.socket_budget = "act".to_string()).await;
    let budget = &app.state.socket_budget;
    assert_eq!(budget.level(), Level::Act);
    let who = ObjectId::new();
    let held: Vec<_> = (0..6)
        .filter_map(|_| budget.admit(Role::Device, who, Policy::waiting_at_most(4)))
        .collect();
    assert_eq!(held.len(), 6, "a socket is never refused");
    let told: Vec<bool> = held.iter().map(|permit| permit.is_ended()).collect();
    assert_eq!(told, [true, true, false, false, false, false]);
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

    // Its hello is read: it carries work, and its wait is over.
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

/// Nothing reaches `socket` for 200 ms: no frame, and no end of the stream.
async fn stays_open_and_quiet(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> bool {
    tokio::time::timeout(Duration::from_millis(200), socket.next())
        .await
        .is_err()
}

/// FR-162 AC3 — through the real upgrade and the real socket task, at `act`:
/// a device that opens one socket more than its number, and says no hello on
/// any of them, holds its number at most. The oldest is dropped with nothing
/// written to it, the newest is one that stays, and a hello on the newest
/// registers. Before P1 every one of them stays.
#[tokio::test]
async fn at_act_a_device_over_its_number_holds_the_number_and_its_newest_socket_registers() {
    clear_of_the_hours_end().await;
    let app = TestApp::spawn_with_settings(|s| s.ws.socket_budget = "act".to_string()).await;
    let seeded = app.seed_tenant("sockact").await;
    let (agent_id, agent_token) = enroll(&app, &seeded, "sockact-machine").await;
    let budget = &app.state.socket_budget;
    let number = app.state.settings.ws.device_waiting_at_most();
    assert_eq!(number, 4, "the default, which is also the floor");

    // As many as its number: each waits, and none is ended.
    let mut held = Vec::new();
    for _ in 0..number {
        held.push(open_agent_socket(&app, &agent_token).await);
    }
    let now = budget.gauges(Role::Device);
    assert_eq!(
        (now.sockets, now.waiting, now.ended_total),
        (number, number, 0),
        "{now:?}"
    );

    // One more. The oldest is dropped and the newest is let in. Nothing is
    // written to the oldest. A WebSocket client reads a stream that ends
    // with no close frame as an error, and a daemon answers an error by its
    // reconnect ladder. Only an error will do here: a close frame reads as
    // `Some(Ok(_))`, and that is what a daemon takes for a clean end and
    // answers with no wait.
    let mut newest = open_agent_socket(&app, &agent_token).await;
    let mut oldest = held.remove(0);
    let ended = tokio::time::timeout(Duration::from_secs(10), oldest.next())
        .await
        .expect("the oldest socket was not closed within 10 s: every socket stays");
    assert!(
        matches!(ended, Some(Err(_))),
        "the server wrote to the oldest socket: {ended:?}"
    );
    let now = eventually(budget, Role::Device, |g| g.sockets == number).await;
    assert_eq!(
        (now.sockets, now.waiting, now.ending),
        (number, number, 0),
        "the number at most, once the ended socket's task is gone: {now:?}"
    );
    assert_eq!(
        (now.ended_total, now.ended_then_worked_total),
        (1, 0),
        "{now:?}"
    );
    for socket in held.iter_mut().chain([&mut newest]) {
        assert!(
            stays_open_and_quiet(socket).await,
            "only the oldest is ended"
        );
    }

    // A hello on the newest registers: the device is online, the Hub holds
    // its connection, and that socket's wait is over. The row's status is
    // written before the registration, so the Hub is asked too.
    say_hello(&mut newest).await;
    wait_agent_online(&app, &seeded, &agent_id).await;
    let device = ObjectId::parse_str(&agent_id).unwrap();
    let mut registered = false;
    for _ in 0..100 {
        registered = app.state.fleet().rc_hub.is_agent_online(device);
        if registered {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        registered,
        "the newest socket's hello did not register in the Hub within 5 s"
    );
    let now = eventually(budget, Role::Device, |g| g.waiting == number - 1).await;
    assert_eq!(
        (now.sockets, now.waiting, now.ended_total),
        (number, number - 1, 1),
        "{now:?}"
    );

    // The hour says what the budget did, and against which number.
    drop((held, newest, oldest));
    let now = eventually(budget, Role::Device, |g| g.sockets == 0).await;
    assert_eq!(now.sockets, 0, "{now:?}");
    let hour = budget.take_hour(wall_ms());
    assert_eq!(
        (
            hour.device.ended,
            hour.device.ended_then_worked,
            hour.device.would_end
        ),
        (1, 0, 0)
    );
    assert_eq!(
        (hour.device.number, hour.device.most_waiting),
        (Some(4), 5),
        "five waited for the moment between the fifth's upgrade and the first's end"
    );
}

/// FR-162 P1 — the upgrade's wait on the database does not hold a socket the
/// budget ended, through the real upgrade. Each upgrade here pauses in front
/// of its write of the credential's expiry, for longer than the cell runs
/// (`rc.token_exp_stamp_pause`, which no deployment sets). A device opens one
/// socket more than its number: the oldest is dropped while its upgrade's
/// write is still out, and its place in the table is given back. With that
/// write awaited in the upgrade itself, the oldest stays for the whole pause.
#[tokio::test]
async fn at_act_the_upgrades_write_does_not_hold_a_socket_the_budget_ended() {
    const PAUSE: Duration = Duration::from_secs(60);
    let app = TestApp::spawn_with_settings(|s| {
        s.ws.socket_budget = "act".to_string();
        s.rc.token_exp_stamp_pause = Some(PAUSE);
    })
    .await;
    let seeded = app.seed_tenant("sockwait").await;
    let (_agent_id, agent_token) = enroll(&app, &seeded, "sockwait-machine").await;
    let budget = &app.state.socket_budget;
    let number = app.state.settings.ws.device_waiting_at_most();

    let started = std::time::Instant::now();
    let mut held = Vec::new();
    for _ in 0..number {
        held.push(open_agent_socket(&app, &agent_token).await);
    }
    let _newest = open_agent_socket(&app, &agent_token).await;
    let mut oldest = held.remove(0);
    let ended = tokio::time::timeout(Duration::from_secs(10), oldest.next())
        .await
        .expect("the oldest socket's upgrade held it for 10 s: it waits for its write");
    assert!(
        matches!(ended, Some(Err(_))),
        "the server wrote to the oldest socket: {ended:?}"
    );
    let now = eventually(budget, Role::Device, |g| g.sockets == number).await;
    assert_eq!(
        (now.sockets, now.ending, now.ended_total),
        (number, 0, 1),
        "the ended socket's place is given back while its write is out: {now:?}"
    );
    assert!(
        started.elapsed() < PAUSE,
        "all of it inside the pause: {:?}",
        started.elapsed()
    );
}
