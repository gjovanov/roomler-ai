// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-22 Part 5 — the server tells a device that asks how far it accepts a
//! control socket's hand-over, and tells no other device anything.
//!
//! Through the real `/ws?role=agent` socket: a hello that advertises
//! `ws-handover` is answered with `rc:agent.handover` and the level the
//! `rc.control_ws_handover` setting names, once. A hello without the verb is
//! answered with none, and neither is any hello at `off`. A device opens a
//! second control socket only on a connection that carried the message, so
//! these are the cases that decide whether a fleet probes at all.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::agent_presence_tests::{enroll, open_agent_socket};
use crate::fixtures::test_app::TestApp;

const HANDOVER: &str = "rc:agent.handover";

/// What the server says in the first `quiet` after a hello with these verbs:
/// every frame's JSON.
async fn said_after_hello(app: &TestApp, token: &str, rpc: &[&str]) -> Vec<Value> {
    let mut ws = open_agent_socket(app, token).await;
    let hello = json!({
        "t": "rc:agent.hello",
        "machine_name": "handover test box",
        "os": "linux",
        "agent_version": "0.4.241",
        "displays": [],
        "caps": {
            "hw_encoders": ["openh264"],
            "codecs": ["h264"],
            "has_input_permission": true,
            "supports_clipboard": true,
            "supports_file_transfer": true,
            "max_simultaneous_sessions": 1,
            "rpc": rpc,
        }
    });
    ws.send(Message::Text(hello.to_string().into()))
        .await
        .expect("send hello");
    let mut out = Vec::new();
    let quiet = Duration::from_millis(700);
    while let Ok(Some(Ok(frame))) = tokio::time::timeout(quiet, ws.next()).await {
        if let Message::Text(text) = frame
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            out.push(v);
        }
    }
    out
}

/// The levels the server named, one per `rc:agent.handover` frame.
fn levels(frames: &[Value]) -> Vec<String> {
    frames
        .iter()
        .filter(|f| f["t"] == HANDOVER)
        .map(|f| f["level"].as_str().unwrap_or("?").to_string())
        .collect()
}

#[tokio::test]
async fn a_device_that_asks_is_told_the_servers_level_and_no_other_is() {
    let app = TestApp::spawn().await;
    assert_eq!(
        app.settings.rc.control_ws_handover, "shadow",
        "the default is shadow"
    );
    let seeded = app.seed_tenant("fr22p5ask").await;

    // It asks: one message, with the setting's level.
    let (_asks, asks_token) = enroll(&app, &seeded, "mach-fr22-asks").await;
    let frames = said_after_hello(&app, &asks_token, &["ws-handover"]).await;
    assert_eq!(levels(&frames), ["shadow"], "told once: {frames:?}");

    // It asks among other verbs: the same.
    let (_both, both_token) = enroll(&app, &seeded, "mach-fr22-both").await;
    let frames = said_after_hello(&app, &both_token, &["exec", "ws-handover", "rc-resume"]).await;
    assert_eq!(levels(&frames), ["shadow"], "told once: {frames:?}");

    // It does not ask, or says a near spelling: nothing. An older agent would
    // drop the tag, and the server would think it had been read.
    for (machine, rpc) in [
        ("mach-fr22-silent", &[][..]),
        ("mach-fr22-other", &["exec", "rc-resume"][..]),
        ("mach-fr22-near", &["ws-handover-x", "ws", "handover"][..]),
    ] {
        let (_id, token) = enroll(&app, &seeded, machine).await;
        let frames = said_after_hello(&app, &token, rpc).await;
        assert!(
            levels(&frames).is_empty(),
            "{machine} ({rpc:?}) must be told nothing: {frames:?}"
        );
    }
}

#[tokio::test]
async fn the_setting_is_the_fleet_wide_switch() {
    // `off`: a device that asks is told nothing, which it reads as off.
    let off = TestApp::spawn_with_settings(|s| s.rc.control_ws_handover = "off".into()).await;
    let seeded = off.seed_tenant("fr22p5off").await;
    let (_id, token) = enroll(&off, &seeded, "mach-fr22-off").await;
    let frames = said_after_hello(&off, &token, &["ws-handover"]).await;
    assert!(levels(&frames).is_empty(), "nothing at off: {frames:?}");

    // A word that names no level is off too: a typo never turns a fleet on.
    let typo = TestApp::spawn_with_settings(|s| s.rc.control_ws_handover = "shadows".into()).await;
    let seeded = typo.seed_tenant("fr22p5typo").await;
    let (_id, token) = enroll(&typo, &seeded, "mach-fr22-typo").await;
    let frames = said_after_hello(&typo, &token, &["ws-handover"]).await;
    assert!(levels(&frames).is_empty(), "nothing at a typo: {frames:?}");

    // `act`: the level is told as its word. The device does the lower of this
    // and its own key.
    let act = TestApp::spawn_with_settings(|s| s.rc.control_ws_handover = "act".into()).await;
    let seeded = act.seed_tenant("fr22p5act").await;
    let (_id, token) = enroll(&act, &seeded, "mach-fr22-act").await;
    let frames = said_after_hello(&act, &token, &["ws-handover"]).await;
    assert_eq!(levels(&frames), ["act"], "told once: {frames:?}");
}
