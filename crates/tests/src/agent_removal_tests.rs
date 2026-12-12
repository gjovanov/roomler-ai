// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #2267 — a removal tells a CONNECTED device at once, and #4670 — it ends
//! the device's control socket within `REMOVED_CLOSE_WITHIN` (5 s) of the
//! kick, on the pod that holds it.
//!
//! The kick queues `rc:goodbye AgentDeleted` on the socket, and the daemon
//! stops as it would at its next connection. Told or not, the server then
//! ends the socket within the bound, and the goodbye reaches the socket
//! before its end. Two removals do not tell the device: the kill switch
//! (`rc.removal_goodbye = false`), and an ephemeral device that unenrolls
//! itself (it is already leaving).

use std::time::Duration;

use bson::oid::ObjectId;
use futures::{SinkExt, StreamExt};
use roomler_ai_mod_fleet::hub::REMOVED_CLOSE_WITHIN;
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::test_app::TestApp;

/// On top of the removal's bound: the teardown's own time on a loaded runner.
const TEARDOWN_SLACK: Duration = Duration::from_secs(3);

pub(crate) type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// What the socket did within `within`.
#[derive(Debug)]
pub(crate) enum Heard {
    /// An `rc:goodbye` frame.
    Goodbye(Value),
    /// Our ping's pong: the server's read loop is still running.
    Pong,
    /// Nothing: the socket stayed open and silent.
    Nothing,
    /// The socket closed (or failed) without a goodbye.
    Closed,
}

/// Read until a goodbye, a pong, a close, or `within` passes. Other frames
/// (the hello's replies) are skipped.
pub(crate) async fn listen(ws: &mut Ws, within: Duration) -> Heard {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return Heard::Nothing;
        }
        match tokio::time::timeout(left, ws.next()).await {
            Err(_) => return Heard::Nothing,
            Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => return Heard::Closed,
            Ok(Some(Ok(Message::Pong(_)))) => return Heard::Pong,
            Ok(Some(Ok(Message::Text(t)))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&t)
                    && v["t"] == "rc:goodbye"
                {
                    return Heard::Goodbye(v);
                }
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

/// The socket is still served: a ping is answered.
pub(crate) async fn still_served(ws: &mut Ws) -> bool {
    if ws
        .send(Message::Ping(b"2267".to_vec().into()))
        .await
        .is_err()
    {
        return false;
    }
    matches!(listen(ws, Duration::from_secs(3)).await, Heard::Pong)
}

pub(crate) async fn wait_registered(app: &TestApp, agent_id: &str) -> ObjectId {
    let aid = ObjectId::parse_str(agent_id).unwrap();
    for _ in 0..100 {
        if app.state.fleet().rc_hub.is_agent_online(aid) {
            return aid;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the agent never registered on its pod");
}

fn assert_told(heard: Heard) {
    match heard {
        Heard::Goodbye(v) => assert_eq!(
            v["reason"], "agent_deleted",
            "the goodbye a daemon stops on (exit 7): {v}"
        ),
        other => panic!(
            "a removed, connected device must be told at once with rc:goodbye \
             AgentDeleted; heard {other:?}"
        ),
    }
}

/// The server ends the removed device's socket within the removal's bound,
/// and nothing else reaches the socket first: for a device that was told,
/// the goodbye was the frame before the end.
async fn assert_ends_within_the_bound(ws: &mut Ws, place: &str) {
    match listen(ws, REMOVED_CLOSE_WITHIN + TEARDOWN_SLACK).await {
        Heard::Closed => {}
        other => panic!(
            "{place}: a removal ends the device's control socket within {:?} of the \
             kick; heard {other:?}",
            REMOVED_CLOSE_WITHIN
        ),
    }
}

/// The admin's `DELETE …/agent/{id}` tells the device on its socket, and
/// the socket ends within the bound.
#[tokio::test]
async fn a_removed_connected_device_is_told_and_its_socket_ends_within_the_bound() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rmgb1").await;
    let (agent_id, agent_token) = enroll(&app, &seeded, "mach-rmgb1").await;
    let mut ws = connect_agent(&app, &agent_token).await;
    let aid = wait_registered(&app, &agent_id).await;

    let resp = app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the removal itself");

    assert_told(listen(&mut ws, Duration::from_secs(5)).await);
    assert!(
        !app.state.fleet().rc_hub.is_agent_online(aid),
        "nothing addresses a removed device"
    );
    assert_ends_within_the_bound(&mut ws, "after the goodbye").await;
}

/// The kill switch: the device is not told, and its socket ends within the
/// bound all the same.
#[tokio::test]
async fn the_kill_switch_tells_nothing_and_the_socket_ends_within_the_bound() {
    let app = TestApp::spawn_with_settings(|s| s.rc.removal_goodbye = false).await;
    let seeded = app.seed_tenant("rmgb2").await;
    let (agent_id, agent_token) = enroll(&app, &seeded, "mach-rmgb2").await;
    let mut ws = connect_agent(&app, &agent_token).await;
    let aid = wait_registered(&app, &agent_id).await;

    let resp = app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    assert!(
        !app.state.fleet().rc_hub.is_agent_online(aid),
        "the kick takes it out of the hub"
    );
    // No goodbye: the end is the first thing the socket hears.
    assert_ends_within_the_bound(&mut ws, "rc.removal_goodbye = false").await;
}

/// The removal runs on whichever pod the admin's request lands on; the pod
/// holding the socket applies the kick from the control channel, goodbye
/// included, and ends the socket within the bound.
#[tokio::test]
async fn a_removal_on_another_pod_tells_the_device_and_ends_its_socket_within_the_bound() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    if app1.state.redis_pubsub.is_none() {
        eprintln!("skipping: no Redis available");
        return;
    }
    let seeded = app1.seed_tenant("rmgb3").await;
    let (agent_id, agent_token) = enroll(&app1, &seeded, "mach-rmgb3").await;
    let mut ws = connect_agent(&app1, &agent_token).await;
    let aid = wait_registered(&app1, &agent_id).await;
    assert!(
        !app2.state.fleet().rc_hub.is_agent_online(aid),
        "the socket is on pod 1 only"
    );

    let resp = app2
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "removed through pod 2");

    assert_told(listen(&mut ws, Duration::from_secs(5)).await);
    assert!(!app1.state.fleet().rc_hub.is_agent_online(aid));
    assert_ends_within_the_bound(&mut ws, "on the pod that holds the socket").await;
}

/// An archive revokes every device of the org; a connected one is told,
/// and its socket ends within the bound, as at a removal.
#[tokio::test]
async fn an_archived_orgs_connected_device_is_told_and_its_socket_ends_within_the_bound() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rmgb4").await;
    let (agent_id, agent_token) = enroll(&app, &seeded, "mach-rmgb4").await;
    let mut ws = connect_agent(&app, &agent_token).await;
    let aid = wait_registered(&app, &agent_id).await;

    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/archive", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the archive itself");

    assert_told(listen(&mut ws, Duration::from_secs(5)).await);
    assert!(!app.state.fleet().rc_hub.is_agent_online(aid));
    assert_ends_within_the_bound(&mut ws, "after an archive").await;
}

/// An ephemeral device that unenrolls itself is mid-shutdown: a goodbye
/// racing its graceful exit would turn a clean stop into exit 7. Its socket
/// ends within the bound, as any removed device's does.
#[tokio::test]
async fn an_ephemeral_device_leaving_by_itself_is_not_told_and_its_socket_ends_within_the_bound() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rmgb5").await;
    let (agent_id, agent_token) = enroll(&app, &seeded, "mach-rmgb5").await;
    let aid = ObjectId::parse_str(&agent_id).unwrap();
    app.state
        .fleet()
        .agents
        .set_ephemeral(aid, Some(60))
        .await
        .expect("mark ephemeral");
    let mut ws = connect_agent(&app, &agent_token).await;
    wait_registered(&app, &agent_id).await;

    let resp = app
        .client
        .post(app.url("/api/agent/self/unenroll"))
        .bearer_auth(&agent_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the self-unenroll itself");

    assert!(!app.state.fleet().rc_hub.is_agent_online(aid));
    // Not told: the end is the first thing the socket hears.
    assert_ends_within_the_bound(&mut ws, "a device leaving by itself").await;
}

/// The device's row status, as the admin's device page reads it.
async fn row_status(app: &TestApp, tenant_id: &str, agent_id: &str, admin: &str) -> Value {
    let row: Value = app
        .auth_get(&format!("/api/tenant/{tenant_id}/agent/{agent_id}"), admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    row["status"].clone()
}

/// A device that enrols again with the same machine opens a new connection,
/// and the removal's end is the removed connection's alone: the new one is
/// served past the bound, is online in the hub, and its row reads online,
/// since the removed connection's teardown writes no `Offline`.
#[tokio::test]
async fn a_re_enrolled_devices_new_connection_is_served_past_the_removals_bound() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rmgb6").await;
    let tenant_id = seeded.tenant_id.to_string();
    let admin = seeded.admin.access_token.clone();
    let (agent_id, agent_token) = enroll(&app, &seeded, "mach-rmgb6").await;
    let mut removed = connect_agent(&app, &agent_token).await;
    let aid = wait_registered(&app, &agent_id).await;

    let resp = app
        .auth_delete(&format!("/api/tenant/{tenant_id}/agent/{agent_id}"), &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the removal itself");
    let answered = tokio::time::Instant::now();
    assert_told(listen(&mut removed, Duration::from_secs(5)).await);

    // The same machine enrols again: the row comes back under its id, and
    // the device connects with its new token.
    let (again, again_token) = enroll(&app, &seeded, "mach-rmgb6").await;
    assert_eq!(again, agent_id, "a revive keeps the row's id");
    let mut current = connect_agent(&app, &again_token).await;
    wait_registered(&app, &agent_id).await;
    assert!(
        answered.elapsed() < REMOVED_CLOSE_WITHIN,
        "the new connection registered within the removal's bound ({:?} after the removal answered)",
        answered.elapsed()
    );

    assert_ends_within_the_bound(&mut removed, "the removed connection").await;
    assert!(
        still_served(&mut current).await,
        "the new connection is served past the removal's bound"
    );
    assert!(
        app.state.fleet().rc_hub.is_agent_online(aid),
        "the new connection is online in the hub"
    );
    assert_eq!(
        row_status(&app, &tenant_id, &agent_id, &admin).await,
        "online",
        "the removed connection's teardown writes no Offline"
    );
}
