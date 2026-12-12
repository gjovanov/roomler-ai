// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 P2 — a person's Fleet RPC call in flight ends with their membership
//! of the device's org, their right to run commands there (`EXEC_DEVICE`), or
//! their place on the device's exec allow-list, through real servers and the
//! real `roomlerd` library on the device.
//!
//! The device runs a command that marks its start, sleeps past FR-163's bound
//! and marks its finish. At a change that does not admit the caller, the call
//! is answered within the bound, refused with the reason a new call would be
//! (`no_permission` or `caller_not_allowed`, in its audit row), and the
//! command ends on the device: its finish mark never appears. An edit that
//! keeps the right leaves the command running, and a pod that never hears
//! about a change ends the call at its own re-check.
//!
//! The cells take turns ([`TURN`]): every `roomlerd` in this process runs its
//! commands on one engine, which runs a few at once.
//!
//! One cell is a forward's: a refused flow's exit is sent its end on the pod
//! that holds the exit's socket, after the exit came back on another pod
//! within R3's grace. Its devices are raw sockets, as in the forwards' cells
//! (`crate::access_ends_forwards_tests`), and it takes no turn.
//!
//! Every cell that needs two pods prints "skipping: no Redis available" and
//! returns when the harness has no Redis.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use roomler_ai_db::models::role::permissions;
use roomlerd::config::AgentConfig;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::access_ends_forwards_tests::{
    HOLDER_PORT, NO_RECHECK_SECS, WORD, connect_device, ends, names_holder,
};
use crate::access_ends_ssh_tests::{frames, reaches};
use crate::access_ends_with_membership_tests::{hold_role, remove, role_with, set_mask};
use crate::agent_exec_tests::{
    audit_rows, enrol, set_device_policy, set_org_exec, spawn_agent, wait_online,
};
use crate::fixtures::seed::SeededTenant;
use crate::fixtures::test_app::TestApp;
use crate::rc_cross_pod_hangup_tests::seen_from;
use crate::rc_resume_claim_tests::oid;
use crate::rc_resume_rejoin_tests::wait_bus;
use crate::tunnel_policy_permission_tests::{
    connect_tunnel_client, frame_for_flow, owner_creates, person_with_role,
};
use crate::tunnel_role_subject_tests::{
    enroll_client, open_session as open_tunnel, request as ask_forward,
};
use crate::tunnel_tests::{enroll_agent, wait_agent_offline, wait_agent_online};

/// FR-163's bound on an end at a change.
const ENDS_WITHIN: Duration = Duration::from_secs(10);

/// How long the device's command sleeps between its marks: past the bound, so
/// a call answered within it was ended, not finished.
const RUNS_FOR_SECS: u64 = 12;

/// R3's grace (`rc.tunnel_grace_secs`) in the forward's cell: an exit's move
/// to the other pod is well within it.
const GRACE_SECS: u64 = 30;

/// One cell at a time.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A device of `seeded`'s org that runs commands on its own say and its org's,
/// with no question asked: its config, and its loop's stop and task.
struct Device {
    cfg: AgentConfig,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Device {
    async fn enrol(app: &TestApp, seeded: &SeededTenant, machine: &str) -> Self {
        let mut cfg = enrol(app, seeded, machine).await;
        cfg.exec_enabled = true;
        let (stop, stop_rx) = watch::channel(false);
        let task = spawn_agent(cfg.clone(), stop_rx);
        wait_online(app, seeded, &cfg.agent_id).await;
        set_org_exec(app, seeded, true).await;
        set_device_policy(
            app,
            seeded,
            &cfg.agent_id,
            json!({ "mode": "on", "consent_mode": "auto" }),
        )
        .await;
        Self { cfg, stop, task }
    }

    fn id(&self) -> &str {
        &self.cfg.agent_id
    }

    async fn stop(self) {
        let _ = self.stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

/// The org's member holds `EXEC_DEVICE` through a role of its own: the role.
async fn member_runs_commands(app: &TestApp, seeded: &SeededTenant) -> String {
    let role = role_with(app, seeded, "runner", permissions::EXEC_DEVICE).await;
    hold_role(app, seeded, &role, &seeded.member, true).await;
    role
}

/// A command's two marks, in a folder of its own: written at its start, and
/// after it slept [`RUNS_FOR_SECS`].
struct Marks {
    dir: tempfile::TempDir,
}

impl Marks {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("a folder for the marks"),
        }
    }

    fn started(&self) -> PathBuf {
        self.dir.path().join("started")
    }

    fn finished(&self) -> PathBuf {
        self.dir.path().join("finished")
    }

    /// The command, on the device's default shell.
    fn command(&self) -> String {
        let (start, finish) = (self.started(), self.finished());
        if cfg!(windows) {
            format!(
                "Set-Content -Path '{}' -Value started; Start-Sleep -Seconds {RUNS_FOR_SECS}; \
                 Set-Content -Path '{}' -Value finished",
                start.display(),
                finish.display()
            )
        } else {
            format!(
                "echo started > '{}'; sleep {RUNS_FOR_SECS}; echo finished > '{}'",
                start.display(),
                finish.display()
            )
        }
    }
}

/// The member's call on the device, in flight, and the moment its command
/// started there.
struct InFlight {
    call: JoinHandle<Value>,
    started: Instant,
    marks: Marks,
}

/// The member calls the device through `app`, and the command starts.
async fn call_in_flight(app: &TestApp, seeded: &SeededTenant, device: &Device) -> InFlight {
    let marks = Marks::new();
    let req = app
        .auth_post(
            &format!(
                "/api/tenant/{}/agent/{}/exec",
                seeded.tenant_id,
                device.id()
            ),
            &seeded.member.access_token,
        )
        .json(&json!({ "command": marks.command(), "timeout_ms": 30_000 }));
    let call = tokio::spawn(async move {
        let resp = req.send().await.expect("the exec route answers");
        assert!(
            resp.status().is_success(),
            "a refusal is a 200 with an error body: {:?}",
            resp.status()
        );
        resp.json::<Value>().await.expect("an exec answer")
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    while !marks.started().exists() {
        assert!(
            !call.is_finished(),
            "the call was answered before its command started"
        );
        assert!(Instant::now() < deadline, "the command never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    InFlight {
        call,
        started: Instant::now(),
        marks,
    }
}

impl InFlight {
    /// A change at `changed` ended the call: it is answered within FR-163's
    /// bound, refused with `reason` in its audit row, and the command ended
    /// on the device, so its finish mark never appears.
    async fn ended(
        self,
        app: &TestApp,
        seeded: &SeededTenant,
        changed: Instant,
        reason: &str,
        what: &str,
    ) {
        let answer = tokio::time::timeout(ENDS_WITHIN.saturating_sub(changed.elapsed()), self.call)
            .await
            .unwrap_or_else(|_| panic!("{what}: the call is answered within {ENDS_WITHIN:?}"))
            .expect("the call's task");
        assert_eq!(
            answer["error"],
            json!("access to this device ended"),
            "{what}: {answer}"
        );
        assert_eq!(answer["exit_code"], Value::Null, "{what}: {answer}");
        let rows = audit_rows(app, seeded).await;
        let row = rows
            .iter()
            .find(|r| r["request_id"] == answer["request_id"])
            .unwrap_or_else(|| panic!("{what}: the call's audit row in {rows:?}"));
        assert_eq!(row["denied"], json!(reason), "{what}: {row}");
        assert_eq!(row["user_id"], json!(seeded.member.id), "{what}: {row}");
        // The row of a call that was sent to the device names the identity it was
        // sent to and how long it was out, as no refusal at the gates does.
        assert_eq!(row["ran_as"], json!("worker"), "{what}: {row}");
        assert!(row["duration_ms"].is_u64(), "{what}: {row}");

        let after_its_finish = self.started + Duration::from_secs(RUNS_FOR_SECS + 2);
        tokio::time::sleep_until(after_its_finish.into()).await;
        assert!(
            !self.marks.finished().exists(),
            "{what}: the command ended on the device"
        );
    }

    /// The call is still in flight: unanswered, and its command running.
    fn running(&self, what: &str) {
        assert!(!self.call.is_finished(), "{what}: the call is in flight");
        assert!(
            !self.marks.finished().exists(),
            "{what}: the command is running"
        );
    }
}

/// The Fleet RPC passes `app` has finished: those another pod asked for, and
/// its own re-checks.
fn exec_passes(app: &TestApp) -> (u64, u64) {
    let counted = &app.state.fleet().exec_access_passes;
    (
        counted.asked.load(Ordering::SeqCst),
        counted.recheck.load(Ordering::SeqCst),
    )
}

/// `read`'s value once it has held for `held`: every pass a setup asked for
/// has ended. Within FR-163's bound.
pub(crate) async fn held_for(read: &impl Fn() -> u64, held: Duration) -> u64 {
    let deadline = Instant::now() + ENDS_WITHIN;
    let (mut value, mut since) = (read(), Instant::now());
    while since.elapsed() < held {
        assert!(
            Instant::now() < deadline,
            "within {ENDS_WITHIN:?}, the count never held for {held:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = read();
        if now != value {
            (value, since) = (now, Instant::now());
        }
    }
    value
}

/// Waits, within FR-163's bound, until `app` has finished at least `recheck`
/// re-checks of its own.
async fn rechecks_reach(app: &TestApp, recheck: u64, what: &str) {
    let deadline = Instant::now() + ENDS_WITHIN;
    loop {
        let (_, r) = exec_passes(app);
        if r >= recheck {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: within {ENDS_WITHIN:?}, {r} of {recheck} re-checks"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A member removed from the org: their command on the org's device ends at
/// once, refused `no_permission`.
#[tokio::test]
async fn a_removed_members_command_ends_at_once() {
    let _turn = TURN.lock().await;
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr163p2removed").await;
    member_runs_commands(&app, &seeded).await;
    let device = Device::enrol(&app, &seeded, "fr163p2-removed").await;
    let call = call_in_flight(&app, &seeded, &device).await;

    let changed = Instant::now();
    remove(&app, &seeded, &seeded.member).await;
    call.ended(
        &app,
        &seeded,
        changed,
        "no_permission",
        "the member removed",
    )
    .await;
    device.stop().await;
}

/// A member whose role is taken back: their command ends, refused
/// `no_permission`.
#[tokio::test]
async fn a_taken_role_ends_the_command() {
    let _turn = TURN.lock().await;
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr163p2taken").await;
    let role = member_runs_commands(&app, &seeded).await;
    let device = Device::enrol(&app, &seeded, "fr163p2-taken").await;
    let call = call_in_flight(&app, &seeded, &device).await;

    let changed = Instant::now();
    hold_role(&app, &seeded, &role, &seeded.member, false).await;
    call.ended(
        &app,
        &seeded,
        changed,
        "no_permission",
        "the role taken back",
    )
    .await;
    device.stop().await;
}

/// A role whose permissions are edited to leave `EXEC_DEVICE` out: its
/// holder's command ends, refused `no_permission`.
#[tokio::test]
async fn a_role_edited_without_the_right_ends_the_command() {
    let _turn = TURN.lock().await;
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr163p2mask").await;
    let role = member_runs_commands(&app, &seeded).await;
    let device = Device::enrol(&app, &seeded, "fr163p2-mask").await;
    let call = call_in_flight(&app, &seeded, &device).await;

    let changed = Instant::now();
    set_mask(&app, &seeded, &role, permissions::VIEW_EXEC_AUDIT).await;
    call.ended(
        &app,
        &seeded,
        changed,
        "no_permission",
        "the role's permissions edited",
    )
    .await;
    device.stop().await;
}

/// The device's exec allow-list edited to name someone else: the member's
/// command ends, refused `caller_not_allowed`.
#[tokio::test]
async fn an_allow_list_that_leaves_the_caller_out_ends_the_command() {
    let _turn = TURN.lock().await;
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr163p2list").await;
    member_runs_commands(&app, &seeded).await;
    let device = Device::enrol(&app, &seeded, "fr163p2-list").await;
    let call = call_in_flight(&app, &seeded, &device).await;

    let changed = Instant::now();
    set_device_policy(
        &app,
        &seeded,
        device.id(),
        json!({
            "mode": "on",
            "consent_mode": "auto",
            "allowed_user_ids": [seeded.admin.id],
        }),
    )
    .await;
    call.ended(
        &app,
        &seeded,
        changed,
        "caller_not_allowed",
        "the device's exec allow-list edited",
    )
    .await;
    device.stop().await;
}

/// An edit of a role's permissions that keeps the right leaves the command
/// running. The pod re-checks every second, and the call is read once the pod
/// has finished two re-checks since the edit, so a whole pass decided it under
/// the new permissions. The control: an edit that leaves the right out ends it.
#[tokio::test]
async fn an_edit_that_keeps_the_right_leaves_the_command_running() {
    let _turn = TURN.lock().await;
    let app = TestApp::spawn_with_settings(|s| s.rc.access_recheck_secs = 1).await;
    let seeded = app.seed_tenant("fr163p2kept").await;
    let role = member_runs_commands(&app, &seeded).await;
    let device = Device::enrol(&app, &seeded, "fr163p2-kept").await;
    let call = call_in_flight(&app, &seeded, &device).await;

    let (_, rechecked) = exec_passes(&app);
    let kept = permissions::EXEC_DEVICE | permissions::VIEW_EXEC_AUDIT;
    set_mask(&app, &seeded, &role, kept).await;
    rechecks_reach(&app, rechecked + 2, "an edit that keeps the right").await;
    call.running("an edit that keeps the right");

    let changed = Instant::now();
    set_mask(&app, &seeded, &role, permissions::VIEW_EXEC_AUDIT).await;
    call.ended(
        &app,
        &seeded,
        changed,
        "no_permission",
        "an edit that leaves the right out",
    )
    .await;
    device.stop().await;
}

/// A pod that never hears about a change ends the call at its own re-check.
/// Both pods of each pair drop the message a change sends (`access_bus_drop`).
/// The device is on pod 1 and the member calls it there; the member is removed
/// through pod 2, so no pass a change queues runs on pod 1. At the default
/// period of 60 s the command is running 3 s on, so the message was dropped;
/// at a 1 s period, the call ends within FR-163's bound.
#[tokio::test]
async fn a_pod_that_drops_the_message_ends_the_call_at_its_recheck() {
    /// The member's call on a device of pod 1, and the member removed through
    /// pod 2: the device, the call and the moment of the removal.
    async fn removed_through_pod_2(
        app1: &TestApp,
        app2: &TestApp,
        seeded: &SeededTenant,
        machine: &str,
    ) -> (Device, InFlight, Instant) {
        member_runs_commands(app2, seeded).await;
        let device = Device::enrol(app1, seeded, machine).await;
        seen_from(app2, ObjectId::parse_str(device.id()).unwrap()).await;
        let call = call_in_flight(app1, seeded, &device).await;
        let changed = Instant::now();
        remove(app2, seeded, &seeded.member).await;
        (device, call, changed)
    }

    let _turn = TURN.lock().await;
    let begun = Instant::now();
    let (held1, held2) = TestApp::spawn_pair(|s| s.rc.access_bus_drop = true).await;
    let (app1, app2) = TestApp::spawn_pair(|s| {
        s.rc.access_bus_drop = true;
        s.rc.access_recheck_secs = 1;
    })
    .await;
    if !wait_bus(&held1, &held2).await || !wait_bus(&app1, &app2).await {
        eprintln!("skipping: no Redis available");
        return;
    }

    let seeded = held1.seed_tenant("fr163p2drop60").await;
    let (device, call, _) = removed_through_pod_2(&held1, &held2, &seeded, "fr163p2-drop60").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    // The first re-check of a pod at the default period is 60 s after its
    // start, so the reading counts only before then.
    if begun.elapsed() < Duration::from_secs(55) {
        call.running(
            "at the default period the command is running 3 s on: the message was dropped",
        );
    }
    // The command finishes on its own before the next one starts.
    let _ = tokio::time::timeout(Duration::from_secs(RUNS_FOR_SECS + 10), call.call).await;
    device.stop().await;

    let seeded = app1.seed_tenant("fr163p2drop1").await;
    let (device, call, changed) =
        removed_through_pod_2(&app1, &app2, &seeded, "fr163p2-drop1").await;
    call.ended(
        &app1,
        &seeded,
        changed,
        "no_permission",
        "the pod's re-check",
    )
    .await;
    device.stop().await;
}

/// A removal through another pod ends the call where it is held. The device
/// is on pod 1 and the member calls it there; the member is removed through
/// pod 2, whose message reaches pod 1, and pod 1's pass ends the call within
/// FR-163's bound, well inside its own re-check's period.
#[tokio::test]
async fn a_removal_through_another_pod_ends_the_call_where_it_is_held() {
    let _turn = TURN.lock().await;
    let (app1, app2) = TestApp::spawn_pair(|s| s.rc.access_recheck_secs = 600).await;
    if !wait_bus(&app1, &app2).await {
        eprintln!("skipping: no Redis available");
        return;
    }
    let seeded = app1.seed_tenant("fr163p2bus").await;
    member_runs_commands(&app2, &seeded).await;
    let device = Device::enrol(&app1, &seeded, "fr163p2-bus").await;
    seen_from(&app2, ObjectId::parse_str(device.id()).unwrap()).await;
    let call = call_in_flight(&app1, &seeded, &device).await;

    let changed = Instant::now();
    remove(&app2, &seeded, &seeded.member).await;
    call.ended(
        &app1,
        &seeded,
        changed,
        "no_permission",
        "a removal through another pod",
    )
    .await;
    let (asked, rechecked) = exec_passes(&app1);
    assert!(asked >= 1, "pod 1 ran the pass pod 2 asked for");
    assert_eq!(rechecked, 0, "and no re-check of its own");
    device.stop().await;
}

/// A refused flow's exit is sent the end on whichever pod holds its socket.
/// With R3's grace on (`rc.tunnel_grace_secs` > 0), an exit whose control
/// socket drops and comes back on another pod within the grace keeps its
/// sessions on the pod that holds them, and that pod keeps their flows'
/// records and decides them. Here the holder's own tunnel client forwards a
/// flow through the exit on pod 1, and the exit comes back on pod 2: pod 1
/// keeps the session, on its client and on its exit, and the flow's record.
/// The holder is then removed through pod 1, and the exit, on pod 2,
/// is sent the end of the flow within FR-163's bound, while the session's
/// client is told nothing.
///
/// The origin is a tunnel client, which no pass tells, so the one end in the
/// cell is the exit's own. The exit is a raw socket: whether its data plane
/// rides out the move is the device's own switch
/// (`tunnel_peers_survive_reattach`), one environment for every daemon this
/// crate's process runs, so the cell reads what the server holds instead. The
/// cell ends well before the client's own 60 s check, no pod re-checks in it,
/// and it runs no command, so it takes no [`TURN`].
#[tokio::test]
async fn an_exit_back_on_another_pod_within_the_grace_is_sent_the_end() {
    let (app1, app2) = TestApp::spawn_pair(|s| {
        s.rc.tunnel_grace_secs = GRACE_SECS;
        s.rc.access_recheck_secs = NO_RECHECK_SECS;
        s.rc.presence_batch_ms = 50;
    })
    .await;
    if !wait_bus(&app1, &app2).await {
        eprintln!("skipping: no Redis available");
        return;
    }
    let seeded = app1.seed_tenant("fr163n9").await;
    let holder = person_with_role(&app1, &seeded, "holder", "member").await;
    owner_creates(&app1, &seeded, names_holder(&holder)).await;
    let (exit_hex, exit_token) = enroll_agent(&app1, &seeded, "fr163n9-exit", "exit").await;
    let exit = oid(&exit_hex);
    let mut on_pod1 = connect_device(&app1, &exit_token, WORD).await;
    wait_agent_online(&app1, &seeded, &exit_hex).await;

    // The holder's own tunnel client, on pod 1, forwards one TCP flow through
    // the exit.
    let (_, client_token) = enroll_client(&app1, &seeded, &holder, "fr163n9-client").await;
    let mut client = connect_tunnel_client(&app1, &client_token).await;
    let session = open_tunnel(&mut client, &exit_hex).await;
    let sid = oid(&session);
    ask_forward(&mut client, &session, 1, HOLDER_PORT).await;
    let forward = frame_for_flow(&mut on_pod1, "rc:tunnel.tcp.forward", 1).await;
    assert!(
        forward
            .as_ref()
            .is_some_and(|f| f["session_id"] == session.as_str()),
        "the exit is sent the forward on pod 1: {forward:?}"
    );

    // The exit's control socket drops, and the exit comes back on pod 2
    // within the grace.
    drop(on_pod1);
    wait_agent_offline(&app1, &seeded, &exit_hex).await;
    let mut on_pod2 = connect_device(&app2, &exit_token, WORD).await;
    wait_agent_online(&app2, &seeded, &exit_hex).await;
    seen_from(&app1, exit).await;
    let net1 = app1.state.network();
    assert!(
        net1.tunnel_clients_by_session.contains_key(&sid),
        "pod 1 keeps the session on its client"
    );
    assert!(
        net1.tunnel_sessions_by_target_agent
            .get(&exit)
            .is_some_and(|sessions| sessions.contains(&sid)),
        "pod 1 keeps the session on its exit"
    );
    assert!(
        net1.tunnel_flows.holds(sid, 1, false),
        "pod 1 keeps the flow's record"
    );

    let removals = net1.ssh_access.passes.member.load(Ordering::SeqCst);
    remove(&app1, &seeded, &holder).await;
    reaches(
        || net1.ssh_access.passes.member.load(Ordering::SeqCst),
        removals + 1,
        "pod 1's pass of the removal",
    )
    .await;

    let want = BTreeSet::from([("tcp".to_string(), session.clone(), 1)]);
    assert_eq!(
        ends(&mut on_pod2, &want).await,
        want,
        "the exit is sent the end of the flow on pod 2, which holds its socket"
    );
    assert_eq!(
        net1.ssh_access.passes.flows_told.load(Ordering::SeqCst),
        1,
        "pod 1 counts the end it had sent"
    );
    let heard = frames(&mut client, Duration::from_millis(500)).await;
    assert!(
        !heard.iter().any(|f| f["t"] == "rc:tunnel.terminate"),
        "the session was kept: its client was told nothing: {heard:?}"
    );
}

/// With `rc.device_access_ends` off, an edit of a device's exec allow-list
/// starts no pass of any module: the pod that holds the device is asked for
/// none, neither fleet's nor remote's (`RemoteState::access_passes`). The
/// control: a role edit through the same pod asks it for remote's pass. The
/// role the control edits is given once pod 2 sees the device, and the count
/// is read once the pass that role asks pod 1 for has ended.
///
/// The pods differ on purpose. Pod 1, which holds the device, has the switch
/// on, so it runs and counts every fleet pass another pod asks it for. Pod 2,
/// which takes every change in this cell, has it off. Pod 1's count of fleet
/// passes asked then stays 0, from the cell's start to its end, only while
/// pod 2's own switch keeps each of those changes from asking for one.
#[tokio::test]
async fn with_the_switch_off_an_allow_list_edit_starts_no_pass() {
    let _turn = TURN.lock().await;
    let (app1, app2) = TestApp::spawn_pair(|s| {
        s.rc.device_access_ends = s
            .app
            .pod_id
            .as_deref()
            .is_some_and(|pod| pod.starts_with("testpod1-"));
    })
    .await;
    if !wait_bus(&app1, &app2).await {
        eprintln!("skipping: no Redis available");
        return;
    }
    assert!(
        app1.state.settings.rc.device_access_ends && !app2.state.settings.rc.device_access_ends,
        "pod 1 has the switch on and pod 2 has it off"
    );
    let fleet_asked = || exec_passes(&app1).0;
    let seeded = app1.seed_tenant("fr163p2off").await;
    let device = Device::enrol(&app1, &seeded, "fr163p2-off").await;
    seen_from(&app2, ObjectId::parse_str(device.id()).unwrap()).await;
    let remote_asked = || {
        crate::rc_resume_ends_tests::remote(&app1)
            .access_passes
            .asked
            .load(Ordering::SeqCst)
    };
    let given = remote_asked();
    let role = member_runs_commands(&app2, &seeded).await;
    let deadline = Instant::now() + ENDS_WITHIN;
    while remote_asked() == given {
        assert!(
            Instant::now() < deadline,
            "the role given through pod 2 asks the device's pod for remote's pass"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let before = held_for(&remote_asked, Duration::from_secs(3)).await;
    assert_eq!(
        fleet_asked(),
        0,
        "the role given through pod 2 asked for fleet's pass"
    );

    set_device_policy(
        &app2,
        &seeded,
        device.id(),
        json!({
            "mode": "on",
            "consent_mode": "auto",
            "allowed_user_ids": [seeded.admin.id],
        }),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(remote_asked(), before, "the edit asked for remote's pass");
    assert_eq!(fleet_asked(), 0, "the edit asked for fleet's pass");

    set_mask(&app2, &seeded, &role, permissions::VIEW_EXEC_AUDIT).await;
    let deadline = Instant::now() + ENDS_WITHIN;
    while remote_asked() == before {
        assert!(
            Instant::now() < deadline,
            "the control: a role edit asks the device's pod for remote's pass"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        held_for(&fleet_asked, Duration::from_secs(3)).await,
        0,
        "the control asked for fleet's pass"
    );
    device.stop().await;
}
