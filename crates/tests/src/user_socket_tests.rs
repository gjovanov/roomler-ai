// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4657, #4600 — the user socket (`/ws` with no `role`) on a real server,
//! with its Ping period and its send deadline shortened (`rc.user_socket_*`):
//! a client that reads every frame, as a browser does, stays connected past
//! three receive deadlines while the server sends to it; a client that sends
//! nothing is ended within the receive deadline and leaves the pod's
//! connections, as a close leaves them.

use std::time::Duration;

use bson::oid::ObjectId;
use futures::StreamExt;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::Message;

use crate::fixtures::test_app::TestApp;

/// The Ping period the cells run.
const PING_EVERY: Duration = Duration::from_secs(1);
/// The receive deadline that period gives: three of it
/// (`USER_SOCKET_SILENT_PERIODS`).
const RX_DEADLINE: Duration = Duration::from_secs(3);
/// The send deadline the cells run.
const SEND_DEADLINE: Duration = Duration::from_secs(1);
/// What a cell allows on top of a bound.
const SLACK: Duration = Duration::from_secs(2);
/// How often the server sends to the client that reads.
const PACE: Duration = Duration::from_millis(250);
/// How often a cell reads the pod's connections.
const SAMPLE: Duration = Duration::from_millis(50);

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn spawn() -> TestApp {
    TestApp::spawn_with_settings(|s| {
        s.rc.user_socket_ping_every = Some(PING_EVERY);
        s.rc.user_socket_send_deadline = Some(SEND_DEADLINE);
    })
    .await
}

/// A user's socket, opened with their token, once the server's first frame,
/// `connected`, has come.
async fn connect(app: &TestApp, token: &str) -> Ws {
    let token = token
        .replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D");
    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{}/ws?token={token}", app.addr))
            .await
            .expect("the user's socket opens");
    let first = timeout(SLACK, ws.next())
        .await
        .expect("a first frame")
        .expect("the socket is open")
        .expect("a frame");
    let Message::Text(text) = &first else {
        panic!("the first frame is not text: {first:?}");
    };
    let first: serde_json::Value = serde_json::from_str(text).expect("JSON");
    assert_eq!(
        first["type"], "connected",
        "the socket's first frame: {first}"
    );
    ws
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

/// A client that reads every frame, as a browser does (its stack answers each
/// Ping as it reads it), and sends nothing of its own: past three receive
/// deadlines, while the server sends to it and pings it, it is still
/// connected, and it has had every message.
#[tokio::test]
async fn a_client_that_reads_every_frame_stays_connected_past_three_receive_deadlines() {
    let app = spawn().await;
    let tenant = app.seed_tenant("usersocket1").await;
    let user = ObjectId::parse_str(&tenant.member.id).unwrap();
    let mut ws = connect(&app, &tenant.member.access_token).await;
    assert!(app.state.ws_storage.is_connected(&user));

    let window = 3 * RX_DEADLINE + PING_EVERY;
    let started = Instant::now();
    let mut next_send = started;
    let (mut sent, mut got, mut pings) = (0u32, 0u32, 0u32);
    while started.elapsed() < window {
        if Instant::now() >= next_send {
            let msg = serde_json::json!({ "type": "test:tick", "n": sent });
            roomler_core::ws::dispatcher::send_to_user(&app.state.ws_storage, &user, &msg).await;
            sent += 1;
            next_send += PACE;
        }
        match timeout(SAMPLE, ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) if t.contains("test:tick") => got += 1,
            Ok(Some(Ok(Message::Ping(_)))) => pings += 1,
            Ok(Some(Ok(Message::Close(c)))) => {
                panic!("the server closed it {:?} in: {c:?}", started.elapsed())
            }
            Ok(Some(Ok(_))) | Err(_) => {}
            Ok(Some(Err(e))) => panic!("the socket failed {:?} in: {e}", started.elapsed()),
            Ok(None) => panic!("the socket ended {:?} in", started.elapsed()),
        }
    }
    // The last messages queued are on their way.
    let until = Instant::now() + SLACK;
    while got < sent && Instant::now() < until {
        if let Ok(Some(Ok(Message::Text(t)))) = timeout(SAMPLE, ws.next()).await
            && t.contains("test:tick")
        {
            got += 1;
        }
    }

    assert_eq!(got, sent, "the client has had every message");
    // A Ping each period, two allowed for the window's edges.
    let periods = (window.as_millis() / PING_EVERY.as_millis()) as u32;
    assert!(
        pings + 2 >= periods,
        "the server pinged it each period: {pings} Pings in {window:?}"
    );
    assert!(
        app.state.ws_storage.is_connected(&user),
        "the client is still connected"
    );
}

/// A client that sends nothing and reads nothing, so answers no Ping, while
/// the server sends it nothing but its Pings: the server ends it within the
/// receive deadline, and it leaves the pod's connections, as one that closed
/// leaves them.
#[tokio::test]
async fn a_silent_client_is_ended_within_the_receive_deadline_and_leaves_the_pods_connections() {
    let app = spawn().await;
    let tenant = app.seed_tenant("usersocket2").await;
    let user = ObjectId::parse_str(&tenant.member.id).unwrap();
    let storage = app.state.ws_storage.clone();
    let before = storage.connection_count();

    // One that closes leaves them.
    let mut closed = connect(&app, &tenant.member.access_token).await;
    assert_eq!(storage.connection_count(), before + 1);
    closed.close(None).await.expect("the close goes out");
    assert!(
        within(SLACK, || !storage.is_connected(&user)).await,
        "a socket that closed leaves the pod's connections"
    );
    assert_eq!(storage.connection_count(), before);

    // A silent one.
    let mut silent = connect(&app, &tenant.member.access_token).await;
    let opened = Instant::now();
    assert_eq!(storage.connection_count(), before + 1);
    tokio::time::sleep(PING_EVERY).await;
    assert!(storage.is_connected(&user), "connected a period in");

    assert!(
        within(RX_DEADLINE + SLACK, || !storage.is_connected(&user)).await,
        "the server ends it within the receive deadline"
    );
    assert!(
        opened.elapsed() >= RX_DEADLINE - PING_EVERY,
        "it ended {:?} in",
        opened.elapsed()
    );
    assert_eq!(storage.connection_count(), before);

    // The server has closed the socket: what the client reads now is the
    // server's Pings, then the socket's end.
    let ended = timeout(SLACK, async {
        while let Some(Ok(frame)) = silent.next().await {
            assert!(
                matches!(frame, Message::Ping(_)),
                "the server sent it nothing but its Pings: {frame:?}"
            );
        }
    })
    .await;
    assert!(ended.is_ok(), "the client's socket has ended");
}
