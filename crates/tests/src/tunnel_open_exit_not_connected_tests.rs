// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4821 — a tunnel open whose exit is not connected is answered at once.
//!
//! After a server roll a tunnel client opens its session again at once, and
//! that open can reach the pod before the exit's control socket is back. The
//! open is answered then and there with `rc:error` code `agent_offline` and
//! the open's nonce, a code every client retries
//! (`tunnel_core::refusal::refused_for_good` does not name it), and no
//! session starts. The client retries on its backoff, and the retry after the
//! exit's hello opens on the transport it asked for, quic-v1. Answered
//! `rc:tunnel.opened` instead, a quic-v1 client waited 30 s for a ready the
//! exit was never asked for, then fell back to webrtc-dc-v1 for the rest of
//! its session.
//!
//! What does not change: an exit that is connected opens on quic-v1 as before,
//! and an exit another pod holds is answered `agent_on_other_pod`.

use crate::fixtures::seed::SeededTenant;
use crate::fixtures::test_app::TestApp;
use crate::tunnel_policy_permission_tests::{Ws, connect_tunnel_client, send};
use crate::tunnel_tests::{
    connect_agent_ws, enroll_agent, enroll_tunnel_client_with_token, read_until,
    wait_agent_offline, wait_agent_online,
};
use bson::{doc, oid::ObjectId};
use futures::StreamExt;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// What a tunnel client of this release says before its first open: it speaks
/// quic-v1, and webrtc-dc-v1 to fall back on.
fn hello_quic() -> Value {
    json!({
        "t": "rc:tunnel.hello", "role": "client", "version": "0.4.243",
        "supported_transports": ["quic-v1", "webrtc-dc-v1"],
    })
}

/// An open on quic-v1 to `exit_id`, carrying `nonce` as a daemon's flow does.
fn open_quic(exit_id: &str, nonce: &str) -> Value {
    json!({
        "t": "rc:tunnel.open", "agent_id": exit_id, "transport": "quic-v1",
        "open_nonce": nonce,
    })
}

/// The answer to an `rc:tunnel.open` on `ws`: the first `rc:tunnel.opened` or
/// `rc:error` within 5 s, or `null` when neither comes.
async fn answer(ws: &mut Ws) -> Value {
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match tokio::time::timeout_at(until, ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                if v["t"] == "rc:tunnel.opened" || v["t"] == "rc:error" {
                    return v;
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(_))) | Ok(None) | Err(_) => return Value::Null,
        }
    }
}

/// An answer's kind, code and nonce.
fn told(answer: &Value) -> (Option<&str>, Option<&str>, Option<&str>) {
    (
        answer["t"].as_str(),
        answer["code"].as_str(),
        answer["open_nonce"].as_str(),
    )
}

/// An opened answer's kind, transport and nonce.
fn opened(answer: &Value) -> (Option<&str>, Option<&str>, Option<&str>) {
    (
        answer["t"].as_str(),
        answer["transport"].as_str(),
        answer["open_nonce"].as_str(),
    )
}

/// Wait until this pod's hub holds the device (`held`), or holds it no longer:
/// what the pod can reach it by.
async fn hub_holds(app: &TestApp, device: ObjectId, held: bool) {
    for _ in 0..100 {
        if app.state.fleet().rc_hub.is_agent_online(device) == held {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the hub's hold on {device} never became {held}");
}

/// An exit of `seeded`'s org that connected once and is gone: its row holds
/// the version its hello reported (`0.3.0`, which speaks quic-v1), and the pod
/// holds no socket of it. Returns its id and its token.
async fn an_exit_that_connected_and_went(
    app: &TestApp,
    seeded: &SeededTenant,
    machine: &str,
) -> (String, String) {
    let (exit_id, token) = enroll_agent(app, seeded, machine, "exit").await;
    let mut exit = connect_agent_ws(app, &token, "exit").await;
    wait_agent_online(app, seeded, &exit_id).await;
    exit.close(None).await.ok();
    drop(exit);
    wait_agent_offline(app, seeded, &exit_id).await;
    hub_holds(app, ObjectId::parse_str(&exit_id).unwrap(), false).await;
    (exit_id, token)
}

/// The sessions the pod holds to `exit`.
fn sessions_to(app: &TestApp, exit: ObjectId) -> HashSet<ObjectId> {
    app.state
        .network()
        .tunnel_sessions_by_target_agent
        .get(&exit)
        .map(|sessions| sessions.value().clone())
        .unwrap_or_default()
}

/// How many session opens are audited to `exit`.
async fn opens_audited_to(app: &TestApp, exit: ObjectId) -> u64 {
    app.db
        .collection::<bson::Document>("tunnel_audit")
        .count_documents(doc! { "agent_id": exit, "kind": "peer_open" })
        .await
        .unwrap()
}

/// The issue's cell, from a tunnel client (`roomler forward`): a quic-v1 open
/// to an exit that is not connected, with no other pod to hold it, is answered
/// at once with `agent_offline` and the open's nonce, and starts no session.
/// Once the exit is back, the client's next open (its backoff's retry, on the
/// same socket here) opens on quic-v1, and the exit is told to set it up.
#[tokio::test]
async fn an_open_to_an_exit_that_is_not_connected_is_answered_at_once_and_its_retry_opens_on_quic_v1()
 {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("t4821-client").await;
    let (exit_id, exit_token) =
        an_exit_that_connected_and_went(&app, &seeded, "mach-4821-client-exit").await;
    let exit_oid = ObjectId::parse_str(&exit_id).unwrap();
    let (_, token) =
        enroll_tunnel_client_with_token(&app, &seeded, "mach-4821-client", "client").await;
    let mut client = connect_tunnel_client(&app, &token).await;
    send(&mut client, hello_quic()).await;

    send(&mut client, open_quic(&exit_id, "open-1")).await;
    let refused = answer(&mut client).await;
    assert_eq!(
        told(&refused),
        (Some("rc:error"), Some("agent_offline"), Some("open-1")),
        "an open to an exit that is not connected is answered at once, retryably: {refused}"
    );
    assert!(
        refused["session_id"].is_null(),
        "the answer names no session: {refused}"
    );
    assert!(
        sessions_to(&app, exit_oid).is_empty(),
        "no session to the exit starts"
    );
    assert_eq!(
        opens_audited_to(&app, exit_oid).await,
        0,
        "no session open is audited"
    );

    // The exit is back: the retry opens on quic-v1.
    let mut exit = connect_agent_ws(&app, &exit_token, "exit").await;
    wait_agent_online(&app, &seeded, &exit_id).await;
    hub_holds(&app, exit_oid, true).await;
    send(&mut client, open_quic(&exit_id, "open-2")).await;
    let retried = answer(&mut client).await;
    assert_eq!(
        opened(&retried),
        (Some("rc:tunnel.opened"), Some("quic-v1"), Some("open-2")),
        "the retry opens on quic-v1: {retried}"
    );
    let sid = retried["session_id"].as_str().expect("its session");
    let setup = read_until(&mut exit, "rc:tunnel.quic.setup")
        .await
        .expect("the exit is told to set the session up");
    assert_eq!(setup["session_id"].as_str(), Some(sid), "{setup}");
    assert_eq!(
        sessions_to(&app, exit_oid),
        HashSet::from([ObjectId::parse_str(sid).unwrap()]),
        "the retry's session is the one session to the exit"
    );
}

/// The same answer on a daemon's path: a device opens over its own control
/// socket, as its flows do, and the answer carries the open's nonce, which is
/// how the daemon hands it to the flow that asked. No session starts.
#[tokio::test]
async fn a_devices_open_to_an_exit_that_is_not_connected_is_answered_at_once_with_its_nonce() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("t4821-device").await;
    let (exit_id, _) =
        an_exit_that_connected_and_went(&app, &seeded, "mach-4821-device-exit").await;
    let exit_oid = ObjectId::parse_str(&exit_id).unwrap();
    let (origin_id, origin_token) =
        enroll_agent(&app, &seeded, "mach-4821-device-origin", "origin").await;
    let origin_oid = ObjectId::parse_str(&origin_id).unwrap();
    let mut origin = connect_agent_ws(&app, &origin_token, "origin").await;
    wait_agent_online(&app, &seeded, &origin_id).await;
    send(&mut origin, hello_quic()).await;

    send(&mut origin, open_quic(&exit_id, "flow-1")).await;
    let refused = answer(&mut origin).await;
    assert_eq!(
        told(&refused),
        (Some("rc:error"), Some("agent_offline"), Some("flow-1")),
        "a device's open to an exit that is not connected is answered at once: {refused}"
    );
    assert!(
        !app.state
            .network()
            .tunnel_sessions_by_origin_agent
            .get(&origin_oid)
            .is_some_and(|sessions| !sessions.is_empty()),
        "no session of the device starts"
    );
    assert!(
        sessions_to(&app, exit_oid).is_empty(),
        "no session to the exit starts"
    );
    assert_eq!(
        opens_audited_to(&app, exit_oid).await,
        0,
        "no session open is audited"
    );
}

/// Unchanged: an open to an exit that is connected opens on quic-v1, carries
/// the nonce back, and the exit is told to set the session up with the token
/// the client was given.
#[tokio::test]
async fn an_open_to_a_connected_exit_opens_on_quic_v1_as_before() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("t4821-connected").await;
    let (exit_id, exit_token) =
        enroll_agent(&app, &seeded, "mach-4821-connected-exit", "exit").await;
    let exit_oid = ObjectId::parse_str(&exit_id).unwrap();
    let mut exit = connect_agent_ws(&app, &exit_token, "exit").await;
    wait_agent_online(&app, &seeded, &exit_id).await;
    hub_holds(&app, exit_oid, true).await;
    let (_, token) =
        enroll_tunnel_client_with_token(&app, &seeded, "mach-4821-connected-client", "client")
            .await;
    let mut client = connect_tunnel_client(&app, &token).await;
    send(&mut client, hello_quic()).await;

    send(&mut client, open_quic(&exit_id, "open-1")).await;
    let answered = answer(&mut client).await;
    assert_eq!(
        opened(&answered),
        (Some("rc:tunnel.opened"), Some("quic-v1"), Some("open-1")),
        "an open to a connected exit opens on quic-v1: {answered}"
    );
    let setup = read_until(&mut exit, "rc:tunnel.quic.setup")
        .await
        .expect("the exit is told to set the session up");
    assert_eq!(setup["session_id"], answered["session_id"], "{setup}");
    assert!(
        answered["quic_auth_token"].is_string(),
        "the client is given a token: {answered}"
    );
    assert_eq!(
        setup["quic_auth_token"], answered["quic_auth_token"],
        "the exit is told the client's token"
    );
}

/// Unchanged: an exit that another pod holds is answered `agent_on_other_pod`,
/// for a quic-v1 open with a nonce too, so the client dials again and lands
/// where the exit is.
#[tokio::test]
async fn an_open_to_an_exit_another_pod_holds_is_still_answered_agent_on_other_pod() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    let Some(redis) = app2.state.redis_pubsub.clone() else {
        eprintln!("skipping: no Redis available");
        return;
    };
    let seeded = app1.seed_tenant("t4821-rehome").await;
    let (exit_id, exit_token) = enroll_agent(&app1, &seeded, "mach-4821-rehome-exit", "exit").await;
    let exit_oid = ObjectId::parse_str(&exit_id).unwrap();
    let _exit = connect_agent_ws(&app1, &exit_token, "exit").await;
    hub_holds(&app1, exit_oid, true).await;
    let mut held_by_pod1 = false;
    for _ in 0..100 {
        if matches!(redis.agent_presence_foreign(&exit_id).await, Ok(Some(_))) {
            held_by_pod1 = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(held_by_pod1, "pod 2 reads that pod 1 holds the exit");
    assert!(
        !app2.state.fleet().rc_hub.is_agent_online(exit_oid),
        "pod 2's hub does not hold the exit"
    );

    let (origin_id, origin_token) =
        enroll_agent(&app2, &seeded, "mach-4821-rehome-origin", "origin").await;
    let mut origin = connect_agent_ws(&app2, &origin_token, "origin").await;
    wait_agent_online(&app2, &seeded, &origin_id).await;
    send(&mut origin, hello_quic()).await;
    send(&mut origin, open_quic(&exit_id, "flow-1")).await;
    let refused = answer(&mut origin).await;
    assert_eq!(
        told(&refused),
        (Some("rc:error"), Some("agent_on_other_pod"), Some("flow-1")),
        "an exit another pod holds is answered as before: {refused}"
    );
}
