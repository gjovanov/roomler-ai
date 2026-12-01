// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-156 P2a — the push's deadline, on the server.
//!
//! An operator's update push (`POST …/agent/{id}/update` for one device,
//! `POST …/agent/update` for several) carries a deadline: how long the device
//! may wait for its live work to end before it installs. The route resolves it
//! (900 s when the body names none, at most 7 h, and 0 while `rc.update_wait`
//! is off), always sends the number on `rc:agent.update`, and gives each push
//! an id that the device's report names. Each target's result says whether
//! the device waits, which only a device advertising `update-wait` does. The
//! device reports the push as a word on its caps, `update_wait`, which reaches
//! its row as the rest of the caps do.
//!
//! The devices here are raw sockets: what the server sends is read off the
//! wire, and nothing acts on it.

use std::time::Duration;

use futures::SinkExt;
use serde_json::{Value, json};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

use crate::fixtures::{seed::SeededTenant, test_app::TestApp};
use crate::tunnel_tests::{enroll_agent, read_until, wait_agent_offline, wait_agent_online};

type AgentWs = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

const UPDATE: &str = "rc:agent.update";

/// The caps a device announces: its verbs, and its `update_wait` word when
/// given. `update_mode: self` is a device that acts on a push.
fn caps(rpc: &[&str], word: Option<Value>) -> Value {
    let mut caps = json!({
        "hw_encoders": [],
        "codecs": ["h264"],
        "has_input_permission": true,
        "supports_clipboard": false,
        "supports_file_transfer": false,
        "max_simultaneous_sessions": 2,
        "rpc": rpc,
        "update_mode": "self",
    });
    if let Some(word) = word {
        caps["update_wait"] = word;
    }
    caps
}

/// A raw device socket whose hello announces `caps`.
async fn connect(app: &TestApp, token: &str, machine: &str, caps: Value) -> AgentWs {
    let url = format!(
        "ws://{}/ws?token={}&role=agent",
        app.addr,
        token
            .replace('+', "%2B")
            .replace('/', "%2F")
            .replace('=', "%3D")
    );
    let (mut ws, _) = connect_async(&url).await.expect("agent ws connect");
    let hello = json!({
        "t": "rc:agent.hello",
        "machine_name": machine,
        "os": "windows",
        "agent_version": "0.4.243",
        "displays": [],
        "caps": caps,
    });
    ws.send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();
    ws
}

/// A beat that announces `caps` again (FR-43 P2c's `caps`), as a device does
/// whenever its word changes.
async fn beat(ws: &mut AgentWs, caps: Value) {
    let hb = json!({
        "t": "rc:agent.heartbeat",
        "rss_mb": 0,
        "cpu_pct": 0.0,
        "active_sessions": 0,
        "caps": caps,
    });
    ws.send(Message::Text(hb.to_string().into())).await.unwrap();
}

/// POST a push under the org's device routes: the status and the answer.
async fn push(app: &TestApp, t: &SeededTenant, path: &str, body: Value) -> (u16, Value) {
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/{path}", t.tenant_id),
            &t.admin.access_token,
        )
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

/// The device as the admin API shows it: the answer's status and its body
/// (`Null` for a body that is not JSON, as a rate limit's is).
async fn device(app: &TestApp, t: &SeededTenant, agent_id: &str) -> (u16, Value) {
    let resp = app
        .auth_get(
            &format!("/api/tenant/{}/agent/{agent_id}", t.tenant_id),
            &t.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

/// Poll the device until its row's `update_wait` word is `want` (`Null`: no
/// word), or fail with the last answer. A read every 200 ms for 5 s stays
/// inside the per-address request budget, so a word that never comes fails
/// as that, never as a refused read.
async fn word_until(app: &TestApp, t: &SeededTenant, agent_id: &str, want: &Value) {
    let mut last = (0, Value::Null);
    for _ in 0..25 {
        let (status, row) = device(app, t, agent_id).await;
        last = (status, row["capabilities"]["update_wait"].clone());
        if status == 200 && &last.1 == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!(
        "the row's word never read {want}: the last read answered {} with {}",
        last.0, last.1
    );
}

/// `GET /api/capabilities`, which the dashboard reads before it offers a
/// deadline.
async fn capabilities(app: &TestApp) -> Value {
    app.client
        .get(app.url("/api/capabilities"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// W11, through the routes and a socket: the default 900, `0`, the clamp;
/// `waits` true only for a device that advertises `update-wait`; each push's
/// own id, on the frame and on its target's result; and the dashboard is told
/// it may offer the deadline.
#[tokio::test]
async fn a_push_carries_its_deadline_to_the_socket_and_says_who_waits() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("fr156p2a-push").await;
    let (waits_id, waits_token) = enroll_agent(&app, &t, "fr156-waits", "Waits Box").await;
    let (now_id, now_token) = enroll_agent(&app, &t, "fr156-now", "At Once Box").await;
    let waits_caps = caps(&["exec", "update-wait"], None);
    let mut waits_ws = connect(&app, &waits_token, "Waits Box", waits_caps).await;
    let mut now_ws = connect(&app, &now_token, "At Once Box", caps(&["exec"], None)).await;
    wait_agent_online(&app, &t, &waits_id).await;
    wait_agent_online(&app, &t, &now_id).await;

    let offered = capabilities(&app).await;
    assert_eq!(offered["features"]["update_wait"], true, "{offered}");

    // No deadline named: 900 s, on the frame and on the result.
    let (status, r) = push(&app, &t, &format!("{waits_id}/update"), json!({})).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(r["delivered"], true, "{r}");
    assert_eq!(r["waits"], true, "a device with update-wait waits: {r}");
    assert_eq!(r["deadline_secs"], 900, "{r}");
    let first = r["push_id"].as_str().expect("the push's id").to_string();
    let frame = read_until(&mut waits_ws, UPDATE)
        .await
        .expect("the push reached the socket");
    assert_eq!(frame["deadline_secs"], 900, "{frame}");
    assert_eq!(frame["push_id"], first.as_str(), "{frame}");

    // `0` is at once, and a number over 7 h goes out as 7 h. Each push has
    // its own id.
    for (asked, sent) in [(0u64, 0u64), (100_000, 25_200)] {
        let (_, r) = push(
            &app,
            &t,
            &format!("{waits_id}/update"),
            json!({ "deadline_secs": asked }),
        )
        .await;
        assert_eq!(r["deadline_secs"], sent, "{r}");
        assert_ne!(r["push_id"], first.as_str(), "each push has its own id");
        let frame = read_until(&mut waits_ws, UPDATE).await.expect("pushed");
        assert_eq!(frame["deadline_secs"], sent, "{frame}");
        assert_eq!(frame["push_id"], r["push_id"], "{frame}");
    }

    // A device without the verb gets the number all the same, and installs
    // at once: `waits` is false.
    let (_, r) = push(
        &app,
        &t,
        &format!("{now_id}/update"),
        json!({ "deadline_secs": 1_800 }),
    )
    .await;
    assert_eq!(r["delivered"], true, "{r}");
    assert_eq!(r["waits"], false, "no update-wait: at once: {r}");
    let frame = read_until(&mut now_ws, UPDATE).await.expect("pushed");
    assert_eq!(frame["deadline_secs"], 1_800, "{frame}");
    assert_eq!(frame["push_id"], r["push_id"], "{frame}");

    // The bulk push: one id for the push, on every target's frame and
    // result, and each target says whether it waits.
    let (status, bulk) = push(
        &app,
        &t,
        "update",
        json!({ "agent_ids": [waits_id, now_id], "deadline_secs": 600 }),
    )
    .await;
    assert_eq!(status, 200, "{bulk}");
    assert_eq!(bulk["delivered"], 2, "{bulk}");
    let results = bulk["results"].as_array().expect("results").clone();
    let of = |id: &str| {
        results
            .iter()
            .find(|r| r["agent_id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no result for {id}"))
    };
    let (waited, at_once) = (of(&waits_id), of(&now_id));
    assert_eq!(waited["waits"], true, "{waited}");
    assert_eq!(at_once["waits"], false, "{at_once}");
    assert_eq!(waited["deadline_secs"], 600, "{waited}");
    assert!(waited["push_id"].is_string(), "{waited}");
    assert_eq!(waited["push_id"], at_once["push_id"], "one push, one id");
    for ws in [&mut waits_ws, &mut now_ws] {
        let frame = read_until(ws, UPDATE).await.expect("pushed");
        assert_eq!(frame["deadline_secs"], 600, "{frame}");
        assert_eq!(frame["push_id"], waited["push_id"], "{frame}");
    }

    // A device with no socket: nothing was delivered, so it waits for
    // nothing and has no push to answer.
    drop(now_ws);
    wait_agent_offline(&app, &t, &now_id).await;
    let (_, r) = push(&app, &t, &format!("{now_id}/update"), json!({})).await;
    assert_eq!(r["delivered"], false, "{r}");
    assert_eq!(r["waits"], false, "{r}");
    assert!(r.get("push_id").is_none(), "no push reached it: {r}");
}

/// K2a — with `rc.update_wait` off every push goes out at once,
/// `deadline_secs: 0` whatever the body asked, and the dashboard is not told
/// it may offer a deadline. Green on the seam by design.
#[tokio::test]
async fn with_the_switch_off_every_push_goes_out_at_once() {
    let app = TestApp::spawn_with_settings(|s| s.rc.update_wait = false).await;
    let t = app.seed_tenant("fr156p2a-off").await;
    let (id, token) = enroll_agent(&app, &t, "fr156-off", "Switched Off Box").await;
    let mut ws = connect(
        &app,
        &token,
        "Switched Off Box",
        caps(&["update-wait"], None),
    )
    .await;
    wait_agent_online(&app, &t, &id).await;

    let offered = capabilities(&app).await;
    assert_ne!(
        offered["features"]["update_wait"], true,
        "no deadline is offered: {offered}"
    );

    for (path, body) in [
        (format!("{id}/update"), json!({ "deadline_secs": 1_800 })),
        (format!("{id}/update"), json!({})),
        (
            "update".to_string(),
            json!({ "agent_ids": [id], "deadline_secs": 25_200 }),
        ),
    ] {
        let (status, r) = push(&app, &t, &path, body.clone()).await;
        assert_eq!(status, 200, "{body}: {r}");
        let frame = read_until(&mut ws, UPDATE).await.expect("pushed");
        assert_eq!(frame["deadline_secs"], 0, "{body}: {frame}");
    }
}

/// W12, through a socket and the row: a hello's and a beat's caps carry the
/// word to the row, and the next caps replace it, as `last_install`'s do. A
/// row whose caps carry no word shows none: only the primary enrollment's
/// caps carry it, by the device's own rule.
#[tokio::test]
async fn the_update_wait_word_reaches_the_row_from_the_caps() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("fr156p2a-word").await;
    let (id, token) = enroll_agent(&app, &t, "fr156-word", "Reporting Box").await;
    let (quiet_id, quiet_token) = enroll_agent(&app, &t, "fr156-quiet", "Quiet Box").await;

    let waiting = json!({
        "push_id": "6750a1b2c3d4e5f6a7b8c9d0",
        "state": "waiting",
        "waits_for": ["1 remote-control session(s)"],
        "until_unix": 1_796_000_900u64,
        "version": "0.4.243",
    });
    let mut ws = connect(
        &app,
        &token,
        "Reporting Box",
        caps(&["update-wait"], Some(waiting.clone())),
    )
    .await;
    let _quiet = connect(
        &app,
        &quiet_token,
        "Quiet Box",
        caps(&["update-wait"], None),
    )
    .await;
    wait_agent_online(&app, &t, &id).await;
    wait_agent_online(&app, &t, &quiet_id).await;

    // The hello's word.
    word_until(&app, &t, &id, &waiting).await;

    // A beat's caps replace it.
    let installing = json!({
        "push_id": "6750a1b2c3d4e5f6a7b8c9d0",
        "state": "installing",
        "version": "0.4.243",
    });
    beat(&mut ws, caps(&["update-wait"], Some(installing.clone()))).await;
    word_until(&app, &t, &id, &installing).await;

    // Caps without the word leave the row without one.
    beat(&mut ws, caps(&["update-wait"], None)).await;
    word_until(&app, &t, &id, &Value::Null).await;

    // The other device's caps never carried a word, and its row has none.
    let (status, quiet) = device(&app, &t, &quiet_id).await;
    assert_eq!(status, 200, "{quiet}");
    assert_eq!(quiet["capabilities"]["update_wait"], Value::Null, "{quiet}");
}
