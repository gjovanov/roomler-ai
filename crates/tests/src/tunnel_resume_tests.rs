// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-158 P2a — a live quic-v1 tunnel session kept across a drop of either
//! device's control socket, for a window (`rc.tunnel_resume_secs`), through a
//! real server and raw device sockets (the in-process agent keeps nothing
//! until P3, so these cells speak the device's side of the wire):
//!
//! * **the window**: a device that advertises `tunnel-resume`, inside the
//!   resume scope, is told `rc:agent.tunnel_resume_window`;
//! * **the record**: a live quic-v1 session both of whose devices hold a
//!   window has one `tunnel_sessions` row;
//! * **detach**: a device's socket loss detaches its half (`resume_by`) and
//!   the other device hears nothing;
//! * **every end**: the pod's timer at `resume_by`, the sweep, a refused
//!   claim, a removed device. Each end the server decides asks the exit to
//!   close its connection (`close_connection: true`), and never the client;
//! * **off is today**: at window 0, for a webrtc-dc-v1 session, or for an
//!   exit without the verb, nothing is kept and a socket loss ends the
//!   session at once.
//!
//! FR-158 P2b (B1-B8) — the claim that resumes: a device's hello claims its
//! kept session back, on this pod or another, and hears `rc:tunnel.resumed`
//! before its read loop starts; the session carries forwards again; a forward
//! asked for while the exit is away waits for the exit's claim, bounded by
//! `resume_by`; a claim the org's policy or a removed device no longer allows
//! is refused; a late write from an older pod loses to the claim; and a
//! hello ends the rows it does not claim.
//!
//! #4749 — a held forward request, replayed at the exit's claim, meets the
//! forward gate's origin check as a new one does: once the server has ended
//! its origin's connection, it is refused, and the exit hears no forward.

use std::time::{Duration, Instant};

use bson::{Bson, DateTime, Document, doc, oid::ObjectId};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::{connect_async, tungstenite::Message};

use crate::fixtures::seed::SeededTenant;
use crate::fixtures::test_app::TestApp;
use crate::rc_resume_claim_tests::{
    QUIET, WITHIN, Ws, drop_socket, hello_frame, next_of, now_ms, oid, scope_all, urlencode,
};
use crate::tunnel_tests::{enroll_agent, read_until, wait_agent_online};
use roomler_ai_mod_network::tunnel::REJECT_REASON_ORIGIN_REFUSED;
use roomler_ai_remote_control::signaling::REJECT_REASON_NO_SESSION;

/// The window these cells run under, in seconds (D2's 60).
const WINDOW: u64 = 60;
/// A window short enough to wait out, in seconds.
const SHORT: u64 = 2;
/// Less than [`SHORT`]: a frame that must not come before `resume_by`.
const BEFORE_SHORT: Duration = Duration::from_millis(1200);
/// The verb a device advertises to be announced a tunnel window.
const VERB: &str = "tunnel-resume";
const WINDOW_FRAME: &str = "rc:agent.tunnel_resume_window";
const TERMINATE: &str = "rc:tunnel.terminate";

/// One pod with the tunnel window `window`.
async fn pod(window: u64) -> TestApp {
    TestApp::spawn_with_settings(move |s| {
        s.rc.tunnel_resume_secs = window;
        s.rc.presence_batch_ms = 50;
    })
    .await
}

struct Device {
    id: ObjectId,
    hex: String,
    token: String,
}

async fn device(app: &TestApp, seeded: &SeededTenant, machine: &str) -> Device {
    let (hex, token) = enroll_agent(app, seeded, machine, machine).await;
    Device {
        id: oid(&hex),
        hex,
        token,
    }
}

/// The device's control socket and hello, advertising `rpc` and claiming
/// back `kept` (`(session, role)`).
async fn hello_tunnel(app: &TestApp, token: &str, rpc: &[&str], kept: &[(ObjectId, &str)]) -> Ws {
    let url = format!("ws://{}/ws?token={}&role=agent", app.addr, urlencode(token));
    let (mut ws, _) = connect_async(&url).await.expect("agent ws");
    let mut hello = hello_frame(rpc, &[], 4);
    if !kept.is_empty() {
        hello["kept_tunnels"] = json!(
            kept.iter()
                .map(|(sid, role)| json!({ "session_id": sid.to_hex(), "role": role }))
                .collect::<Vec<_>>()
        );
    }
    ws.send(Message::Text(hello.to_string().into()))
        .await
        .expect("the hello");
    ws
}

async fn send(ws: &mut Ws, frame: Value) {
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .expect("a frame");
}

/// Open a session from `client` to the device `exit_hex` over `transports`
/// (the first is asked for) and, for quic-v1, make it live: the exit answers
/// its setup with `rc:tunnel.quic.ready` and the client hears it relayed.
async fn open_live(
    client: &mut Ws,
    exit: &mut Ws,
    exit_hex: &str,
    transports: &[&str],
) -> (ObjectId, String) {
    send(
        client,
        json!({
            "t": "rc:tunnel.hello", "role": "client", "version": "0.4.208",
            "supported_transports": transports,
        }),
    )
    .await;
    send(
        client,
        json!({ "t": "rc:tunnel.open", "agent_id": exit_hex, "transport": transports[0] }),
    )
    .await;
    let opened = read_until(client, "rc:tunnel.opened")
        .await
        .expect("rc:tunnel.opened");
    let sid = oid(opened["session_id"].as_str().expect("its session"));
    let transport = opened["transport"].as_str().unwrap_or_default().to_string();
    if transport == "quic-v1" {
        let setup = read_until(exit, "rc:tunnel.quic.setup")
            .await
            .expect("the exit is told to set up");
        assert_eq!(setup["session_id"], sid.to_hex());
        send(
            exit,
            json!({
                "t": "rc:tunnel.quic.ready", "session_id": sid.to_hex(),
                "cert_fingerprint": "00".repeat(32), "addrs": ["127.0.0.1:4433"],
            }),
        )
        .await;
        read_until(client, "rc:tunnel.quic.ready")
            .await
            .expect("the client hears its exit ready");
    }
    (sid, transport)
}

/// The session's row, if any.
async fn row(app: &TestApp, sid: ObjectId) -> Option<Document> {
    app.db
        .collection::<Document>("tunnel_sessions")
        .find_one(doc! { "_id": sid })
        .await
        .expect("the row read")
}

/// The session's row once `pred` holds of it, within [`WITHIN`] (rows are
/// written from spawned tasks).
async fn row_when(
    app: &TestApp,
    sid: ObjectId,
    pred: impl Fn(&Document) -> bool,
) -> Option<Document> {
    let deadline = Instant::now() + WITHIN;
    while Instant::now() < deadline {
        if let Some(d) = row(app, sid).await
            && pred(&d)
        {
            return Some(d);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

fn half_away(d: &Document, half: &str) -> bool {
    d.get_document(half)
        .is_ok_and(|h| matches!(h.get("conn"), Some(Bson::Null) | None))
}

fn ended(d: &Document) -> bool {
    matches!(d.get("ended_at"), Some(Bson::DateTime(_)))
}

fn ms(d: &Document, key: &str) -> i64 {
    d.get_datetime(key)
        .unwrap_or_else(|_| panic!("{key} is a date: {d}"))
        .timestamp_millis()
}

/// The `(reason, close_connection)` of a terminate for `sid`.
fn told(frame: &Value, sid: ObjectId) -> (String, bool) {
    assert_eq!(frame["session_id"], sid.to_hex(), "{frame}");
    (
        frame["reason"].as_str().unwrap_or_default().to_string(),
        frame["close_connection"].as_bool().unwrap_or(false),
    )
}

/// Two devices of one org on one pod, both holding a window (when the pod
/// has one), and a live quic-v1 session between them.
struct Live {
    app: TestApp,
    seeded: SeededTenant,
    client: Device,
    exit: Device,
    client_ws: Ws,
    exit_ws: Ws,
    sid: ObjectId,
}

async fn live(window: u64, tag: &str, expect_window: bool) -> Live {
    live_on(pod(window).await, tag, expect_window).await
}

/// [`live`] on the pod `app`.
async fn live_on(app: TestApp, tag: &str, expect_window: bool) -> Live {
    let window = app.settings.rc.tunnel_resume_secs;
    scope_all(&app).await;
    let seeded = app.seed_tenant(tag).await;
    let client = device(&app, &seeded, &format!("{tag}-client")).await;
    let exit = device(&app, &seeded, &format!("{tag}-exit")).await;
    let mut client_ws = hello_tunnel(&app, &client.token, &[VERB], &[]).await;
    let mut exit_ws = hello_tunnel(&app, &exit.token, &[VERB], &[]).await;
    if expect_window {
        for ws in [&mut client_ws, &mut exit_ws] {
            let said = next_of(ws, WINDOW_FRAME, WITHIN)
                .await
                .expect("each device hears the tunnel window after its hello");
            assert_eq!(said["secs"], json!(window), "{said}");
        }
    }
    wait_agent_online(&app, &seeded, &client.hex).await;
    wait_agent_online(&app, &seeded, &exit.hex).await;
    let (sid, transport) = open_live(&mut client_ws, &mut exit_ws, &exit.hex, &["quic-v1"]).await;
    assert_eq!(transport, "quic-v1");
    Live {
        app,
        seeded,
        client,
        exit,
        client_ws,
        exit_ws,
        sid,
    }
}

/// Wait (without asserting) until this pod holds the session's kept entry,
/// live, and its record, so a drop that follows meets a session that went
/// live (the entry turns live only once the record's insert has landed). On
/// a server that keeps nothing this waits out [`WITHIN`] and goes on.
async fn settle(l: &Live) {
    let deadline = Instant::now() + WITHIN;
    while Instant::now() < deadline {
        let live = l
            .app
            .state
            .network()
            .tunnel_kept
            .get(&l.sid)
            .is_some_and(|k| k.live);
        if live && row(&l.app, l.sid).await.is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A row a pod left that no live pod holds: both halves away (`detached`)
/// or attached to a dead pod, with `resume_by` as given.
fn leftover(
    sid: ObjectId,
    tenant: ObjectId,
    client: ObjectId,
    exit: ObjectId,
    resume_by: Option<DateTime>,
) -> Document {
    let now = DateTime::now();
    let half = |kind: Option<&str>, id: ObjectId| {
        let mut h = match kind {
            Some(kind) => doc! { "kind": kind, "id": id },
            None => doc! { "agent_id": id },
        };
        h.insert("conn", Bson::Null);
        h.insert("pod", "a-pod-that-died");
        h.insert("attached_at", now);
        h
    };
    let mut d = doc! {
        "_id": sid,
        "tenant_id": tenant,
        "client": half(Some("agent"), client),
        "exit": half(None, exit),
        "owner_user_id": ObjectId::new(),
        "transport": "quic-v1",
        "attach_seq": 0_i64,
        "created_at": now,
        "ended_at": Bson::Null,
    };
    if let Some(by) = resume_by {
        d.insert("detached_at", now);
        d.insert("resume_by", by);
        d.insert(
            "expires_at",
            DateTime::from_millis(by.timestamp_millis() + 86_400_000),
        );
    } else {
        d.insert(
            "expires_at",
            DateTime::from_millis(now.timestamp_millis() + 30 * 86_400_000),
        );
    }
    d
}

async fn insert(app: &TestApp, d: Document) {
    app.db
        .collection::<Document>("tunnel_sessions")
        .insert_one(d)
        .await
        .expect("the leftover row");
}

fn past() -> DateTime {
    DateTime::from_millis(DateTime::now().timestamp_millis() - 10_000)
}

// ─── A1–A12 ──────────────────────────────────────────────────────────────

/// A1 — each device hears its window after its hello; the live session is
/// recorded with its org, both halves, its owner and its transport, at
/// `attach_seq` 0 and with no `resume_by`.
#[tokio::test]
async fn a_live_quic_session_between_two_devices_with_a_window_is_recorded() {
    let l = live(WINDOW, "fr158-a1", true).await;
    let d = row_when(&l.app, l.sid, |_| true)
        .await
        .expect("the live session is recorded");
    assert_eq!(
        d.get_object_id("tenant_id").ok(),
        Some(oid(&l.seeded.tenant_id))
    );
    let client = d.get_document("client").expect("the client half");
    assert_eq!(client.get_str("kind").ok(), Some("agent"));
    assert_eq!(client.get_object_id("id").ok(), Some(l.client.id));
    let exit = d.get_document("exit").expect("the exit half");
    assert_eq!(exit.get_object_id("agent_id").ok(), Some(l.exit.id));
    assert!(d.get_object_id("owner_user_id").is_ok(), "{d}");
    assert_eq!(d.get_str("transport").ok(), Some("quic-v1"));
    assert_eq!(d.get_i64("attach_seq").ok(), Some(0));
    assert!(
        d.get("resume_by").is_none(),
        "a whole session has no resume_by: {d}"
    );
    assert!(!ended(&d), "{d}");
}

/// A2 — the exit's socket drops: the client hears nothing, and the exit's
/// half is detached with `resume_by` a window past its detach.
#[tokio::test]
async fn an_exits_socket_loss_detaches_its_half_and_the_client_hears_nothing() {
    let mut l = live(WINDOW, "fr158-a2", false).await;
    settle(&l).await;
    drop_socket(l.exit_ws).await;
    assert!(
        next_of(&mut l.client_ws, TERMINATE, QUIET).await.is_none(),
        "the client hears nothing while the exit is away"
    );
    let d = row_when(&l.app, l.sid, |d| half_away(d, "exit"))
        .await
        .expect("the exit's half is detached");
    let exit = d.get_document("exit").unwrap();
    let detached = exit.get_datetime("detached_at").expect("exit.detached_at");
    assert_eq!(
        ms(&d, "resume_by") - detached.timestamp_millis(),
        (WINDOW * 1000) as i64,
        "{d}"
    );
    assert!(!half_away(&d, "client") && !ended(&d), "{d}");
}

/// A3 — the client's socket drops: the exit hears nothing, and the client's
/// half is detached.
#[tokio::test]
async fn a_clients_socket_loss_detaches_its_half_and_the_exit_hears_nothing() {
    let mut l = live(WINDOW, "fr158-a3", false).await;
    settle(&l).await;
    drop_socket(l.client_ws).await;
    assert!(
        next_of(&mut l.exit_ws, TERMINATE, QUIET).await.is_none(),
        "the exit hears nothing while the client is away"
    );
    let d = row_when(&l.app, l.sid, |d| half_away(d, "client"))
        .await
        .expect("the client's half is detached");
    assert!(
        d.get_document("client")
            .unwrap()
            .get_datetime("detached_at")
            .is_ok(),
        "{d}"
    );
    assert!(d.get_datetime("resume_by").is_ok() && !ended(&d), "{d}");
}

/// A4 — nobody claims: nothing before `resume_by`, then the exit is asked to
/// close its connection, and the row ends by the pod's timer.
#[tokio::test]
async fn a_kept_session_nobody_claims_ends_at_resume_by_and_its_exit_is_asked_to_close() {
    let mut l = live(SHORT, "fr158-a4", false).await;
    settle(&l).await;
    drop_socket(l.client_ws).await;
    assert!(
        next_of(&mut l.exit_ws, TERMINATE, BEFORE_SHORT)
            .await
            .is_none(),
        "nothing before resume_by"
    );
    let end = next_of(&mut l.exit_ws, TERMINATE, WITHIN)
        .await
        .expect("the exit is told at resume_by");
    assert_eq!(told(&end, l.sid), ("server_terminated".into(), true));
    let d = row_when(&l.app, l.sid, ended).await.expect("the row ends");
    assert_eq!(d.get_str("end_source").ok(), Some("timer"), "{d}");
}

/// A5 — the same with the exit away: the client is told after `resume_by`,
/// not before, and is not asked to close anything.
#[tokio::test]
async fn a_kept_session_nobody_claims_ends_at_resume_by_and_its_client_is_told() {
    let mut l = live(SHORT, "fr158-a5", false).await;
    settle(&l).await;
    drop_socket(l.exit_ws).await;
    assert!(
        next_of(&mut l.client_ws, TERMINATE, BEFORE_SHORT)
            .await
            .is_none(),
        "nothing before resume_by"
    );
    let end = next_of(&mut l.client_ws, TERMINATE, WITHIN)
        .await
        .expect("the client is told at resume_by");
    assert_eq!(told(&end, l.sid), ("server_terminated".into(), false));
    let d = row_when(&l.app, l.sid, ended).await.expect("the row ends");
    assert_eq!(d.get_str("end_source").ok(), Some("timer"), "{d}");
}

/// A6 — a detached row past `resume_by` that no pod holds (a pod that died
/// after the detach leaves one): the sweep ends it, once.
#[tokio::test]
async fn the_sweep_ends_a_row_left_past_its_resume_by() {
    let app = pod(WINDOW).await;
    let seeded = app.seed_tenant("fr158-a6").await;
    let sid = ObjectId::new();
    insert(
        &app,
        leftover(
            sid,
            oid(&seeded.tenant_id),
            ObjectId::new(),
            ObjectId::new(),
            Some(past()),
        ),
    )
    .await;
    let swept = roomler_ai_mod_network::tunnel_resume::run_sweep(app.state.network()).await;
    assert_eq!(swept, 1, "the sweep ends the row");
    let d = row(&app, sid).await.expect("the row stays, ended");
    assert!(ended(&d), "{d}");
    assert_eq!(d.get_str("end_source").ok(), Some("sweep"), "{d}");
    assert_eq!(
        roomler_ai_mod_network::tunnel_resume::run_sweep(app.state.network()).await,
        0,
        "a second cycle ends nothing"
    );
}

/// A7 — a device of another org, and one of the same org that is neither
/// half, each claim the session: each is refused with the flag of the role it
/// named, and the session, its row and both halves are left as they were.
#[tokio::test]
async fn a_claim_for_another_orgs_or_another_devices_session_is_refused_and_leaves_it_alone() {
    let mut l = live(WINDOW, "fr158-a7", false).await;
    settle(&l).await;
    let other_org = l.app.seed_tenant("fr158-a7-other").await;
    let stranger = device(&l.app, &other_org, "fr158-a7-stranger").await;
    let mut ws = hello_tunnel(&l.app, &stranger.token, &[VERB], &[(l.sid, "exit")]).await;
    let refused = next_of(&mut ws, TERMINATE, WITHIN)
        .await
        .expect("another org's device is refused");
    assert_eq!(told(&refused, l.sid), ("server_terminated".into(), true));

    let third = device(&l.app, &l.seeded, "fr158-a7-third").await;
    let mut ws = hello_tunnel(&l.app, &third.token, &[VERB], &[(l.sid, "client")]).await;
    let refused = next_of(&mut ws, TERMINATE, WITHIN)
        .await
        .expect("a device that is neither half is refused");
    assert_eq!(told(&refused, l.sid), ("server_terminated".into(), false));

    for ws in [&mut l.client_ws, &mut l.exit_ws] {
        assert!(
            next_of(ws, TERMINATE, QUIET).await.is_none(),
            "the halves hear nothing"
        );
    }
    let d = row(&l.app, l.sid).await.expect("the row stays");
    assert!(!ended(&d) && d.get_i64("attach_seq").ok() == Some(0), "{d}");
    assert!(!half_away(&d, "client") && !half_away(&d, "exit"), "{d}");
}

/// A8 — the client ends the session and the row records that end; the exit's
/// claim is refused and asked to close, and the row stays exactly as it ended.
#[tokio::test]
async fn a_claim_for_an_ended_session_is_refused_and_its_row_stays_as_it_ended() {
    let mut l = live(WINDOW, "fr158-a8", false).await;
    settle(&l).await;
    send(
        &mut l.client_ws,
        json!({ "t": TERMINATE, "session_id": l.sid.to_hex(), "reason": "client_shutdown" }),
    )
    .await;
    read_until(&mut l.exit_ws, TERMINATE)
        .await
        .expect("the exit hears the client's end");
    let before = row_when(&l.app, l.sid, ended)
        .await
        .expect("the client's end is recorded");
    assert_eq!(
        before.get_str("end_source").ok(),
        Some("client"),
        "{before}"
    );
    drop_socket(l.exit_ws).await;
    let mut exit_ws = hello_tunnel(&l.app, &l.exit.token, &[VERB], &[(l.sid, "exit")]).await;
    let refused = next_of(&mut exit_ws, TERMINATE, WITHIN)
        .await
        .expect("the claim is refused");
    assert_eq!(told(&refused, l.sid), ("server_terminated".into(), true));
    tokio::time::sleep(QUIET).await;
    assert_eq!(
        row(&l.app, l.sid).await.as_ref(),
        Some(&before),
        "the row stays as it ended"
    );
}

/// A9 — a row past `resume_by` that no pod holds: the exit's claim is
/// refused, and the row ends at the claim.
#[tokio::test]
async fn a_claim_past_resume_by_is_refused_and_ends_the_row() {
    let app = pod(WINDOW).await;
    scope_all(&app).await;
    let seeded = app.seed_tenant("fr158-a9").await;
    let exit = device(&app, &seeded, "fr158-a9-exit").await;
    let sid = ObjectId::new();
    insert(
        &app,
        leftover(
            sid,
            oid(&seeded.tenant_id),
            ObjectId::new(),
            exit.id,
            Some(past()),
        ),
    )
    .await;
    let mut ws = hello_tunnel(&app, &exit.token, &[VERB], &[(sid, "exit")]).await;
    let refused = next_of(&mut ws, TERMINATE, WITHIN)
        .await
        .expect("the claim is refused");
    assert_eq!(told(&refused, sid), ("server_terminated".into(), true));
    let d = row_when(&app, sid, ended).await.expect("the row ends");
    assert_eq!(d.get_str("end_source").ok(), Some("claim"), "{d}");
}

/// A10 — the client device is removed: its session ends at once, never
/// detached, the exit is asked to close, and the row says why.
#[tokio::test]
async fn a_removed_device_ends_its_kept_sessions_at_once_and_its_exit_is_asked_to_close() {
    let mut l = live(WINDOW, "fr158-a10", false).await;
    settle(&l).await;
    let resp = l
        .app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", l.seeded.tenant_id, l.client.hex),
            &l.seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the removal itself");
    let _ = read_until(&mut l.client_ws, "rc:goodbye").await;
    let _ = l.client_ws.close(None).await;
    let end = next_of(&mut l.exit_ws, TERMINATE, WITHIN)
        .await
        .expect("the exit is told at once");
    assert!(told(&end, l.sid).1, "and asked to close: {end}");
    let d = row_when(&l.app, l.sid, ended).await.expect("the row ends");
    assert_eq!(d.get_str("end_source").ok(), Some("removed"), "{d}");
}

/// A10b (O7 a) — the exit is away when its device is removed: the row ends
/// at once (`removed`), not at `resume_by`, and the client is told.
#[tokio::test]
async fn a_device_removed_while_offline_ends_its_kept_sessions() {
    let mut l = live(WINDOW, "fr158-a10b", false).await;
    settle(&l).await;
    drop_socket(l.exit_ws).await;
    let _ = row_when(&l.app, l.sid, |d| half_away(d, "exit")).await;
    let resp = l
        .app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", l.seeded.tenant_id, l.exit.hex),
            &l.seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the removal itself");
    let end = next_of(&mut l.client_ws, TERMINATE, WITHIN)
        .await
        .expect("the client is told at once");
    assert_eq!(told(&end, l.sid), ("server_terminated".into(), false));
    let d = row_when(&l.app, l.sid, ended).await.expect("the row ends");
    assert_eq!(d.get_str("end_source").ok(), Some("removed"), "{d}");
}

/// The session's close audits (`peer_close`).
async fn close_audits(app: &TestApp, sid: ObjectId) -> u64 {
    app.db
        .collection::<Document>("tunnel_audit")
        .count_documents(doc! { "tunnel_session_id": sid, "kind": "peer_close" })
        .await
        .expect("the audit read")
}

/// A10c — the exit device is removed while its half is attached to this pod
/// and its client is away: the exit is asked to close at once, the row ends
/// (`removed`), and the end is audited once.
#[tokio::test]
async fn a_removed_exit_whose_client_is_away_is_asked_to_close_and_its_end_is_audited_once() {
    let mut l = live(WINDOW, "fr158-a10c", false).await;
    settle(&l).await;
    drop_socket(l.client_ws).await;
    let _ = row_when(&l.app, l.sid, |d| half_away(d, "client")).await;
    let resp = l
        .app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", l.seeded.tenant_id, l.exit.hex),
            &l.seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the removal itself");
    let end = next_of(&mut l.exit_ws, TERMINATE, WITHIN)
        .await
        .expect("the exit is told at once");
    assert_eq!(told(&end, l.sid), ("server_terminated".into(), true));
    let d = row_when(&l.app, l.sid, ended).await.expect("the row ends");
    assert_eq!(d.get_str("end_source").ok(), Some("removed"), "{d}");
    let deadline = Instant::now() + WITHIN;
    while close_audits(&l.app, l.sid).await == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(QUIET).await;
    assert_eq!(
        close_audits(&l.app, l.sid).await,
        1,
        "the end is audited once"
    );
}

/// A11 — at window 0 nothing is announced or recorded, the exit's drop ends
/// the session at once as today, and a claim is refused: as `exit` asked to
/// close, as `client` not.
#[tokio::test]
async fn at_window_zero_nothing_is_announced_or_recorded_and_a_claim_is_refused() {
    let app = pod(0).await;
    scope_all(&app).await;
    let seeded = app.seed_tenant("fr158-a11").await;
    let client = device(&app, &seeded, "fr158-a11-client").await;
    let exit = device(&app, &seeded, "fr158-a11-exit").await;
    let mut client_ws = hello_tunnel(&app, &client.token, &[VERB], &[]).await;
    let mut exit_ws = hello_tunnel(&app, &exit.token, &[VERB], &[]).await;
    for ws in [&mut client_ws, &mut exit_ws] {
        assert!(
            next_of(ws, WINDOW_FRAME, QUIET).await.is_none(),
            "no window at 0"
        );
    }
    wait_agent_online(&app, &seeded, &client.hex).await;
    wait_agent_online(&app, &seeded, &exit.hex).await;
    let (sid, _) = open_live(&mut client_ws, &mut exit_ws, &exit.hex, &["quic-v1"]).await;
    tokio::time::sleep(QUIET).await;
    assert!(row(&app, sid).await.is_none(), "nothing is recorded at 0");
    drop_socket(exit_ws).await;
    let end = next_of(&mut client_ws, TERMINATE, WITHIN)
        .await
        .expect("the exit's drop ends the session at once, as today");
    assert_eq!(told(&end, sid), ("server_terminated".into(), false));

    let mut ws = hello_tunnel(&app, &exit.token, &[VERB], &[(sid, "exit")]).await;
    let refused = next_of(&mut ws, TERMINATE, WITHIN)
        .await
        .expect("a claim as exit is refused");
    assert_eq!(told(&refused, sid), ("server_terminated".into(), true));
    let mut ws = hello_tunnel(&app, &client.token, &[VERB], &[(sid, "client")]).await;
    let refused = next_of(&mut ws, TERMINATE, WITHIN)
        .await
        .expect("a claim as client is refused");
    assert_eq!(told(&refused, sid), ("server_terminated".into(), false));
}

/// A12 — a guard, green on the base by design: a webrtc-dc-v1 session, and a
/// quic-v1 one whose exit lacks the verb, are not kept. No row, and the
/// exit's drop ends each at once.
#[tokio::test]
async fn a_session_outside_the_window_is_not_kept() {
    let app = pod(WINDOW).await;
    scope_all(&app).await;
    let seeded = app.seed_tenant("fr158-a12").await;
    for (case, exit_rpc, transports) in [
        ("webrtc-dc-v1", &[VERB][..], &["webrtc-dc-v1"][..]),
        ("an exit without the verb", &[][..], &["quic-v1"][..]),
    ] {
        let tag = format!("fr158-a12-{}", case.len());
        let client = device(&app, &seeded, &format!("{tag}-client")).await;
        let exit = device(&app, &seeded, &format!("{tag}-exit")).await;
        let mut client_ws = hello_tunnel(&app, &client.token, &[VERB], &[]).await;
        let mut exit_ws = hello_tunnel(&app, &exit.token, exit_rpc, &[]).await;
        wait_agent_online(&app, &seeded, &client.hex).await;
        wait_agent_online(&app, &seeded, &exit.hex).await;
        let (sid, transport) = open_live(&mut client_ws, &mut exit_ws, &exit.hex, transports).await;
        assert_eq!(transport, transports[0], "{case}");
        tokio::time::sleep(QUIET).await;
        assert!(row(&app, sid).await.is_none(), "{case}: not recorded");
        drop_socket(exit_ws).await;
        let end = next_of(&mut client_ws, TERMINATE, WITHIN)
            .await
            .unwrap_or_else(|| panic!("{case}: the exit's drop ends the session at once"));
        assert!(!told(&end, sid).1, "{case}");
        drop_socket(client_ws).await;
    }
}

/// R2 — a hello's claims are answered in the hello, before the read loop,
/// and the time the hello takes is reported: 0, 1 and 8 claims, each of a
/// session with no record. The read loop's start is read as its answer to a
/// frame sent right after the hello, an open to a device that does not exist
/// (`agent_not_found`); the socket is read only once the hello's lifecycles
/// are done. That answer goes out on the connection's one outbound queue,
/// behind the claims' answers, so the order holds on any runtime.
#[tokio::test]
async fn a_hellos_claims_are_answered_in_the_hello_and_its_added_time_is_reported() {
    let app = pod(WINDOW).await;
    scope_all(&app).await;
    let seeded = app.seed_tenant("fr158-r2").await;
    let dev = device(&app, &seeded, "fr158-r2-device").await;
    for n in [0usize, 1, 8] {
        let sids: Vec<ObjectId> = (0..n).map(|_| ObjectId::new()).collect();
        let kept: Vec<(ObjectId, &str)> = sids.iter().map(|s| (*s, "exit")).collect();
        let asked = Instant::now();
        let mut ws = hello_tunnel(&app, &dev.token, &[VERB], &kept).await;
        send(
            &mut ws,
            json!({
                "t": "rc:tunnel.open", "agent_id": ObjectId::new().to_hex(),
                "transport": "quic-v1",
            }),
        )
        .await;
        // The read loop's first answer: when, and how many claims were
        // answered by then.
        let (mut answered, mut last_answer, mut read_loop) = (Vec::new(), None, None);
        let deadline = Instant::now() + WITHIN;
        while Instant::now() < deadline && (answered.len() < n || read_loop.is_none()) {
            match tokio::time::timeout(Duration::from_millis(200), ws.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    let Ok(f) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    if f["t"] == "rc:error" && f["code"] == "agent_not_found" {
                        if read_loop.is_none() {
                            read_loop = Some((asked.elapsed(), answered.len()));
                        }
                    } else if f["t"] == TERMINATE
                        && let Some(sid) = sids.iter().find(|s| f["session_id"] == s.to_hex())
                        && !answered.contains(sid)
                    {
                        assert_eq!(told(&f, *sid), ("server_terminated".into(), true));
                        answered.push(*sid);
                        last_answer = Some(asked.elapsed());
                    }
                }
                Ok(Some(Ok(_))) | Err(_) => continue,
                Ok(Some(Err(_))) | Ok(None) => break,
            }
        }
        eprintln!(
            "R2: a hello with {n} tunnel claims: {} answered, the last at {:?}, the read loop's first answer at {:?}",
            answered.len(),
            last_answer,
            read_loop.map(|(at, _)| at)
        );
        assert_eq!(answered.len(), n, "every claim is answered");
        let (_, before) = read_loop.expect("the read loop answers");
        assert_eq!(before, n, "the claims are answered before the read loop");
        drop_socket(ws).await;
    }
}

// ─── B1–B8 (P2b) ─────────────────────────────────────────────────────────

const RESUMED: &str = "rc:tunnel.resumed";
const FORWARD: &str = "rc:tunnel.tcp.forward";
const REJECT: &str = "rc:tunnel.tcp.reject";

/// Two pods over one database and one Redis, each with the tunnel window
/// `window`.
async fn pods(window: u64) -> (TestApp, TestApp) {
    TestApp::spawn_pair(move |s| {
        s.rc.tunnel_resume_secs = window;
        s.rc.presence_batch_ms = 50;
    })
    .await
}

/// The policy the forward cells run under (`live_quic_forward`'s): any
/// principal may reach any loopback port on any device of the org. Its id.
async fn allow_loopback(app: &TestApp, seeded: &SeededTenant) -> String {
    let created: Value = app
        .auth_post(
            &format!("/api/tenant/{}/tunnel-policy", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .json(&json!({
            "name": "allow-loopback",
            "subjects": [{ "kind": "all_users" }],
            "targets": [{ "kind": "all_agents" }],
            "allowlist": [{
                "host_pattern": { "kind": "cidr", "value": "127.0.0.0/8" },
                "port_range": { "low": 1, "high": 65535 }
            }],
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    created["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the policy is created: {created}"))
        .to_string()
}

/// How long a hello's claims and its read loop's first answer may take: the
/// claims' deadline and grace, then [`WITHIN`].
const CLAIMED_WITHIN: Duration = Duration::from_secs(
    roomler_ai_mod_network::tunnel_resume::CLAIM_DEADLINE.as_secs()
        + roomler_ai_mod_network::tunnel_resume::ANSWER_GRACE.as_secs()
        + WITHIN.as_secs(),
);

/// How many hellos a cell gives a claim whose refusal wrote nothing.
const CLAIM_TRIES: usize = 3;

/// The device's hello on `app`, claiming `kept`, read up to R2's marker: the
/// device then asks for an open of a device that does not exist, and the read
/// loop's answer (`rc:error` `agent_not_found`) goes out on the connection's
/// one outbound queue behind the claims' answers. Every frame read before
/// that answer, in order; each claim's answer is among them.
async fn claim(app: &TestApp, token: &str, kept: &[(ObjectId, &str)]) -> (Ws, Vec<Value>) {
    let mut ws = hello_tunnel(app, token, &[VERB], kept).await;
    send(
        &mut ws,
        json!({
            "t": "rc:tunnel.open", "agent_id": ObjectId::new().to_hex(),
            "transport": "quic-v1",
        }),
    )
    .await;
    let mut frames = Vec::new();
    let deadline = Instant::now() + CLAIMED_WITHIN;
    loop {
        assert!(
            Instant::now() < deadline,
            "the read loop answers within {CLAIMED_WITHIN:?}: {frames:?}"
        );
        let Ok(Some(Ok(Message::Text(text)))) =
            tokio::time::timeout(Duration::from_millis(200), ws.next()).await
        else {
            continue;
        };
        let Ok(f) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if f["t"] == "rc:error" && f["code"] == "agent_not_found" {
            break;
        }
        frames.push(f);
    }
    for (sid, _) in kept {
        let _ = answer_of(&frames, *sid);
    }
    (ws, frames)
}

/// The row's number and whether it ended: what a refusal that wrote nothing
/// leaves as it was.
async fn written(app: &TestApp, sid: ObjectId) -> (Option<i64>, bool) {
    row(app, sid)
        .await
        .map_or((None, false), |d| (seq_of(&d), ended(&d)))
}

/// The device's claim of `sid` as `role`, on a new hello each time its refusal
/// wrote nothing (a fact the claim reads within its bound, the device's
/// presence among them, was not read in time: R3), until it resumes. The
/// connection whose claim resumed, and its frames.
async fn claim_resumed(app: &TestApp, token: &str, sid: ObjectId, role: &str) -> (Ws, Vec<Value>) {
    for _ in 1..CLAIM_TRIES {
        let before = written(app, sid).await;
        let (ws, frames) = claim(app, token, &[(sid, role)]).await;
        if answer_of(&frames, sid)["t"] == RESUMED {
            return (ws, frames);
        }
        assert_eq!(
            written(app, sid).await,
            before,
            "a refusal that resumes nothing writes nothing: {frames:?}"
        );
        drop_socket(ws).await;
    }
    claim(app, token, &[(sid, role)]).await
}

/// The device's claim of `sid` as `role`, on a new hello each time its refusal
/// wrote nothing, until the refusal ends the row. The refusal's frames and the
/// ended row.
async fn claim_refused_and_ended(
    app: &TestApp,
    token: &str,
    sid: ObjectId,
    role: &str,
) -> (Vec<Value>, Document) {
    for n in 1..=CLAIM_TRIES {
        let (ws, frames) = claim(app, token, &[(sid, role)]).await;
        let refused = answer_of(&frames, sid);
        assert_eq!(refused["t"], TERMINATE, "refused: {refused}");
        if let Some(d) = row(app, sid).await.filter(ended) {
            return (frames, d);
        }
        assert!(
            n < CLAIM_TRIES,
            "a refusal that ends the row within {CLAIM_TRIES} hellos: {frames:?}"
        );
        drop_socket(ws).await;
    }
    unreachable!("the loop returns or fails")
}

/// The answer to the claim of `sid` among `frames`: its `rc:tunnel.resumed`
/// or its `rc:tunnel.terminate`.
fn answer_of(frames: &[Value], sid: ObjectId) -> &Value {
    frames
        .iter()
        .find(|f| (f["t"] == RESUMED || f["t"] == TERMINATE) && f["session_id"] == sid.to_hex())
        .unwrap_or_else(|| {
            panic!("the claim of {sid} is answered before the read loop: {frames:?}")
        })
}

/// Every frame on `ws` for `within`.
async fn frames_for(ws: &mut Ws, within: Duration) -> Vec<Value> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout_at(deadline, ws.next()).await
        else {
            continue;
        };
        if let Ok(f) = serde_json::from_str::<Value>(&text) {
            out.push(f);
        }
    }
    out
}

fn tcp_request(sid: ObjectId, flow: u32) -> Value {
    json!({
        "t": "rc:tunnel.tcp.request", "session_id": sid.to_hex(), "flow_id": flow,
        "dst_host": "127.0.0.1", "dst_port": 9000,
    })
}

/// R5 — the exit answers the forward of `flow`, and its answer reaches the
/// client.
async fn exit_answer_reaches_client(exit: &mut Ws, client: &mut Ws, sid: ObjectId, flow: u32) {
    send(
        exit,
        json!({
            "t": "rc:tunnel.tcp.accept", "session_id": sid.to_hex(), "flow_id": flow,
            "dc_index": 1,
        }),
    )
    .await;
    let accepted = next_of(client, "rc:tunnel.tcp.accept", WITHIN)
        .await
        .expect("the exit's answer reaches the client");
    assert_eq!(accepted["session_id"], sid.to_hex(), "{accepted}");
    assert_eq!(accepted["flow_id"], json!(flow), "{accepted}");
}

/// A forward the client asks for reaches the exit, and the exit's answer
/// reaches the client.
async fn forward_and_answer(client: &mut Ws, exit: &mut Ws, sid: ObjectId, flow: u32) {
    send(client, tcp_request(sid, flow)).await;
    let fwd = next_of(exit, FORWARD, WITHIN)
        .await
        .expect("the forward reaches the exit");
    assert_eq!(fwd["session_id"], sid.to_hex(), "{fwd}");
    assert_eq!(fwd["flow_id"], json!(flow), "{fwd}");
    exit_answer_reaches_client(exit, client, sid, flow).await;
}

fn seq_of(d: &Document) -> Option<i64> {
    match d.get("attach_seq") {
        Some(Bson::Int64(n)) => Some(*n),
        Some(Bson::Int32(n)) => Some(i64::from(*n)),
        _ => None,
    }
}

fn pod_of(d: &Document, half: &str) -> String {
    d.get_document(half)
        .ok()
        .and_then(|h| h.get_str("pod").ok())
        .unwrap_or_default()
        .to_string()
}

fn has_resume_by(d: &Document) -> bool {
    matches!(d.get("resume_by"), Some(Bson::DateTime(_)))
}

/// B1 — both devices' sockets drop with pod 1, and both hello on pod 2
/// claiming the session, the client first: each hears `rc:tunnel.resumed`
/// in its hello, before its read loop; the row is at `attach_seq` 2 with no
/// `resume_by` and both halves on pod 2; and a new forward reaches the exit,
/// whose answer reaches the client.
#[tokio::test]
async fn a_session_whose_halves_drop_with_their_pod_is_claimed_on_the_other_and_forwards_again() {
    let (pod1, pod2) = pods(WINDOW).await;
    let l = live_on(pod1, "fr158-b1", false).await;
    allow_loopback(&l.app, &l.seeded).await;
    settle(&l).await;
    let first = pod_of(&row(&l.app, l.sid).await.expect("the row"), "exit");
    drop_socket(l.client_ws).await;
    drop_socket(l.exit_ws).await;
    row_when(&l.app, l.sid, |d| {
        half_away(d, "client") && half_away(d, "exit")
    })
    .await
    .expect("both halves detached");

    let (mut client_ws, frames) = claim_resumed(&pod2, &l.client.token, l.sid, "client").await;
    let answer = answer_of(&frames, l.sid);
    assert_eq!(answer["t"], RESUMED, "the client's claim resumes: {answer}");
    let (mut exit_ws, frames) = claim_resumed(&pod2, &l.exit.token, l.sid, "exit").await;
    let answer = answer_of(&frames, l.sid);
    assert_eq!(answer["t"], RESUMED, "the exit's claim resumes: {answer}");

    let d = row_when(&pod2, l.sid, |d| seq_of(d) == Some(2))
        .await
        .expect("the row is at attach_seq 2");
    assert!(!has_resume_by(&d) && !ended(&d), "whole again: {d}");
    assert!(!half_away(&d, "client") && !half_away(&d, "exit"), "{d}");
    assert_eq!(pod_of(&d, "client"), pod_of(&d, "exit"), "one pod: {d}");
    assert_ne!(pod_of(&d, "exit"), first, "the other pod: {d}");
    forward_and_answer(&mut client_ws, &mut exit_ws, l.sid, 1).await;
}

/// B2 — the exit's socket drops; a forward the client asks for meanwhile is
/// neither refused nor relayed while the exit is away; the exit's claim is
/// answered `rc:tunnel.resumed`, the held request then reaches the exit, and
/// the exit's answer reaches the client.
#[tokio::test]
async fn a_forward_while_the_exit_is_away_waits_for_its_claim_and_then_reaches_it() {
    let mut l = live(WINDOW, "fr158-b2", false).await;
    allow_loopback(&l.app, &l.seeded).await;
    settle(&l).await;
    drop_socket(l.exit_ws).await;
    row_when(&l.app, l.sid, |d| half_away(d, "exit"))
        .await
        .expect("the exit's half is detached");
    send(&mut l.client_ws, tcp_request(l.sid, 7)).await;
    held_once(&l.app, l.sid).await;
    let meanwhile = frames_for(&mut l.client_ws, QUIET).await;
    assert!(
        !meanwhile
            .iter()
            .any(|f| f["t"] == REJECT || f["t"] == TERMINATE),
        "the request waits, unrefused, while the exit is away: {meanwhile:?}"
    );

    let (mut exit_ws, frames) = claim_resumed(&l.app, &l.exit.token, l.sid, "exit").await;
    let resumed = frames
        .iter()
        .position(|f| f["t"] == RESUMED && f["session_id"] == l.sid.to_hex());
    assert!(resumed.is_some(), "the exit's claim resumes: {frames:?}");
    let fwd = match frames.iter().position(|f| f["t"] == FORWARD) {
        Some(at) => {
            assert!(
                at > resumed.unwrap(),
                "the claim's answer first: {frames:?}"
            );
            frames[at].clone()
        }
        None => next_of(&mut exit_ws, FORWARD, WITHIN)
            .await
            .expect("the held request reaches the exit"),
    };
    assert_eq!(fwd["session_id"], l.sid.to_hex(), "{fwd}");
    assert_eq!(fwd["flow_id"], json!(7), "{fwd}");
    exit_answer_reaches_client(&mut exit_ws, &mut l.client_ws, l.sid, 7).await;
}

/// The pod's entry for `sid` once it holds one forward request while its
/// exit is away, within [`WITHIN`].
async fn held_once(app: &TestApp, sid: ObjectId) {
    let deadline = Instant::now() + WITHIN;
    loop {
        let held = app.state.network().tunnel_kept.get(&sid).map(|k| {
            assert_eq!(k.exit.conn, None, "the exit is away");
            k.held.len()
        });
        if held == Some(1) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the request is held within {WITHIN:?}: {held:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// B3's window: long enough that the request is held, and seen held, well
/// before `resume_by`.
const B3_WINDOW: u64 = 6;

/// B3 — the exit never comes back (window 6 s): a forward the client asks for
/// while it is away is held, and neither refused nor relayed before
/// `resume_by`; then the client hears the session's end, and after it the
/// request's refusal as a missing session.
#[tokio::test]
async fn a_forward_while_the_exit_is_away_is_refused_once_the_session_ends() {
    let mut l = live(B3_WINDOW, "fr158-b3", false).await;
    allow_loopback(&l.app, &l.seeded).await;
    settle(&l).await;
    drop_socket(l.exit_ws).await;
    let d = row_when(&l.app, l.sid, |d| half_away(d, "exit"))
        .await
        .expect("the exit's half is detached");
    send(&mut l.client_ws, tcp_request(l.sid, 3)).await;
    held_once(&l.app, l.sid).await;
    let left = ms(&d, "resume_by") - now_ms() - 300;
    assert!(
        left > 0,
        "the request is held before resume_by, {left} ms ahead"
    );
    let early = frames_for(&mut l.client_ws, Duration::from_millis(left.unsigned_abs())).await;
    assert!(
        !early
            .iter()
            .any(|f| f["t"] == REJECT || f["t"] == TERMINATE),
        "nothing before resume_by: {early:?}"
    );
    let mut after = Vec::new();
    let deadline = Instant::now() + WITHIN;
    while Instant::now() < deadline && !after.iter().any(|f: &Value| f["t"] == REJECT) {
        after.extend(frames_for(&mut l.client_ws, Duration::from_millis(200)).await);
    }
    let end = after
        .iter()
        .position(|f| f["t"] == TERMINATE)
        .unwrap_or_else(|| panic!("the client hears the end: {after:?}"));
    let refused = after
        .iter()
        .position(|f| f["t"] == REJECT)
        .unwrap_or_else(|| panic!("and the request's refusal: {after:?}"));
    assert!(end < refused, "the end first, then the refusal: {after:?}");
    assert_eq!(
        told(&after[end], l.sid),
        ("server_terminated".into(), false)
    );
    assert_eq!(after[refused]["flow_id"], json!(3), "{after:?}");
    assert_eq!(
        after[refused]["reason"], REJECT_REASON_NO_SESSION,
        "{after:?}"
    );
}

/// #4749 — the exit's socket drops, and a forward the client device asks for
/// meanwhile is held. Then the server ends the client's connection, untold,
/// its row left live, so the exit's claim, which reads both devices' rows,
/// resumes. The held request, replayed through the whole forward path, meets
/// the gate's origin check: the client is refused `acl_denied` with `origin
/// refused`, and the exit hears no forward.
#[tokio::test]
async fn a_held_forward_from_an_origin_the_server_ended_is_refused_when_replayed() {
    use roomler_ai_mod_fleet::hub::KickOutcome;

    let mut l = live(WINDOW, "w4749-replay", false).await;
    allow_loopback(&l.app, &l.seeded).await;
    settle(&l).await;
    drop_socket(l.exit_ws).await;
    row_when(&l.app, l.sid, |d| half_away(d, "exit"))
        .await
        .expect("the exit's half is detached");
    send(&mut l.client_ws, tcp_request(l.sid, 5)).await;
    held_once(&l.app, l.sid).await;

    let kicked = l
        .app
        .state
        .fleet()
        .rc_hub
        .kick_removed_agent(l.client.id, false);
    assert_eq!(
        kicked,
        KickOutcome::NotTold,
        "the server ends the client's connection"
    );

    let (mut exit_ws, frames) = claim_resumed(&l.app, &l.exit.token, l.sid, "exit").await;
    let answer = answer_of(&frames, l.sid);
    assert_eq!(answer["t"], RESUMED, "the exit's claim resumes: {answer}");
    let refused = next_of(&mut l.client_ws, REJECT, WITHIN)
        .await
        .expect("the replayed request is refused");
    assert_eq!(refused["session_id"], l.sid.to_hex(), "{refused}");
    assert_eq!(refused["flow_id"], json!(5), "{refused}");
    assert_eq!(refused["kind"], "acl_denied", "{refused}");
    assert!(
        refused["reason"]
            .as_str()
            .is_some_and(|r| r.starts_with(REJECT_REASON_ORIGIN_REFUSED)),
        "refused for its origin: {refused}"
    );
    let after = frames_for(&mut exit_ws, QUIET).await;
    assert!(
        !frames.iter().chain(&after).any(|f| f["t"] == FORWARD),
        "the exit hears no forward: {frames:?} then {after:?}"
    );
}

/// B4 — while the exit's org admits the session, the exit's claim resumes;
/// once the only policy is deleted, the exit's next claim is refused and asked
/// to close, the client is told (and not asked to close), and the row ends at
/// the claim.
#[tokio::test]
async fn a_claim_the_policy_no_longer_admits_is_refused_and_the_other_half_is_told() {
    let mut l = live(WINDOW, "fr158-b4", false).await;
    let policy = allow_loopback(&l.app, &l.seeded).await;
    settle(&l).await;
    drop_socket(l.exit_ws).await;
    row_when(&l.app, l.sid, |d| half_away(d, "exit"))
        .await
        .expect("the exit's half is detached");
    let (exit_ws, frames) = claim_resumed(&l.app, &l.exit.token, l.sid, "exit").await;
    let answer = answer_of(&frames, l.sid);
    assert_eq!(answer["t"], RESUMED, "admitted, it resumes: {answer}");
    drop_socket(exit_ws).await;
    row_when(&l.app, l.sid, |d| {
        half_away(d, "exit") && seq_of(d) == Some(1)
    })
    .await
    .expect("the exit's half is detached again, at 1");

    let resp = l
        .app
        .auth_delete(
            &format!("/api/tenant/{}/tunnel-policy/{policy}", l.seeded.tenant_id),
            &l.seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "the policy's delete: {}",
        resp.status()
    );
    let (frames, d) = claim_refused_and_ended(&l.app, &l.exit.token, l.sid, "exit").await;
    assert_eq!(
        told(answer_of(&frames, l.sid), l.sid),
        ("server_terminated".into(), true),
        "refused, and asked to close"
    );
    let end = next_of(&mut l.client_ws, TERMINATE, WITHIN)
        .await
        .expect("the client is told");
    assert_eq!(told(&end, l.sid), ("server_terminated".into(), false));
    assert_eq!(d.get_str("end_source").ok(), Some("claim"), "{d}");
}

/// B5 — both devices' sockets drop with pod 1; the exit's claim on pod 2
/// resumes, waiting for its client; the exit drops again, and the client
/// device is removed during the gap (its row as the removal leaves it, before
/// any end of its sessions); the exit's next claim is refused, asked to close,
/// and the row ends at the claim.
#[tokio::test]
async fn a_claim_whose_other_device_was_removed_during_the_gap_is_refused() {
    let (pod1, pod2) = pods(WINDOW).await;
    let l = live_on(pod1, "fr158-b5", false).await;
    allow_loopback(&l.app, &l.seeded).await;
    settle(&l).await;
    drop_socket(l.client_ws).await;
    drop_socket(l.exit_ws).await;
    row_when(&l.app, l.sid, |d| {
        half_away(d, "client") && half_away(d, "exit")
    })
    .await
    .expect("both halves detached");
    let (exit_ws, frames) = claim_resumed(&pod2, &l.exit.token, l.sid, "exit").await;
    let answer = answer_of(&frames, l.sid);
    assert_eq!(
        answer["t"], RESUMED,
        "it resumes, waiting for its client: {answer}"
    );
    let d = row_when(&pod2, l.sid, |d| seq_of(d) == Some(1))
        .await
        .expect("the row at 1");
    assert!(
        has_resume_by(&d),
        "its client is away: the wait is bounded: {d}"
    );
    drop_socket(exit_ws).await;
    row_when(&pod2, l.sid, |d| half_away(d, "exit"))
        .await
        .expect("the exit's half is detached again");

    pod2.db
        .collection::<Document>("agents")
        .update_one(
            doc! { "_id": l.client.id },
            doc! { "$set": { "deleted_at": DateTime::now() } },
        )
        .await
        .expect("the client device removed");
    let (frames, d) = claim_refused_and_ended(&pod2, &l.exit.token, l.sid, "exit").await;
    assert_eq!(
        told(answer_of(&frames, l.sid), l.sid),
        ("server_terminated".into(), true),
        "refused, and asked to close"
    );
    assert_eq!(d.get_str("end_source").ok(), Some("claim"), "{d}");
}

/// B6 — the exit's socket to pod 1 stays open while the exit hellos on pod 2
/// claiming the session: it resumes at `attach_seq` 1 with the exit's half on
/// pod 2. When pod 1's socket then drops, its late write loses: the row keeps
/// `attach_seq` 1, the exit's connection and no exit `detached_at`, and the
/// client on pod 1 hears no end.
#[tokio::test]
async fn a_claim_on_the_other_pod_survives_the_first_pods_late_detach() {
    let (pod1, pod2) = pods(WINDOW).await;
    let mut l = live_on(pod1, "fr158-b6", false).await;
    allow_loopback(&l.app, &l.seeded).await;
    settle(&l).await;
    let (_exit2, frames) = claim_resumed(&pod2, &l.exit.token, l.sid, "exit").await;
    let answer = answer_of(&frames, l.sid);
    assert_eq!(answer["t"], RESUMED, "the claim on pod 2 resumes: {answer}");
    let claimed = row_when(&pod2, l.sid, |d| seq_of(d) == Some(1))
        .await
        .expect("the row at attach_seq 1");
    let exit_conn = claimed
        .get_document("exit")
        .ok()
        .and_then(|h| h.get_str("conn").ok())
        .map(str::to_string)
        .unwrap_or_else(|| panic!("the exit's half is attached: {claimed}"));

    drop_socket(l.exit_ws).await;
    // Pod 1's late detach has run once its entry has the exit away and the
    // number its lost write read back.
    let deadline = Instant::now() + WITHIN;
    loop {
        let late = l
            .app
            .state
            .network()
            .tunnel_kept
            .get(&l.sid)
            .map(|k| (k.exit.conn.clone(), k.seq));
        if late == Some((None, 1)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "pod 1's late detach runs within {WITHIN:?}: {late:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        next_of(&mut l.client_ws, TERMINATE, QUIET).await.is_none(),
        "the client hears no end from pod 1's drop"
    );
    let d = row(&pod2, l.sid).await.expect("the row");
    assert_eq!(seq_of(&d), Some(1), "{d}");
    let exit = d.get_document("exit").unwrap();
    assert_eq!(exit.get_str("conn").ok(), Some(exit_conn.as_str()), "{d}");
    assert!(
        matches!(exit.get("detached_at"), None | Some(Bson::Null)),
        "the late detach did not touch the claimed half: {d}"
    );
    assert!(!ended(&d), "{d}");
}

/// B7 — a row a dead pod left attached, naming the exit, that the exit's
/// hello does not claim ends at the hello's registration (`registration`); a
/// row the same hello claims is resumed, and the registration leaves it open.
#[tokio::test]
async fn a_session_the_devices_hello_does_not_claim_ends_at_its_registration() {
    let app = pod(WINDOW).await;
    scope_all(&app).await;
    let seeded = app.seed_tenant("fr158-b7").await;
    allow_loopback(&app, &seeded).await;
    let exit = device(&app, &seeded, "fr158-b7-exit").await;
    let client = device(&app, &seeded, "fr158-b7-client").await;
    let tenant = oid(&seeded.tenant_id);
    let (unclaimed, claimed) = (ObjectId::new(), ObjectId::new());
    insert(&app, leftover(unclaimed, tenant, client.id, exit.id, None)).await;
    insert(&app, leftover(claimed, tenant, client.id, exit.id, None)).await;
    // The registration read reads the device's presence first, within its
    // bound: one not read in time reads nothing, and the device's next hello
    // reads again. Each hello's claim resumes the claimed row once more.
    let mut resumed = 0;
    let (_ws, d) = loop {
        let (ws, frames) = claim_resumed(&app, &exit.token, claimed, "exit").await;
        let answer = answer_of(&frames, claimed);
        assert_eq!(answer["t"], RESUMED, "the claimed row resumes: {answer}");
        resumed += 1;
        if let Some(d) = row_when(&app, unclaimed, ended).await {
            break (ws, d);
        }
        assert!(
            resumed < CLAIM_TRIES,
            "the row the hello does not claim ends within {CLAIM_TRIES} hellos"
        );
        drop_socket(ws).await;
        row_when(&app, claimed, |d| half_away(d, "exit"))
            .await
            .expect("the claimed row's exit half is detached again");
    };
    assert_eq!(d.get_str("end_source").ok(), Some("registration"), "{d}");
    let d = row(&app, claimed).await.expect("the claimed row");
    assert!(
        !ended(&d) && seq_of(&d) == i64::try_from(resumed).ok(),
        "{d}"
    );
}

/// B8 — the exit's device ends a kept session while its half is away: back
/// on a connection that holds no tunnel window (it advertises no
/// `tunnel-resume`), it sends its own `rc:tunnel.terminate`. The attached
/// client hears that end (not asked to close anything), and the row records
/// it (`exit`).
#[tokio::test]
async fn an_exits_end_of_a_kept_session_reaches_its_attached_client() {
    let mut l = live(WINDOW, "fr158-b8", false).await;
    settle(&l).await;
    drop_socket(l.exit_ws).await;
    row_when(&l.app, l.sid, |d| half_away(d, "exit"))
        .await
        .expect("the exit's half is detached");
    let mut exit_ws = hello_tunnel(&l.app, &l.exit.token, &[], &[]).await;
    send(
        &mut exit_ws,
        json!({ "t": TERMINATE, "session_id": l.sid.to_hex(), "reason": "idle_timeout" }),
    )
    .await;
    let end = next_of(&mut l.client_ws, TERMINATE, WITHIN)
        .await
        .expect("the client hears the exit's end");
    assert_eq!(told(&end, l.sid), ("idle_timeout".into(), false));
    let d = row_when(&l.app, l.sid, ended).await.expect("the row ends");
    assert_eq!(d.get_str("end_source").ok(), Some("exit"), "{d}");
}
