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
//! P2's cells do the same for a person's pages: a page that dials again
//! takes its own seat, one page more than the ceiling is let in and the idle
//! seat open longest reads the line and the close code, a dial that names no
//! page is answered at the ceiling, and a seat with a call or a remote-control
//! session on it stays: a real `media:join` and a real `rc:session.request`
//! mark it until the call or the session ends.

use std::time::Duration;

use bson::{Document, doc, oid::ObjectId};
use futures::{SinkExt, StreamExt};
use roomler_core::ws::budget::{
    Gauges, Level, Marked, Policy, Role, SEAT_ENDED_CODE, SEAT_ENDED_REASON, SEAT_ENDED_TYPE,
    SocketBudget, wall_ms,
};
use roomler_core::ws::budget_record::{HOUR_MS, RECORD_VERSION, record_now};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

use crate::agent_presence_tests::{connect_agent, enroll, open_agent_socket, say_hello, urlencode};
use crate::fixtures::seed::SeededTenant;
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
    assert!(sockets["person_seats"]["seats"].is_u64(), "{sockets}");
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
    let seats = roles
        .get_document("person")
        .unwrap()
        .get_document("seats")
        .unwrap();
    assert_eq!(seats.get_str("level").unwrap(), "shadow", "{seats}");
    assert_eq!(seats.get_i64("most").unwrap(), 1, "{seats}");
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

// ─── FR-162 P2: a person's seats ─────────────────────────────────────

type PersonSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A page's id as a page makes one: 22 characters of the base64url alphabet.
fn page(n: usize) -> String {
    format!("page-{n:017}")
}

/// A person's dial, with the page it names when it names one.
fn person_url(app: &TestApp, token: &str, page: Option<&str>) -> String {
    let page = page.map(|id| format!("&page={id}")).unwrap_or_default();
    format!("ws://{}/ws?token={token}{page}", app.addr)
}

/// The next text frame on `socket` as JSON, within 10 s.
async fn next_text(socket: &mut PersonSocket) -> Option<serde_json::Value> {
    let read = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => return serde_json::from_str(text.as_str()).ok(),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return None,
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .ok()
        .flatten()
}

/// A person's socket, and the connection id its `connected` frame gives:
/// every accepted socket's first frame.
async fn open_page(app: &TestApp, token: &str, page: Option<&str>) -> (PersonSocket, String) {
    let (mut socket, _) = connect_async(person_url(app, token, page))
        .await
        .expect("a person's socket");
    let first = next_text(&mut socket).await.expect("a first frame");
    assert_eq!(first["type"], "connected", "{first}");
    let id = first["connection_id"]
        .as_str()
        .expect("its connection id")
        .to_string();
    (socket, id)
}

/// Nothing tells the page on `socket` of its seat's end for 200 ms: no line,
/// no close frame and no end of the stream. Its other frames are its own.
async fn is_not_told(socket: &mut PersonSocket) -> bool {
    let told = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) if text.as_str().contains(SEAT_ENDED_TYPE) => return,
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_millis(200), told)
        .await
        .is_err()
}

/// The page on `socket` is told that its seat ended: the line, and then the
/// close frame with the code of its own, within 10 s. `Err` says what it
/// read otherwise. With `first`, the line has to be the very next text frame.
async fn told(socket: &mut PersonSocket, first: bool) -> Result<(), String> {
    let read = async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Text(text))) => {
                    let line: serde_json::Value =
                        serde_json::from_str(text.as_str()).map_err(|e| e.to_string())?;
                    if line["type"] == SEAT_ENDED_TYPE {
                        break;
                    }
                    if first {
                        return Err(format!("a frame ahead of the line: {line}"));
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => return Err(format!("no line: {other:?}")),
            }
        }
        match socket.next().await {
            Some(Ok(Message::Close(Some(frame)))) => {
                if u16::from(frame.code) == SEAT_ENDED_CODE
                    && frame.reason.as_str() == SEAT_ENDED_REASON
                {
                    Ok(())
                } else {
                    Err(format!("another close frame: {frame:?}"))
                }
            }
            other => Err(format!("no close frame after the line: {other:?}")),
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .unwrap_or_else(|_| Err("nothing within 10 s: its seat stays".to_string()))
}

/// A server at `act` with a person's number given, and the person it seeds.
/// `ceiling` is what the server reads the number as.
async fn person_at_act(slug: &str) -> (TestApp, String, ObjectId, usize) {
    let (app, seeded, person, ceiling) = seeded_person_at_act(slug).await;
    (app, seeded.member.access_token, person, ceiling)
}

/// [`person_at_act`], with the tenant it seeds: its member is the person.
async fn seeded_person_at_act(slug: &str) -> (TestApp, SeededTenant, ObjectId, usize) {
    let app = TestApp::spawn_with_settings(|s| {
        s.ws.socket_budget = "act".to_string();
        s.ws.socket_budget_person = Some(1);
    })
    .await;
    let seeded = app.seed_tenant(slug).await;
    let ceiling = app
        .state
        .settings
        .ws
        .person_seats_at_most()
        .expect("a number is given");
    assert_eq!(ceiling, 8, "a number under the floor is read as the floor");
    let person = ObjectId::parse_str(&seeded.member.id).unwrap();
    (app, seeded, person, ceiling)
}

/// `ceiling` pages of one person, each with its connection id.
async fn pages_at_the_ceiling(
    app: &TestApp,
    token: &str,
    ceiling: usize,
) -> Vec<(PersonSocket, String)> {
    let mut pages = Vec::new();
    for n in 1..=ceiling {
        pages.push(open_page(app, token, Some(&page(n))).await);
    }
    pages
}

/// FR-162 P2 — through the real upgrade: a person's sockets are counted by
/// their pages' seats. A page that dials again takes its own seat, and the
/// socket it replaced shares it. A dial that names no page, or sends
/// something that is no id, is a seat of its own and is let in. And a
/// connection is named in the table by the id its `connected` frame gives,
/// so the module that owns a call can mark it.
#[tokio::test]
async fn a_persons_sockets_are_counted_by_their_pages_seats() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("sockseats").await;
    let budget = &app.state.socket_budget;
    let token = &seeded.member.access_token;
    let person = ObjectId::parse_str(&seeded.member.id).unwrap();

    let (a, a_id) = open_page(&app, token, Some(&page(1))).await;
    let (a_again, again_id) = open_page(&app, token, Some(&page(1))).await;
    let (b, _) = open_page(&app, token, Some(&page(2))).await;
    let (unnamed, _) = open_page(&app, token, None).await;
    let (odd, _) = open_page(&app, token, Some("no.id")).await;

    let now = budget.gauges(Role::Person);
    assert_eq!((now.sockets, now.identities), (5, 1), "{now:?}");
    let seats = budget.seat_gauges();
    assert_eq!(
        (seats.seats, seats.most_seats, seats.replaced, seats.unnamed),
        (4, 4, 1, 2),
        "two pages, and two sockets that name none: {seats:?}"
    );
    assert_eq!(seats.unnamed_total, 2, "{seats:?}");

    // Each connection goes by its own id, the replaced one included.
    assert_ne!(a_id, again_id);
    for id in [&a_id, &again_id] {
        assert!(
            matches!(budget.mark(person, id), Marked::Carries(_)),
            "the table holds no connection {id}"
        );
    }
    assert!(matches!(
        budget.mark(person, "another-connection"),
        Marked::Unknown
    ));
    assert!(matches!(
        budget.mark(ObjectId::new(), &a_id),
        Marked::Unknown
    ));

    // The page's newest socket goes: its seat stays with the one it replaced.
    drop(a_again);
    let _ = eventually(budget, Role::Person, |g| g.sockets == 4).await;
    assert_eq!(budget.seat_gauges().seats, 4);
    drop((a, b, unnamed, odd));
    let now = eventually(budget, Role::Person, |g| g.sockets == 0).await;
    assert_eq!(now.sockets, 0, "{now:?}");
    assert_eq!(budget.seat_gauges().seats, 0);
}

/// FR-162 P2 — with no number given for a person, as a deployment runs by
/// default, a person's seats are counted at `act` and none is ended. Pages
/// past any ceiling, a page's own next socket whose older one has had its
/// time, a dial that names no page: each is let in, each stays, and each is
/// counted.
#[tokio::test]
async fn with_no_number_a_persons_seats_are_counted_at_act_and_none_ends() {
    let app = TestApp::spawn_with_settings(|s| {
        s.ws.socket_budget = "act".to_string();
        s.ws.socket_budget_person = None;
    })
    .await;
    let seeded = app.seed_tenant("sockcount").await;
    let token = seeded.member.access_token.clone();
    assert_eq!(app.state.settings.ws.person_seats_at_most(), None);
    let budget = &app.state.socket_budget;
    assert_eq!(budget.level(), Level::Act);
    budget.set_replaced_for(Duration::from_millis(300));

    let opened = 9;
    let mut pages = pages_at_the_ceiling(&app, &token, opened).await;
    let (mut again, _) = open_page(&app, &token, Some(&page(2))).await;
    let (mut unnamed, _) = open_page(&app, &token, None).await;
    // Past a replaced socket's time.
    tokio::time::sleep(Duration::from_millis(600)).await;
    for (socket, _) in pages.iter_mut() {
        assert!(is_not_told(socket).await, "a page was told");
    }
    for socket in [&mut again, &mut unnamed] {
        assert!(is_not_told(socket).await, "a newer socket was told");
    }

    let now = budget.gauges(Role::Person);
    assert_eq!(
        (
            now.sockets,
            now.would_end_total,
            now.ended_total,
            now.ending
        ),
        (opened + 2, 0, 0, 0),
        "{now:?}"
    );
    let seats = budget.seat_gauges();
    assert_eq!(
        (seats.seats, seats.replaced, seats.replaced_late_total),
        (opened + 1, 1, 1),
        "{seats:?}"
    );
    assert_eq!(
        (seats.answered_total, seats.newest_told_total),
        (0, 0),
        "{seats:?}"
    );
}

/// FR-162 AC6 — at `act`, through the real upgrade and the real socket task:
/// one page more than the ceiling is let in, and the seat open longest that
/// carries no call and no session reads the line and the close frame with
/// the code of its own. A seat that carries one is passed over.
#[tokio::test]
async fn at_act_one_page_more_than_the_ceiling_is_let_in_and_the_idle_seat_open_longest_is_told() {
    let (app, token, person, ceiling) = person_at_act("sockceil").await;
    let budget = &app.state.socket_budget;

    let mut pages = pages_at_the_ceiling(&app, &token, ceiling).await;
    let now = budget.gauges(Role::Person);
    assert_eq!((now.sockets, now.ended_total), (ceiling, 0), "{now:?}");

    // One more: it is connected, and the first page is the one told.
    let (mut ninth, _) = open_page(&app, &token, Some(&page(ceiling + 1))).await;
    let (mut first, _) = pages.remove(0);
    told(&mut first, false)
        .await
        .expect("the page open longest");
    for (socket, _) in pages.iter_mut() {
        assert!(is_not_told(socket).await, "only the seat open longest ends");
    }
    assert!(is_not_told(&mut ninth).await, "the newest page is let in");
    let now = eventually(budget, Role::Person, |g| g.sockets == ceiling).await;
    assert_eq!(
        (now.sockets, now.ended_total, now.ending),
        (ceiling, 1, 0),
        "the ceiling at most, once the told socket's task is gone: {now:?}"
    );
    assert_eq!(budget.seat_gauges().seats, ceiling);

    // The page open longest now carries a call: the next one is told.
    let call = budget.mark(person, &pages[0].1);
    assert!(matches!(call, Marked::Carries(_)), "{call:?}");
    let (mut tenth, _) = open_page(&app, &token, Some(&page(ceiling + 2))).await;
    let (mut busy, _) = pages.remove(0);
    let (mut idle, _) = pages.remove(0);
    told(&mut idle, false)
        .await
        .expect("the idle page open longest");
    assert!(is_not_told(&mut busy).await, "a seat that carries a call");
    assert!(is_not_told(&mut tenth).await);
    let now = eventually(budget, Role::Person, |g| g.sockets == ceiling).await;
    assert_eq!((now.ended_total, now.ended_then_worked_total), (2, 0));
    drop(call);
}

/// FR-162 AC6 — at the ceiling a page's own next socket is let in, and no
/// page ends for it. The socket it replaced stays, and is dropped with
/// nothing written once its time is up.
#[tokio::test]
async fn at_act_a_page_at_the_ceiling_dials_again_and_no_other_page_ends() {
    let (app, token, _person, ceiling) = person_at_act("sockagain").await;
    let budget = &app.state.socket_budget;
    budget.set_replaced_for(Duration::from_secs(3));

    let mut pages = pages_at_the_ceiling(&app, &token, ceiling).await;
    let (mut again, _) = open_page(&app, &token, Some(&page(3))).await;
    let (mut replaced, _) = pages.remove(2);
    let seats = budget.seat_gauges();
    assert_eq!((seats.seats, seats.replaced), (ceiling, 1), "{seats:?}");
    assert!(
        is_not_told(&mut replaced).await,
        "the socket it replaced stays for its time"
    );
    for (socket, _) in pages.iter_mut() {
        assert!(
            is_not_told(socket).await,
            "a page ended for a page's own dial"
        );
    }
    assert!(is_not_told(&mut again).await);

    // Its time up, the replaced socket's stream ends with no frame written.
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match replaced.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                other => return other,
            }
        }
    })
    .await
    .expect("the replaced socket was not dropped within 10 s");
    assert!(
        matches!(ended, Some(Err(_))),
        "the server wrote to the replaced socket: {ended:?}"
    );
    let now = eventually(budget, Role::Person, |g| g.sockets == ceiling).await;
    assert_eq!((now.sockets, now.ended_total), (ceiling, 0), "{now:?}");
    let seats = budget.seat_gauges();
    assert_eq!(
        (seats.seats, seats.replaced, seats.replaced_late_total),
        (ceiling, 0, 1),
        "{seats:?}"
    );
    for (socket, _) in pages.iter_mut() {
        assert!(is_not_told(socket).await);
    }
}

/// FR-162 AC6 — a dial that names no page, with its person at the ceiling,
/// is answered with no upgrade, and no seat ends for it. With a seat free it
/// is let in.
#[tokio::test]
async fn at_act_a_dial_that_names_no_page_is_answered_at_the_ceiling() {
    let (app, token, _person, ceiling) = person_at_act("sockunnamed").await;
    let budget = &app.state.socket_budget;

    let mut pages = pages_at_the_ceiling(&app, &token, ceiling).await;
    let answered = connect_async(person_url(&app, &token, None)).await;
    match answered {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status().as_u16(), 429)
        }
        other => panic!("the dial was not answered ahead of its upgrade: {other:?}"),
    }
    for (socket, _) in pages.iter_mut() {
        assert!(is_not_told(socket).await, "a seat ended for it");
    }
    let now = budget.gauges(Role::Person);
    assert_eq!((now.sockets, now.ended_total), (ceiling, 0), "{now:?}");
    assert_eq!(budget.seat_gauges().answered_total, 1);

    // A seat free: the same dial is let in, as a seat of its own.
    drop(pages.pop());
    let _ = eventually(budget, Role::Person, |g| g.sockets == ceiling - 1).await;
    let (_unnamed, _) = open_page(&app, &token, None).await;
    let seats = budget.seat_gauges();
    assert_eq!((seats.seats, seats.unnamed), (ceiling, 1), "{seats:?}");
}

/// FR-162 AC6 — when every seat carries a call or a session, the newest
/// page is the one told, as its socket's first frames, and nothing live is
/// cut. No `connected` frame goes ahead of the line, so its dial sets
/// nothing off on the page.
#[tokio::test]
async fn at_act_with_every_seat_carrying_a_call_the_newest_page_is_told() {
    let (app, token, person, ceiling) = person_at_act("sockbusy").await;
    let budget = &app.state.socket_budget;

    let mut pages = pages_at_the_ceiling(&app, &token, ceiling).await;
    let calls: Vec<Marked> = pages
        .iter()
        .map(|(_, id)| budget.mark(person, id))
        .collect();
    assert!(calls.iter().all(|call| matches!(call, Marked::Carries(_))));

    let (mut newest, _) = connect_async(person_url(&app, &token, Some(&page(ceiling + 1))))
        .await
        .expect("the newest page's upgrade completes");
    told(&mut newest, true).await.expect("the newest page");
    for (socket, _) in pages.iter_mut() {
        assert!(is_not_told(socket).await, "a seat with a call was ended");
    }
    let now = eventually(budget, Role::Person, |g| g.sockets == ceiling).await;
    assert_eq!((now.sockets, now.ended_total), (ceiling, 0), "{now:?}");
    let seats = budget.seat_gauges();
    assert_eq!(
        (seats.seats, seats.newest_told_total),
        (ceiling, 1),
        "{seats:?}"
    );
    drop(calls);
}

/// A frame sent on a person's socket.
async fn send_frame(socket: &mut PersonSocket, frame: serde_json::Value) {
    socket
        .send(Message::Text(frame.to_string().into()))
        .await
        .expect("the frame is sent");
}

/// The first text frame on `socket` that `is` picks, each within 10 s.
async fn frame_where(
    socket: &mut PersonSocket,
    is: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    loop {
        let frame = next_text(socket).await.expect("a frame within 10 s");
        if is(&frame) {
            return frame;
        }
    }
}

/// FR-162 AC6 — a real call: at `act`, a person at the ceiling whose page
/// open longest is in a call (`media:join`) opens one page more, and the
/// seat told is the idle one open longest after it. Its `media:leave` makes
/// the seat idle again, and one page more then tells it.
#[tokio::test]
async fn at_act_the_seat_in_a_call_is_never_the_one_told() {
    let (app, seeded, _person, ceiling) = seeded_person_at_act("sockcall").await;
    let budget = &app.state.socket_budget;
    let (tid, room) = (seeded.tenant_id.clone(), seeded.rooms[0].id.clone());
    let token = seeded.member.access_token.clone();
    let mut pages = pages_at_the_ceiling(&app, &token, ceiling).await;

    let call = |action: &str| format!("/api/tenant/{tid}/room/{room}/call/{action}");
    let started = app
        .auth_post(&call("start"), &seeded.admin.access_token)
        .send()
        .await
        .unwrap();
    assert_eq!(started.status().as_u16(), 200);
    let joined = app
        .auth_post(&call("join"), &token)
        .json(&serde_json::json!({ "connection_id": pages[0].1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(joined.status().as_u16(), 200);
    let join = serde_json::json!({ "type": "media:join", "data": { "room_id": room } });
    send_frame(&mut pages[0].0, join).await;
    frame_where(&mut pages[0].0, |f| f["type"] == "media:transport_created").await;

    let (mut newest, _) = open_page(&app, &token, Some(&page(ceiling + 1))).await;
    let (mut in_call, _) = pages.remove(0);
    let (mut idle, _) = pages.remove(0);
    told(&mut idle, false)
        .await
        .expect("the idle seat open longest after the call's");
    assert!(is_not_told(&mut in_call).await, "the seat in the call");
    assert!(is_not_told(&mut newest).await, "the newest page is let in");
    let now = eventually(budget, Role::Person, |g| g.sockets == ceiling).await;
    assert_eq!((now.ended_total, now.ended_then_worked_total), (1, 0));

    let leave = serde_json::json!({ "type": "media:leave", "data": { "room_id": room } });
    send_frame(&mut in_call, leave).await;
    // The pong comes after all that the leave caused on this socket.
    send_frame(
        &mut in_call,
        serde_json::json!({ "type": "ping", "data": null }),
    )
    .await;
    frame_where(&mut in_call, |f| f["type"] == "pong").await;
    let (_after, _) = open_page(&app, &token, Some(&page(ceiling + 2))).await;
    told(&mut in_call, false)
        .await
        .expect("idle again, the seat open longest");
}

/// FR-162 P2 — a page in a call dials again with its own name, and its older
/// socket stays open: the call is on that socket until the page takes it
/// over, so at `act` it is not dropped when its time is up. After that time
/// the older socket still answers, and the call is still on it.
#[tokio::test]
async fn at_act_a_replaced_socket_in_a_call_stays_past_its_time() {
    let (app, seeded, _person, _ceiling) = seeded_person_at_act("sockreplcall").await;
    let budget = &app.state.socket_budget;
    budget.set_replaced_for(Duration::from_millis(300));
    let (tid, room) = (seeded.tenant_id.clone(), seeded.rooms[0].id.clone());
    let token = seeded.member.access_token.clone();
    let (mut older, older_id) = open_page(&app, &token, Some(&page(1))).await;

    let call = |action: &str| format!("/api/tenant/{tid}/room/{room}/call/{action}");
    let started = app
        .auth_post(&call("start"), &seeded.admin.access_token)
        .send()
        .await
        .unwrap();
    assert_eq!(started.status().as_u16(), 200);
    let joined = app
        .auth_post(&call("join"), &token)
        .json(&serde_json::json!({ "connection_id": older_id }))
        .send()
        .await
        .unwrap();
    assert_eq!(joined.status().as_u16(), 200);
    let join = serde_json::json!({ "type": "media:join", "data": { "room_id": room } });
    send_frame(&mut older, join).await;
    frame_where(&mut older, |f| f["type"] == "media:transport_created").await;

    let (mut newer, _) = open_page(&app, &token, Some(&page(1))).await;
    assert_eq!(
        budget.seat_gauges().replaced,
        1,
        "the older socket is replaced"
    );
    // Three times past the replaced socket's time.
    tokio::time::sleep(Duration::from_millis(900)).await;
    send_frame(
        &mut older,
        serde_json::json!({ "type": "ping", "data": null }),
    )
    .await;
    frame_where(&mut older, |f| f["type"] == "pong").await;
    assert!(is_not_told(&mut newer).await);
    assert_eq!(
        crate::cluster_tests::conf(&app)
            .room_manager
            .get_connection_room(&older_id),
        Some(ObjectId::parse_str(&room).unwrap()),
        "the call is still on the older socket"
    );
    let now = budget.gauges(Role::Person);
    assert_eq!((now.sockets, now.ended_total), (2, 0), "{now:?}");
    let seats = budget.seat_gauges();
    assert_eq!(
        (seats.seats, seats.replaced, seats.replaced_late_total),
        (1, 1, 0),
        "{seats:?}"
    );
}

/// FR-162 AC6 — a real remote-control session: at `act`, a person at the
/// ceiling whose page open longest has a session (`rc:session.request`)
/// opens one page more, and the seat told is the idle one open longest
/// after it. The session's end makes the seat idle again, and one page more
/// then tells it.
#[tokio::test]
async fn at_act_the_seat_with_a_remote_control_session_is_never_the_one_told() {
    let (app, seeded, _member, ceiling) = seeded_person_at_act("sockrc").await;
    let budget = &app.state.socket_budget;
    let token = seeded.admin.access_token.clone();
    let (agent_id, agent_token) = enroll(&app, &seeded, "sockrc-machine").await;
    let _device = connect_agent(&app, &agent_token).await;
    wait_agent_online(&app, &seeded, &agent_id).await;
    let mut pages = pages_at_the_ceiling(&app, &token, ceiling).await;

    let request = serde_json::json!({
        "t": "rc:session.request",
        "agent_id": agent_id,
        "permissions": "VIEW | INPUT",
    });
    send_frame(&mut pages[0].0, request).await;
    let answer = frame_where(&mut pages[0].0, |f| {
        f["t"] == "rc:session.created" || f["t"] == "rc:error"
    })
    .await;
    assert_eq!(answer["t"], "rc:session.created", "{answer}");
    let session = answer["session_id"].as_str().unwrap().to_string();

    let (mut newest, _) = open_page(&app, &token, Some(&page(ceiling + 1))).await;
    let (mut viewing, _) = pages.remove(0);
    let (mut idle, _) = pages.remove(0);
    told(&mut idle, false)
        .await
        .expect("the idle seat open longest after the session's");
    assert!(is_not_told(&mut viewing).await, "the seat with the session");
    assert!(is_not_told(&mut newest).await, "the newest page is let in");
    let now = eventually(budget, Role::Person, |g| g.sockets == ceiling).await;
    assert_eq!((now.ended_total, now.ended_then_worked_total), (1, 0));

    let ended = app
        .auth_post(
            &format!(
                "/api/tenant/{}/session/{session}/terminate",
                seeded.tenant_id
            ),
            &token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(ended.status().as_u16(), 200);
    let (_after, _) = open_page(&app, &token, Some(&page(ceiling + 2))).await;
    told(&mut viewing, false)
        .await
        .expect("idle again, the seat open longest");
}
