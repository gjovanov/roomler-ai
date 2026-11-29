// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4675 — a device's control socket (`/ws?role=agent`) on a real server, with
//! the base of its send deadline shortened (`rc.agent_socket_send_deadline`):
//! a device that reads every frame stays connected past several send deadlines
//! while the server sends to it, and gets no Ping from the server; a device
//! that does not read while the server sends to it is ended within the
//! deadline of the write in progress, and the server marks it offline; and a
//! newer connection for the same device ends the old one within its bound
//! while a write to the old one is in progress. And on the default settings:
//! a device's Ping is answered by one Pong, with its payload.

use std::time::Duration;

use bson::oid::ObjectId;
use futures::{SinkExt, StreamExt};
use roomler_ai_remote_control::signaling::ServerMsg;
use roomler_core::ws::writer::WRITER_ENDS_WITHIN;
use serde_json::Value;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::Message;

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::agent_removal_tests::Ws;
use crate::fixtures::seed::SeededTenant;
use crate::fixtures::test_app::TestApp;
use crate::session_media_plan_tests::Logged;

/// The base of the send deadline the cells run.
const SEND_DEADLINE: Duration = Duration::from_secs(1);
/// What each write gets for its bytes on top of the base: the deployment's
/// 32 KiB/s (`AGENT_SOCKET_SEND_FLOOR`, `crates/modules/fleet/src/socket.rs`).
const FLOOR_BYTES_PER_SEC: u64 = 32 * 1024;
/// The size of each message the server sends to the device in these cells.
const FILLER_BYTES: usize = 16 * 1024;
/// How many of them [`fill`] sends: 64 MiB, past what the kernel's buffers on
/// both ends of a loopback connection hold.
const FILLERS: usize = 4096;
/// What a cell allows on top of a bound.
const SLACK: Duration = Duration::from_secs(2);
/// How often the server sends to the device that reads, and how often a
/// device sends its heartbeat.
const PACE: Duration = Duration::from_millis(250);
/// How often a cell reads the Hub or the log.
const SAMPLE: Duration = Duration::from_millis(50);
/// The agent socket's disconnect line (#3517).
const DISCONNECTED: &str = "remote-control agent WS disconnected";
/// How long a cell listens for the Pongs to its Ping.
const PONGS_WITHIN: Duration = Duration::from_secs(2);

async fn spawn(send_deadline: Duration) -> TestApp {
    TestApp::spawn_with_settings(|s| {
        s.rc.agent_socket_send_deadline = Some(send_deadline);
    })
    .await
}

/// Whether `ok` holds within `within`, read every [`SAMPLE`].
async fn within(within: Duration, ok: impl Fn() -> bool) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if ok() {
            return true;
        }
        tokio::time::sleep(SAMPLE).await;
    }
    ok()
}

/// A message of [`FILLER_BYTES`] and a few more, numbered.
fn filler(n: usize) -> ServerMsg {
    ServerMsg::Error {
        session_id: None,
        code: format!("filler-{n}"),
        message: "x".repeat(FILLER_BYTES),
        open_nonce: None,
    }
}

/// The deadline of one write of a [`filler`] message: `base`, and its bytes
/// at [`FLOOR_BYTES_PER_SEC`].
fn deadline_of_a_filler(base: Duration) -> Duration {
    let len = serde_json::to_string(&filler(FILLERS)).unwrap().len() as u64;
    base + Duration::from_millis(len * 1000 / FLOOR_BYTES_PER_SEC)
}

/// The device's heartbeat, as a healthy device sends one every 30 s.
fn heartbeat() -> Message {
    Message::Text(
        serde_json::json!({
            "t": "rc:agent.heartbeat",
            "rss_mb": 0,
            "cpu_pct": 0.0,
            "active_sessions": 0,
        })
        .to_string()
        .into(),
    )
}

/// Send [`FILLERS`] messages to the device through the Hub, letting the
/// socket's pump and writer run after each. A full channel answers as it does
/// for any sender, and the next message goes on.
async fn fill(app: &TestApp, agent: ObjectId) {
    let hub = app.state.fleet().rc_hub.clone();
    for n in 0..FILLERS {
        let _ = hub.send_to_agent(agent, filler(n));
        tokio::task::yield_now().await;
    }
}

/// The device's row, through the HTTP API.
async fn row(app: &TestApp, seeded: &SeededTenant, agent_id: &str) -> Value {
    app.auth_get(
        &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id),
        &seeded.admin.access_token,
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap()
}

/// The payloads of the Pongs `ws` hears within [`PONGS_WITHIN`], in order.
/// Every other frame is skipped.
pub(crate) async fn pongs_within(ws: &mut Ws) -> Vec<String> {
    let until = Instant::now() + PONGS_WITHIN;
    let mut pongs = Vec::new();
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match timeout(left, ws.next()).await {
            Err(_) => return pongs,
            Ok(Some(Ok(Message::Pong(data)))) => {
                pongs.push(String::from_utf8_lossy(&data).into_owned());
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(e))) => panic!("the socket failed: {e}"),
            Ok(None) => panic!("the socket ended"),
        }
    }
}

/// This thread's disconnect lines for `agent_id`, once there are `n` of them,
/// or once `wait` has passed; the caller asserts what it got.
async fn disconnect_lines(
    logged: &Logged,
    agent_id: &str,
    n: usize,
    wait: Duration,
) -> Vec<String> {
    let until = Instant::now() + wait;
    loop {
        let found: Vec<String> = logged
            .text()
            .lines()
            .filter(|l| l.contains(DISCONNECTED) && l.contains(agent_id))
            .map(str::to_owned)
            .collect();
        if found.len() >= n || Instant::now() >= until {
            return found;
        }
        tokio::time::sleep(SAMPLE).await;
    }
}

/// A device that reads every frame and sends its heartbeats: past several
/// send deadlines, while the server sends to it, it is still connected, it
/// has had every message, and the server has sent it no Ping.
#[tokio::test]
async fn a_device_that_reads_stays_connected_past_several_send_deadlines() {
    let app = spawn(SEND_DEADLINE).await;
    let seeded = app.seed_tenant("agentwriter1").await;
    let (agent_id, token) = enroll(&app, &seeded, "mach-4675-reads").await;
    let aid = ObjectId::parse_str(&agent_id).unwrap();
    let hub = app.state.fleet().rc_hub.clone();
    let mut ws = connect_agent(&app, &token).await;
    assert!(
        within(SLACK, || hub.is_agent_online(aid)).await,
        "the Hub holds the device"
    );

    let window = 4 * deadline_of_a_filler(SEND_DEADLINE);
    let started = Instant::now();
    let mut next_send = started;
    let (mut sent, mut got, mut pings) = (0usize, 0usize, 0usize);
    while started.elapsed() < window {
        if Instant::now() >= next_send {
            hub.send_to_agent(aid, filler(sent))
                .expect("the Hub's channel to the device takes the message");
            ws.send(heartbeat()).await.expect("the heartbeat goes out");
            sent += 1;
            next_send += PACE;
        }
        match timeout(SAMPLE, ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) if t.contains("filler-") => got += 1,
            Ok(Some(Ok(Message::Ping(_)))) => pings += 1,
            Ok(Some(Ok(Message::Close(c)))) => {
                panic!("the server closed it {:?} in: {c:?}", started.elapsed())
            }
            Ok(Some(Ok(_))) | Err(_) => {}
            Ok(Some(Err(e))) => panic!("the socket failed {:?} in: {e}", started.elapsed()),
            Ok(None) => panic!("the socket ended {:?} in", started.elapsed()),
        }
    }
    // The last messages sent are on their way.
    let until = Instant::now() + SLACK;
    while got < sent && Instant::now() < until {
        if let Ok(Some(Ok(Message::Text(t)))) = timeout(SAMPLE, ws.next()).await
            && t.contains("filler-")
        {
            got += 1;
        }
    }

    assert_eq!(got, sent, "the device has had every message");
    assert_eq!(pings, 0, "the server sends no Ping on this socket");
    assert!(hub.is_agent_online(aid), "the Hub still holds the device");
    let row = row(&app, &seeded, &agent_id).await;
    assert_eq!(row["status"], "online", "row: {row}");
    let _ = ws.close(None).await;
}

/// A device that reads nothing while the server sends to it, and sends its
/// heartbeats all along: the write in progress does not complete, and the
/// server ends the socket within that write's deadline, with
/// `cause=send_deadline` on its disconnect line. The Hub lets go of the device,
/// and its row reads offline.
#[tokio::test]
async fn a_device_that_does_not_read_is_ended_within_the_deadline_of_the_write_in_progress() {
    let logged = Logged::default();
    let _log = logged.install();
    let app = spawn(SEND_DEADLINE).await;
    let seeded = app.seed_tenant("agentwriter2").await;
    let (agent_id, token) = enroll(&app, &seeded, "mach-4675-not-reading").await;
    let aid = ObjectId::parse_str(&agent_id).unwrap();
    let hub = app.state.fleet().rc_hub.clone();
    let ws = connect_agent(&app, &token).await;
    assert!(
        within(SLACK, || hub.is_agent_online(aid)).await,
        "the Hub holds the device"
    );

    // From here on the device reads nothing, and its own frames go on.
    let (mut device_tx, device_rx) = ws.split();
    let heartbeats = tokio::spawn(async move {
        while device_tx.send(heartbeat()).await.is_ok() {
            tokio::time::sleep(PACE).await;
        }
    });

    fill(&app, aid).await;
    let filled = Instant::now();
    let bound = deadline_of_a_filler(SEND_DEADLINE) + SLACK;
    assert!(
        within(bound, || !hub.is_agent_online(aid)).await,
        "the server ends it within the deadline of the write in progress: {:?} after the last message",
        filled.elapsed()
    );

    let found = disconnect_lines(&logged, &agent_id, 1, SLACK).await;
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains(" cause=send_deadline"), "{found:#?}");

    let row = timeout(SLACK, async {
        loop {
            let row = row(&app, &seeded, &agent_id).await;
            if row["status"] != "online" {
                return row;
            }
            tokio::time::sleep(SAMPLE).await;
        }
    })
    .await
    .expect("the server marks the device offline");
    assert_eq!(row["is_online"], false, "row: {row}");
    assert_ne!(row["presence"], "online", "row: {row}");

    heartbeats.abort();
    drop(device_rx);
}

/// A newer connection for the same device, while a write to the old one is
/// in progress: the old one reads nothing, and its send deadline is far off.
/// The old one ends within its teardown's bound, as a replaced connection,
/// and its socket ends; the Hub holds the newer one.
#[tokio::test]
async fn a_newer_connection_ends_the_old_one_while_a_write_to_it_is_in_progress() {
    let logged = Logged::default();
    let _log = logged.install();
    // A send deadline no step of this cell reaches.
    let app = spawn(Duration::from_secs(3600)).await;
    let seeded = app.seed_tenant("agentwriter3").await;
    let (agent_id, token) = enroll(&app, &seeded, "mach-4675-replaced").await;
    let aid = ObjectId::parse_str(&agent_id).unwrap();
    let hub = app.state.fleet().rc_hub.clone();
    let mut old = connect_agent(&app, &token).await;
    assert!(
        within(SLACK, || hub.is_agent_online(aid)).await,
        "the Hub holds the old connection"
    );

    // The old connection reads nothing while the server sends to it.
    fill(&app, aid).await;
    assert!(hub.is_agent_online(aid), "the Hub still holds the old one");

    let mut new = connect_agent(&app, &token).await;
    let replaced = Instant::now();
    let bound = WRITER_ENDS_WITHIN + SLACK;
    let found = disconnect_lines(&logged, &agent_id, 1, bound).await;
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(
        found[0].contains(" cause=cancelled") && found[0].contains(" by=replaced"),
        "{found:#?}"
    );
    assert!(
        replaced.elapsed() <= bound,
        "the old one ended {:?} after the newer hello",
        replaced.elapsed()
    );

    // The old socket has ended: what it reads now is what the server wrote
    // before, then its end.
    let ended = timeout(SLACK, async { while let Some(Ok(_)) = old.next().await {} }).await;
    assert!(ended.is_ok(), "the old socket has ended");

    assert!(
        hub.is_agent_online(aid),
        "the Hub holds the newer connection"
    );
    let row = row(&app, &seeded, &agent_id).await;
    assert_eq!(row["status"], "online", "row: {row}");
    let _ = new.close(None).await;
}

/// A registered device sends a Ping with a payload of its own: within the
/// next 2 s it hears exactly one Pong, with that payload. The server runs its
/// default settings here.
#[tokio::test]
async fn a_devices_ping_is_answered_by_one_pong() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("agentwriter4").await;
    let (agent_id, token) = enroll(&app, &seeded, "mach-4675-ping").await;
    let aid = ObjectId::parse_str(&agent_id).unwrap();
    let hub = app.state.fleet().rc_hub.clone();
    let mut ws = connect_agent(&app, &token).await;
    assert!(
        within(SLACK, || hub.is_agent_online(aid)).await,
        "the Hub holds the device"
    );

    ws.send(Message::Ping(b"4675".to_vec().into()))
        .await
        .expect("the Ping goes out");
    let pongs = pongs_within(&mut ws).await;
    assert_eq!(
        pongs,
        ["4675"],
        "one Pong, with the Ping's payload: heard {} Pongs",
        pongs.len()
    );
    let _ = ws.close(None).await;
}
