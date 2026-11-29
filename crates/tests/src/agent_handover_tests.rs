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
//!
//! Then the real daemon, in this process, against the same server: its hello
//! says the verb unless its own `control_ws_handover` key says `off`, and it
//! does the lower of what it heard and what its build can do. Its line for
//! the level it heard is what a field read looks for. The second socket
//! itself is not opened here: a network change is what opens it, and this
//! crate builds the daemon without the network monitor.

use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use roomlerd::{config::AgentConfig, encode::EncoderPreference, signaling};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tunnel_core::transport::webrtc_dc::Gather;

use crate::agent_presence_tests::{enroll, open_agent_socket};
use crate::fixtures::seed::SeededTenant;
use crate::fixtures::test_app::TestApp;
use crate::session_carrier_tests::{enrol_real, spawn_real_agent, wait_online};
use crate::session_media_plan_tests::Logged;

const HANDOVER: &str = "rc:agent.handover";

/// How long a hello's answer may take on a loaded runner: the server writes
/// the device's row between the hello and what it says next.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// What the server says after a hello with these verbs: every frame's JSON,
/// until none comes for `quiet`. Where the hand-over's message is `awaited`,
/// the read first waits for it as long as [`ANSWER_WITHIN`], so a slow answer
/// is not read as none. The quiet after it then shows it was said once.
async fn said_after_hello(app: &TestApp, token: &str, rpc: &[&str], awaited: bool) -> Vec<Value> {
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
    let by = tokio::time::Instant::now() + ANSWER_WITHIN;
    loop {
        let told = out.iter().any(|f: &Value| f["t"] == HANDOVER);
        let read = if awaited && !told {
            tokio::time::timeout_at(by, ws.next()).await
        } else {
            tokio::time::timeout(quiet, ws.next()).await
        };
        let Ok(Some(Ok(frame))) = read else {
            return out;
        };
        if let Message::Text(text) = frame
            && let Ok(v) = serde_json::from_str::<Value>(&text)
        {
            out.push(v);
        }
    }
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
    let frames = said_after_hello(&app, &asks_token, &["ws-handover"], true).await;
    assert_eq!(levels(&frames), ["shadow"], "told once: {frames:?}");

    // It asks among other verbs: the same.
    let (_both, both_token) = enroll(&app, &seeded, "mach-fr22-both").await;
    let verbs = ["exec", "ws-handover", "rc-resume"];
    let frames = said_after_hello(&app, &both_token, &verbs, true).await;
    assert_eq!(levels(&frames), ["shadow"], "told once: {frames:?}");

    // It does not ask, or says a near spelling: nothing. An older agent would
    // drop the tag, and the server would think it had been read.
    for (machine, rpc) in [
        ("mach-fr22-silent", &[][..]),
        ("mach-fr22-other", &["exec", "rc-resume"][..]),
        ("mach-fr22-near", &["ws-handover-x", "ws", "handover"][..]),
    ] {
        let (_id, token) = enroll(&app, &seeded, machine).await;
        let frames = said_after_hello(&app, &token, rpc, false).await;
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
    let frames = said_after_hello(&off, &token, &["ws-handover"], false).await;
    assert!(levels(&frames).is_empty(), "nothing at off: {frames:?}");

    // A word that names no level is off too: a typo never turns a fleet on.
    let typo = TestApp::spawn_with_settings(|s| s.rc.control_ws_handover = "shadows".into()).await;
    let seeded = typo.seed_tenant("fr22p5typo").await;
    let (_id, token) = enroll(&typo, &seeded, "mach-fr22-typo").await;
    let frames = said_after_hello(&typo, &token, &["ws-handover"], false).await;
    assert!(levels(&frames).is_empty(), "nothing at a typo: {frames:?}");

    // `act`: the level is told as its word. The device does the lower of this
    // and its own key.
    let act = TestApp::spawn_with_settings(|s| s.rc.control_ws_handover = "act".into()).await;
    let seeded = act.seed_tenant("fr22p5act").await;
    let (_id, token) = enroll(&act, &seeded, "mach-fr22-act").await;
    let frames = said_after_hello(&act, &token, &["ws-handover"], true).await;
    assert_eq!(levels(&frames), ["act"], "told once: {frames:?}");
}

/// The verbs on a device's row, as the server stored them from its hello.
async fn verbs(app: &TestApp, seeded: &SeededTenant, cfg: &AgentConfig) -> Vec<String> {
    let row: Value = app
        .auth_get(
            &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, cfg.agent_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    row["capabilities"]["rpc"]
        .as_array()
        .expect("rpc")
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// What the daemon writes when its server says a level: the line a field read
/// looks for.
const HEARD: &str = "this connection's server said how far it accepts one";

/// The daemon's line for the level it heard, once this thread logged it.
/// `None` if it has not within `within`.
async fn heard_line(logged: &Logged, within: Duration) -> Option<String> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let line = logged
            .text()
            .lines()
            .find(|l| l.contains(HEARD))
            .map(str::to_string);
        if line.is_some() || tokio::time::Instant::now() >= deadline {
            return line;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// `key=value` on a log line, as the text formatter writes a word.
fn says(line: &str, key: &str, value: &str) -> bool {
    line.contains(&format!("{key}=\"{value}\"")) || line.contains(&format!("{key}={value}"))
}

/// [`spawn_real_agent`], for a daemon that starts as the installed one does:
/// the owner's live keys are seeded from the config before the loop runs
/// (`RemoteConfigServices::adopt_local`), so a key set in `cfg` is in force.
fn spawn_adopting(
    cfg: AgentConfig,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (view_tx, _view_rx) = tokio::sync::watch::channel(Default::default());
        let broker = roomlerd::consent::ConsentBroker::new(
            roomlerd::consent::Mode::AutoGrant,
            std::env::temp_dir().join(format!("roomler-test-consent-{}", cfg.agent_id)),
        )
        .expect("consent broker init");
        let remote_cfg = roomlerd::remote_config::RemoteConfigServices::new(
            std::path::PathBuf::from("unused-in-tests.toml"),
            Arc::new(tokio::sync::Mutex::new(())),
            cfg.exec_enabled,
            cfg.remote_config_enabled,
        );
        remote_cfg.adopt_local(&cfg);
        let _ = signaling::run(
            // #4611 — every session peer this loop builds gathers on loopback.
            signaling::OrgCtx::primary(roomlerd::token_slot::TokenSlot::new(
                cfg.agent_token.clone(),
            ))
            .with_rc_gather(Gather::LoopbackOnly),
            roomlerd::delegate::Delegation::Off,
            cfg,
            EncoderPreference::Software,
            stop_rx,
            connected,
            view_tx,
            Default::default(),
            broker,
            roomlerd::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            remote_cfg,
            roomlerd::rc_sessions::RcSessionRegistry::new(),
        )
        .await;
    })
}

/// The real daemon against the real server, both at their defaults. Its hello
/// says the verb, the server answers `shadow`, and the daemon writes what it
/// will do.
#[tokio::test]
async fn a_real_agent_asks_and_reads_the_level_both_sides_allow() {
    let logged = Logged::default();
    let _log = logged.install();
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr22p5real").await;
    let cfg = enrol_real(&app, &seeded, "fr22-real-host").await;
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig = spawn_real_agent(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg).await;

    let rpc = verbs(&app, &seeded, &cfg).await;
    assert!(
        rpc.iter().any(|v| v == "ws-handover"),
        "the hello says the verb: {rpc:?}"
    );
    let line = heard_line(&logged, Duration::from_secs(10))
        .await
        .expect("the daemon never wrote what its server said");
    for key in ["server", "device", "does"] {
        assert!(says(&line, key, "shadow"), "{key}: {line}");
    }

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sig).await;
}

/// A server set to `act` before a daemon can act: the daemon hears `act` and
/// does `shadow`, the most this build does and the lower of the two.
#[tokio::test]
async fn a_real_agent_does_no_more_than_its_own_build_allows() {
    let logged = Logged::default();
    let _log = logged.install();
    let app = TestApp::spawn_with_settings(|s| s.rc.control_ws_handover = "act".into()).await;
    let seeded = app.seed_tenant("fr22p5realact").await;
    let cfg = enrol_real(&app, &seeded, "fr22-real-act-host").await;
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig = spawn_real_agent(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg).await;

    let line = heard_line(&logged, Duration::from_secs(10))
        .await
        .expect("the daemon never wrote what its server said");
    assert!(says(&line, "server", "act"), "{line}");
    assert!(says(&line, "device", "shadow"), "{line}");
    assert!(says(&line, "does", "shadow"), "{line}");

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sig).await;
}

/// A device whose own key says `off` asks for nothing: its hello has no verb,
/// so the server tells it nothing, whatever the server's setting is.
#[tokio::test]
async fn a_device_whose_key_is_off_says_no_verb_and_hears_nothing() {
    let logged = Logged::default();
    let _log = logged.install();
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr22p5realoff").await;
    let mut cfg = enrol_real(&app, &seeded, "fr22-real-off-host").await;
    cfg.control_ws_handover = Some("off".into());
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig = spawn_adopting(cfg.clone(), stop_rx);
    wait_online(&app, &seeded, &cfg).await;

    let rpc = verbs(&app, &seeded, &cfg).await;
    assert!(
        !rpc.iter().any(|v| v == "ws-handover"),
        "a device at off says no verb: {rpc:?}"
    );
    assert_eq!(
        heard_line(&logged, Duration::from_millis(1500)).await,
        None,
        "and its server tells it nothing"
    );

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sig).await;
}
