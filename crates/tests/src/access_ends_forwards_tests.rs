// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 P2 — a tunnel forward's live flows end when the forward gate would
//! not admit them: at a removal from the org and at a change of roles, on the
//! pod that holds the flow, and at that pod's re-check. The flow's exit, and a
//! device that originated it, are each sent `rc:tunnel.tcp.end` /
//! `rc:tunnel.udp.end` naming the flow when their connection advertises
//! `tunnel-flow-end`; a device that does not is sent nothing. A flow another
//! grant still admits goes on.
//!
//! The devices are RAW agent sockets in every cell but one: what these lock
//! is what the server sends, for TCP and UDP flows of webrtc-dc-v1 and quic-v1
//! sessions. What a device does with an end is the agent's own cells'. One
//! cell runs both devices' real signalling loops, with a quic-v1 forward to an
//! echo server, and reads the connections themselves.
//!
//! The cells read the passes a pod has finished, the flow ends it sent and the
//! flows it records through its counting seams (`SshAccessPasses`,
//! `NetworkState::tunnel_flows`). A step of a cell's setup that queues a pass
//! (the origin's hand-over, a role given) is waited out before the cell goes
//! on, so a pass the cell reads after its change started after it, and a
//! count that grows at every pass is read against the passes that ran. The
//! cell that needs two pods prints "skipping: no Redis available" and returns
//! when the harness has no Redis.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use roomler_ai_mod_network::access::SshAccessPasses;
use roomlerd::tunnel::client_mgr::TunnelClientHub;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio_tungstenite::connect_async;
use tunnel_core::transport::webrtc_dc::Gather;

use crate::access_ends_on_devices_tests::held_for;
use crate::access_ends_ssh_tests::{frames, reaches};
use crate::access_ends_with_membership_tests::{hand_device, hold_role, remove, role_with};
use crate::fixtures::seed::{SeededTenant, SeededUser};
use crate::fixtures::test_app::TestApp;
use crate::rc_cross_pod_hangup_tests::seen_from;
use crate::rc_resume_claim_tests::{Ws, hello_frame, oid, urlencode};
use crate::rc_resume_rejoin_tests::wait_bus;
use crate::tunnel_policy_permission_tests::{
    frame_for_flow, owner_creates, person_with_role, send,
};
use crate::tunnel_role_subject_tests::{assert_acl_denied, grant};
use crate::tunnel_survival_tests::{dial_forward, echo, echo_server};
use crate::tunnel_tests::{
    enrol_agent_lib, enroll_agent, free_local_port, read_until, spawn_origin_signaling,
    wait_agent_online,
};

/// FR-163's bound on an end at a change.
const ENDS_WITHIN: Duration = Duration::from_secs(10);
/// What a device that ends a flow at the server's word says…
pub(crate) const WORD: &[&str] = &["tunnel-flow-end"];
/// …and what a device before it says.
const NO_WORD: &[&str] = &[];
/// A re-check period no cell reaches, so every pass a cell reads is one a
/// change asked for.
pub(crate) const NO_RECHECK_SECS: u64 = 600;
/// The port the grant naming the holder admits…
pub(crate) const HOLDER_PORT: u16 = 9000;
/// …and the port the grant naming the origin device admits.
const DEVICE_PORT: u16 = 9001;
const TRANSPORTS: [&str; 2] = ["webrtc-dc-v1", "quic-v1"];

/// The passes `app` has finished, by kind, and the flow ends they sent.
fn passes(app: &TestApp) -> &SshAccessPasses {
    &app.state.network().ssh_access.passes
}

/// How many passes of any kind `app` has finished: those a change queued (a
/// removal's, an org's), those another pod asked for, and its re-checks.
fn every_pass(app: &TestApp) -> u64 {
    let p = passes(app);
    [&p.member, &p.org, &p.asked, &p.recheck]
        .into_iter()
        .map(|n| n.load(Ordering::SeqCst))
        .sum()
}

/// How many flows `app` records.
fn recorded(app: &TestApp) -> usize {
    app.state.network().tunnel_flows.len()
}

/// One pod with the switch `ends`, re-checking at a period no cell reaches.
async fn pod(ends: bool) -> TestApp {
    TestApp::spawn_with_settings(move |s| {
        s.rc.device_access_ends = ends;
        s.rc.access_recheck_secs = NO_RECHECK_SECS;
        s.rc.presence_batch_ms = 50;
    })
    .await
}

/// A device's control socket, its hello advertising `rpc`.
pub(crate) async fn connect_device(app: &TestApp, token: &str, rpc: &[&str]) -> Ws {
    let url = format!("ws://{}/ws?token={}&role=agent", app.addr, urlencode(token));
    let (mut ws, _) = connect_async(&url).await.expect("agent ws");
    send(&mut ws, hello_frame(rpc, &[], 4)).await;
    ws
}

/// An org, its holder (a member), its exit, and the holder's device that
/// forwards through the exit (the origin), with a grant naming the origin
/// device at [`DEVICE_PORT`]. Each device's hello advertises its `rpc`. The
/// grant on the holder's side is each cell's.
struct Forwards {
    seeded: SeededTenant,
    holder: SeededUser,
    exit_id: String,
    exit: Ws,
    origin: Ws,
}

async fn forwards(app: &TestApp, tag: &str, origin_rpc: &[&str], exit_rpc: &[&str]) -> Forwards {
    let seeded = app.seed_tenant(tag).await;
    let holder = person_with_role(app, &seeded, "holder", "member").await;
    let (exit_id, exit_token) = enroll_agent(app, &seeded, &format!("{tag}-exit"), "exit").await;
    let exit = connect_device(app, &exit_token, exit_rpc).await;
    wait_agent_online(app, &seeded, &exit_id).await;
    let (origin_id, origin_token) =
        enroll_agent(app, &seeded, &format!("{tag}-origin"), "origin").await;
    let device = json!([{ "kind": "agent_id", "id": origin_id }]);
    owner_creates(
        app,
        &seeded,
        grant("the origin device", device, DEVICE_PORT),
    )
    .await;
    // The origin is the holder's device. Its owner is read when its socket
    // connects, so the hand-over comes first. A hand-over changes who the
    // device admits, so with the switch on it queues the org's pass: that pass
    // is waited out here, before any flow is recorded.
    let handed = passes(app).org.load(Ordering::SeqCst);
    hand_device(app, &seeded, oid(&origin_id), &holder.id).await;
    if app.settings.rc.device_access_ends {
        reaches(
            || passes(app).org.load(Ordering::SeqCst),
            handed + 1,
            "the hand-over's pass",
        )
        .await;
    }
    let origin = connect_device(app, &origin_token, origin_rpc).await;
    wait_agent_online(app, &seeded, &origin_id).await;
    Forwards {
        seeded,
        holder,
        exit_id,
        exit,
        origin,
    }
}

/// A grant naming the holder, at [`HOLDER_PORT`].
pub(crate) fn names_holder(holder: &SeededUser) -> Value {
    let person = json!([{ "kind": "user_id", "id": holder.id }]);
    grant("the holder", person, HOLDER_PORT)
}

/// A session from the origin to the exit on `transport`, live: on quic-v1
/// the exit answers its setup. Its id.
async fn open(f: &mut Forwards, transport: &str) -> String {
    let hello = json!({
        "t": "rc:tunnel.hello", "role": "client", "version": "0.4.208",
        "supported_transports": [transport],
    });
    send(&mut f.origin, hello).await;
    let open = json!({ "t": "rc:tunnel.open", "agent_id": f.exit_id, "transport": transport });
    send(&mut f.origin, open).await;
    let opened = read_until(&mut f.origin, "rc:tunnel.opened")
        .await
        .expect("the session opens");
    assert_eq!(opened["transport"], transport, "{opened}");
    let sid = opened["session_id"]
        .as_str()
        .expect("the session's id")
        .to_string();
    if transport == "quic-v1" {
        read_until(&mut f.exit, "rc:tunnel.quic.setup")
            .await
            .expect("the exit is told to set up");
        let ready = json!({
            "t": "rc:tunnel.quic.ready", "session_id": sid,
            "cert_fingerprint": "00".repeat(32), "addrs": ["127.0.0.1:4433"],
        });
        send(&mut f.exit, ready).await;
        read_until(&mut f.origin, "rc:tunnel.quic.ready")
            .await
            .expect("the origin hears its exit ready");
    }
    sid
}

/// The origin asks for `127.0.0.1:port` over `proto` as flow `flow` of
/// `session`, and the exit is sent the forward.
async fn forwarded(f: &mut Forwards, session: &str, proto: &str, flow: u32, port: u16) {
    let request = json!({
        "t": format!("rc:tunnel.{proto}.request"), "session_id": session,
        "flow_id": flow, "dst_host": "127.0.0.1", "dst_port": port,
    });
    send(&mut f.origin, request).await;
    let forward = format!("rc:tunnel.{proto}.forward");
    let heard = frame_for_flow(&mut f.exit, &forward, flow.into()).await;
    assert!(
        heard.as_ref().is_some_and(|h| h["session_id"] == session),
        "{proto} flow {flow} of {session}: the exit is sent the forward: {heard:?}"
    );
}

/// The flow ends `ws` is sent, as `(proto, session, flow)`: read until every
/// end in `want` has come, within FR-163's bound, and then until the socket
/// has been quiet for half a second, for an end the cell does not expect.
pub(crate) async fn ends(
    ws: &mut Ws,
    want: &BTreeSet<(String, String, u64)>,
) -> BTreeSet<(String, String, u64)> {
    let deadline = Instant::now() + ENDS_WITHIN;
    let mut seen = BTreeSet::new();
    loop {
        let read = frames(ws, Duration::from_millis(500)).await;
        seen.extend(read.iter().filter_map(end_of));
        if want.is_subset(&seen) || Instant::now() >= deadline {
            return seen;
        }
    }
}

/// The flow `frame` ends, as `(proto, session, flow)`, if it is an end.
fn end_of(frame: &Value) -> Option<(String, String, u64)> {
    let proto = match frame["t"].as_str()? {
        "rc:tunnel.tcp.end" => "tcp",
        "rc:tunnel.udp.end" => "udp",
        _ => return None,
    };
    let session = frame["session_id"].as_str()?.to_string();
    Some((proto.to_string(), session, frame["flow_id"].as_u64()?))
}

/// `flow` of each of `sessions`, over TCP and over UDP.
fn each(sessions: &[String], flow: u64) -> BTreeSet<(String, String, u64)> {
    sessions
        .iter()
        .flat_map(|s| ["tcp", "udp"].map(|proto| (proto.to_string(), s.clone(), flow)))
        .collect()
}

/// The holder is removed from the org: the flows only the grant naming the
/// holder admitted end, on webrtc-dc-v1 and quic-v1 sessions, TCP and UDP.
/// The exit and the origin device are each sent the end of each of them
/// within FR-163's bound, and of no flow the grant naming the device admits.
/// A told flow stays recorded until a close takes it out.
#[tokio::test]
async fn a_removal_ends_the_flows_the_holders_grant_admitted_and_no_other() {
    let app = pod(true).await;
    let mut f = forwards(&app, "fr163p2fwd", WORD, WORD).await;
    owner_creates(&app, &f.seeded, names_holder(&f.holder)).await;
    let mut sessions = Vec::new();
    for transport in TRANSPORTS {
        let sid = open(&mut f, transport).await;
        for proto in ["tcp", "udp"] {
            forwarded(&mut f, &sid, proto, 1, HOLDER_PORT).await;
            forwarded(&mut f, &sid, proto, 2, DEVICE_PORT).await;
        }
        sessions.push(sid);
    }
    assert_eq!(recorded(&app), 8, "every flow the gate admitted");
    let removals = passes(&app).member.load(Ordering::SeqCst);

    remove(&app, &f.seeded, &f.holder).await;
    reaches(
        || passes(&app).member.load(Ordering::SeqCst),
        removals + 1,
        "the removal's pass",
    )
    .await;

    let want = each(&sessions, 1);
    assert_eq!(
        ends(&mut f.exit, &want).await,
        want,
        "the exit is sent the end of each flow only the holder's grant admitted"
    );
    assert_eq!(
        ends(&mut f.origin, &want).await,
        want,
        "and so is the origin device"
    );
    assert_eq!(passes(&app).flows_told.load(Ordering::SeqCst), 8);
    assert_eq!(passes(&app).flows_unsent.load(Ordering::SeqCst), 0);
    assert_eq!(recorded(&app), 8, "a told flow stays until a close");
}

/// A role taken from the holder ends the flow the grant naming the role
/// admitted, and not the flow the grant naming the device admits.
#[tokio::test]
async fn a_role_taken_ends_the_flow_the_role_admitted() {
    let app = pod(true).await;
    let mut f = forwards(&app, "fr163p2fwdrole", WORD, WORD).await;
    let role = role_with(&app, &f.seeded, "ops", 0).await;
    // A role given queues the org's pass as well: it is waited out, so the
    // next pass is the one the role taken queues.
    let given = passes(&app).org.load(Ordering::SeqCst);
    hold_role(&app, &f.seeded, &role, &f.holder, true).await;
    reaches(
        || passes(&app).org.load(Ordering::SeqCst),
        given + 1,
        "the role given's pass",
    )
    .await;
    let ops = json!([{ "kind": "role_id", "id": role }]);
    owner_creates(&app, &f.seeded, grant("ops", ops, HOLDER_PORT)).await;
    let sid = open(&mut f, "webrtc-dc-v1").await;
    forwarded(&mut f, &sid, "tcp", 1, HOLDER_PORT).await;
    forwarded(&mut f, &sid, "tcp", 2, DEVICE_PORT).await;
    let changes = passes(&app).org.load(Ordering::SeqCst);

    hold_role(&app, &f.seeded, &role, &f.holder, false).await;
    reaches(
        || passes(&app).org.load(Ordering::SeqCst),
        changes + 1,
        "the change's pass",
    )
    .await;

    let want = BTreeSet::from([("tcp".to_string(), sid.clone(), 1)]);
    assert_eq!(ends(&mut f.exit, &want).await, want, "the exit");
    assert_eq!(ends(&mut f.origin, &want).await, want, "the origin device");
}

/// A pod that never hears about a change ends the flow at its own re-check.
/// Both pods drop the message a change sends (`access_bus_drop`), and pod 1,
/// which holds the devices, re-checks every second. The holder is removed
/// through pod 2, so pod 1 runs no pass that a change asks for after the
/// hand-over's, which `forwards` waits out: its counts of passes asked and of
/// passes of a change do not move, and the first of its re-checks to start
/// after the removal sends the exit the end, within FR-163's bound.
#[tokio::test]
async fn a_pod_that_drops_the_message_ends_the_flow_at_its_recheck() {
    let (app1, app2) = TestApp::spawn_pair(|s| {
        s.rc.access_bus_drop = true;
        s.rc.access_recheck_secs = 1;
        s.rc.presence_batch_ms = 50;
    })
    .await;
    if !wait_bus(&app1, &app2).await {
        eprintln!("skipping: no Redis available");
        return;
    }
    let mut f = forwards(&app1, "fr163p2fwddrop", WORD, WORD).await;
    // The hand-over's pass included.
    let changes = passes(&app1).org.load(Ordering::SeqCst);
    owner_creates(&app1, &f.seeded, names_holder(&f.holder)).await;
    seen_from(&app2, oid(&f.exit_id)).await;
    let sid = open(&mut f, "quic-v1").await;
    forwarded(&mut f, &sid, "udp", 1, HOLDER_PORT).await;
    forwarded(&mut f, &sid, "udp", 2, DEVICE_PORT).await;

    remove(&app2, &f.seeded, &f.holder).await;
    // A re-check that started before the removal ends first; the one after
    // it started after the removal.
    let rechecked = passes(&app1).recheck.load(Ordering::SeqCst);
    reaches(
        || passes(&app1).recheck.load(Ordering::SeqCst),
        rechecked + 2,
        "pod 1's re-check after the removal",
    )
    .await;
    let want = BTreeSet::from([("udp".to_string(), sid.clone(), 1)]);
    assert_eq!(ends(&mut f.exit, &want).await, want, "pod 1's re-check");
    assert_eq!(
        ends(&mut f.origin, &want).await,
        want,
        "and the origin device"
    );
    assert_eq!(
        held_for(
            &|| passes(&app1).asked.load(Ordering::SeqCst),
            Duration::from_secs(2)
        )
        .await,
        0,
        "pod 1 ran a pass another pod asked for: the message was not dropped"
    );
    assert_eq!(
        passes(&app1).member.load(Ordering::SeqCst),
        0,
        "pod 1 ran a pass of a change of its own"
    );
    assert_eq!(
        passes(&app1).org.load(Ordering::SeqCst),
        changes,
        "pod 1 ran a pass of a change after the hand-over's"
    );
}

/// An exit that does not advertise `tunnel-flow-end` is sent nothing for a
/// refused flow, and every pass that refuses the flow counts it once; the
/// origin device, which advertises it, is sent the end once. The cell counts
/// the passes that ran after the removal through the seam, so it holds for
/// any number of them.
#[tokio::test]
async fn an_exit_without_the_word_is_sent_nothing() {
    let app = pod(true).await;
    let mut f = forwards(&app, "fr163p2fwdold", WORD, NO_WORD).await;
    owner_creates(&app, &f.seeded, names_holder(&f.holder)).await;
    let sid = open(&mut f, "webrtc-dc-v1").await;
    forwarded(&mut f, &sid, "tcp", 1, HOLDER_PORT).await;
    let removals = passes(&app).member.load(Ordering::SeqCst);
    // No pass is running here: `forwards` waited out the hand-over's, and
    // nothing since queues one. So every pass counted from here starts after
    // the removal and refuses the flow.
    let before = every_pass(&app);

    remove(&app, &f.seeded, &f.holder).await;
    reaches(
        || passes(&app).member.load(Ordering::SeqCst),
        removals + 1,
        "the removal's pass",
    )
    .await;

    let want = BTreeSet::from([("tcp".to_string(), sid.clone(), 1)]);
    assert_eq!(
        ends(&mut f.origin, &want).await,
        want,
        "the control: the origin device, which says the word, is sent the end"
    );
    assert!(
        ends(&mut f.exit, &BTreeSet::new()).await.is_empty(),
        "the exit without the word is sent nothing"
    );
    let saw = every_pass(&app) - before;
    assert!(saw >= 1, "the removal's pass is counted");
    assert_eq!(
        passes(&app).flows_unsent.load(Ordering::SeqCst),
        saw,
        "the exit without the word is counted once at each pass that refused the flow"
    );
    assert_eq!(
        passes(&app).flows_told.load(Ordering::SeqCst),
        1,
        "the origin device is sent the end once, whatever the passes"
    );
}

/// With `rc.device_access_ends` off, the gate records no flow and a removal
/// runs no pass, so nothing ends; the removal still refuses the holder's
/// next forward.
#[tokio::test]
async fn with_the_switch_off_nothing_ends() {
    let app = pod(false).await;
    let mut f = forwards(&app, "fr163p2fwdoff", WORD, WORD).await;
    owner_creates(&app, &f.seeded, names_holder(&f.holder)).await;
    let sid = open(&mut f, "quic-v1").await;
    forwarded(&mut f, &sid, "tcp", 1, HOLDER_PORT).await;
    assert_eq!(
        recorded(&app),
        0,
        "the gate admitted the flow and recorded none"
    );

    remove(&app, &f.seeded, &f.holder).await;
    let request = json!({
        "t": "rc:tunnel.tcp.request", "session_id": sid,
        "flow_id": 3, "dst_host": "127.0.0.1", "dst_port": HOLDER_PORT,
    });
    send(&mut f.origin, request).await;
    assert_acl_denied(&mut f.origin, 3, "the control: the removal took effect").await;
    assert!(
        ends(&mut f.exit, &BTreeSet::new()).await.is_empty(),
        "the exit is sent no end"
    );
    assert_eq!(passes(&app).member.load(Ordering::SeqCst), 0);
    assert_eq!(passes(&app).flows_told.load(Ordering::SeqCst), 0);
}

/// Both devices run their real signalling loops, and the holder's device
/// forwards over quic-v1 to two echo servers: one the grant naming the holder
/// admits, one the grant naming the device admits. The holder is removed:
/// the connection the holder's grant admitted closes within FR-163's bound,
/// and the other carries bytes on.
#[tokio::test]
async fn a_removal_closes_the_connection_the_holders_grant_admitted_and_no_other() {
    let app = pod(true).await;
    let seeded = app.seed_tenant("fr163p2fwdlive").await;
    let holder = person_with_role(&app, &seeded, "holder", "member").await;
    let (by_holder, by_device) = (echo_server().await, echo_server().await);
    let mut stops = Vec::new();
    let mut loops = Vec::new();

    let exit_cfg = enrol_agent_lib(&app, &seeded, "fr163p2fwdlive-exit", "exit").await;
    let exit_id = exit_cfg.agent_id.clone();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    stops.push(stop);
    // The exit serves; the hub it is handed is never driven.
    let unused = TunnelClientHub::new_with("0.3.0-test".into(), Gather::LoopbackOnly);
    loops.push(spawn_origin_signaling(exit_cfg, unused, stop_rx));
    wait_agent_online(&app, &seeded, &exit_id).await;

    let origin_cfg = enrol_agent_lib(&app, &seeded, "fr163p2fwdlive-origin", "origin").await;
    let origin_id = origin_cfg.agent_id.clone();
    let person = json!([{ "kind": "user_id", "id": holder.id }]);
    let device = json!([{ "kind": "agent_id", "id": origin_id }]);
    owner_creates(&app, &seeded, grant("the holder", person, by_holder.port())).await;
    owner_creates(&app, &seeded, grant("the device", device, by_device.port())).await;
    // The origin is the holder's device: handed over before its loop
    // connects, which reads its owner.
    hand_device(&app, &seeded, oid(&origin_id), &holder.id).await;
    let hub = TunnelClientHub::new_with("0.3.0-test".into(), Gather::LoopbackOnly);
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    stops.push(stop);
    loops.push(spawn_origin_signaling(origin_cfg, hub.clone(), stop_rx));
    wait_agent_online(&app, &seeded, &origin_id).await;

    let mut conns = Vec::new();
    for dst in [by_holder, by_device] {
        let local = free_local_port().await;
        let flow = hub
            .create_forward(&exit_id, local, &dst.to_string(), "quic", "")
            .await
            .expect("create_forward registers the flow");
        let mut conn = dial_forward(local).await.expect("the forward's listener");
        // The first echo waits out the session's setup.
        echo(&mut conn, "first;", Duration::from_secs(30))
            .await
            .unwrap_or_else(|e| panic!("the forward to {dst} carries bytes: {e}"));
        assert_eq!(
            hub.negotiated_transport(&flow).as_deref(),
            Some("quic-v1"),
            "the cell is about a quic-v1 session"
        );
        conns.push(conn);
    }
    let (mut holders, mut devices) = (conns.remove(0), conns.remove(0));

    remove(&app, &seeded, &holder).await;
    let mut buf = [0u8; 64];
    let closed = tokio::time::timeout(ENDS_WITHIN, async {
        loop {
            match holders.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => continue,
            }
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "the connection the holder's grant admitted closes within {ENDS_WITHIN:?}"
    );
    echo(&mut devices, "after;", Duration::from_secs(5))
        .await
        .expect("the connection the device's grant admits carries bytes on");

    for stop in stops {
        let _ = stop.send(true);
    }
    for handle in loops {
        let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
    }
}
