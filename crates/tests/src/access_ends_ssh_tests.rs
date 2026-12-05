// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 P2 — a person's roomler SSH grants end with their membership of the
//! device's org, their `SSH_DEVICE` right there, or their place on the
//! device's SSH allow-list. The pod that holds the device sends it one
//! `rc:ssh.revoke` naming the person's grants and no one else's, within
//! FR-163's bound; a refused grant the device's SYSTEM service claimed is
//! named again at every pass that refuses it; a grant of the device's SYSTEM
//! service that the service has not claimed is withdrawn; a device that does
//! not say `ssh-revoke` is sent nothing.
//!
//! The device is a RAW agent socket (the `ssh_grant_ack_tests` harness): the
//! test crate builds the agent without `ssh-server`, and what these lock is
//! what the server sends the device. What the device then ends is the agent's
//! own cells' (`ssh::tests::access_ends_tests`).
//!
//! The cells read the SSH passes a pod has finished through its counting seam
//! (`SshAccessPasses`). Every cell that needs two pods prints "skipping: no
//! Redis available" and returns when the harness has no Redis.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bson::doc;
use bson::oid::ObjectId;
use futures::StreamExt;
use roomler_ai_db::models::role::permissions;
use roomler_ai_mod_network::access::SshAccessPasses;
use roomler_ai_remote_control::models::{SshAuditEvent, SshPending, ssh_limits};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::access_ends_on_devices_tests::held_for;
use crate::access_ends_with_membership_tests::{hold_role, remove, role_with, set_mask};
use crate::fixtures::seed::{SeededTenant, SeededUser};
use crate::fixtures::test_app::TestApp;
use crate::rc_cross_pod_hangup_tests::seen_from;
use crate::rc_resume_ends_tests::remote;
use crate::rc_resume_rejoin_tests::wait_bus;
use crate::ssh_grant_ack_tests::{
    AgentWs, Device, SESSION_KEY, device, enable_org_ssh, next_grant, send_ack,
};
use crate::ssh_service_tests::{claim, device as service_device};

/// FR-163's bound on an end at a change.
const ENDS_WITHIN: Duration = Duration::from_secs(10);

/// What an `ssh-server` build that ends a grant at the server's word says…
const REVOKING: &[&str] = &["exec", "ssh", "ssh-consent", "ssh-grant-ack", "ssh-revoke"];
/// …and what a build before it says.
const PRE_REVOKE: &[&str] = &["exec", "ssh", "ssh-consent", "ssh-grant-ack"];
/// A Windows device whose SYSTEM service serves SSH (FR-105), in a build
/// that ends a grant at the server's word.
const SERVICE_REVOKING: &[&str] = &[
    "exec",
    "ssh",
    "ssh-consent",
    "ssh-grant-ack",
    "ssh-system",
    "ssh-revoke",
];

/// A re-check period no cell reaches, so every pass a cell reads is one a
/// change asked for.
const NO_RECHECK_SECS: u64 = 600;

fn oid(hex: &str) -> ObjectId {
    ObjectId::parse_str(hex).unwrap()
}

/// The SSH passes `app` has finished, by kind, and the grants they told.
fn passes(app: &TestApp) -> &SshAccessPasses {
    &app.state.network().ssh_access.passes
}

/// The org's member holds `SSH_DEVICE` through a role of its own: the role.
async fn member_holds_ssh(app: &TestApp, seeded: &SeededTenant) -> String {
    let role = role_with(app, seeded, "shell", permissions::SSH_DEVICE).await;
    hold_role(app, seeded, &role, &seeded.member, true).await;
    role
}

/// `POST …/agent/{id}/ssh` as `user`: the answer. Retries only the refusal
/// the server gives before the Hub has recorded the device's words, which
/// comes before any grant is minted.
async fn ask(app: &TestApp, seeded: &SeededTenant, agent_id: &str, user: &SeededUser) -> Value {
    for _ in 0..10 {
        let body: Value = app
            .auth_post(
                &format!("/api/tenant/{}/agent/{agent_id}/ssh", seeded.tenant_id),
                &user.access_token,
            )
            .json(&json!({ "public_key": SESSION_KEY }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let unsupported = body["error"]
            .as_str()
            .is_some_and(|e| e.contains("does not support roomler SSH"));
        if !unsupported {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the Hub never recorded the device's ssh words");
}

/// `user` is granted a session on `dev`, which acknowledges the grant: its id.
async fn granted(
    app: &TestApp,
    seeded: &SeededTenant,
    dev: &mut Device,
    user: &SeededUser,
) -> String {
    let agent_id = dev.agent_id.clone();
    let ws = &mut dev.ws;
    let device_side = async {
        let grant_id = next_grant(ws).await;
        send_ack(ws, &grant_id, None).await;
        grant_id
    };
    let (grant_id, answer) = tokio::join!(device_side, ask(app, seeded, &agent_id, user));
    assert_eq!(
        answer["grant_id"],
        json!(grant_id),
        "{} is granted: {answer}",
        user.username
    );
    grant_id
}

/// The next `rc:ssh.revoke` `ws` is sent within `within`: the grants it
/// names. `None` when none is.
async fn revoke_within(ws: &mut AgentWs, within: Duration) -> Option<Vec<String>> {
    let deadline = Instant::now() + within;
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        let frame = tokio::time::timeout(left, ws.next())
            .await
            .ok()?
            .expect("agent socket closed")
            .expect("agent socket error");
        let Message::Text(text) = frame else {
            continue;
        };
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if v["t"] == "rc:ssh.revoke" {
            let named = v["grant_ids"]
                .as_array()
                .unwrap_or_else(|| panic!("grant_ids: {v}"))
                .iter()
                .map(|id| id.as_str().expect("a grant id").to_string())
                .collect();
            return Some(named);
        }
    }
}

/// The device is sent, within FR-163's bound, one `rc:ssh.revoke` naming
/// `grants` and no other grant.
async fn told(ws: &mut AgentWs, grants: &[String], what: &str) {
    let mut named = revoke_within(ws, ENDS_WITHIN).await.unwrap_or_else(|| {
        panic!("{what}: the device is sent rc:ssh.revoke within {ENDS_WITHIN:?}")
    });
    let mut want = grants.to_vec();
    named.sort();
    want.sort();
    assert_eq!(
        named, want,
        "{what}: the person's grants, and no one else's"
    );
}

/// The text frames `ws` is sent until it has been quiet for `quiet`, within
/// FR-163's bound.
async fn frames(ws: &mut AgentWs, quiet: Duration) -> Vec<Value> {
    let deadline = Instant::now() + ENDS_WITHIN;
    let mut read = Vec::new();
    while Instant::now() < deadline {
        let Ok(frame) = tokio::time::timeout(quiet, ws.next()).await else {
            break;
        };
        let frame = frame
            .expect("agent socket closed")
            .expect("agent socket error");
        if let Message::Text(text) = frame {
            read.push(serde_json::from_str(&text).unwrap_or(Value::Null));
        }
    }
    read
}

/// Waits, within FR-163's bound, until `read` reaches `at_least`.
async fn reaches(read: impl Fn() -> u64, at_least: u64, what: &str) {
    let deadline = Instant::now() + ENDS_WITHIN;
    loop {
        let now = read();
        if now >= at_least {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: within {ENDS_WITHIN:?}, {now} of {at_least}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The owner writes the device's SSH policy as the device dialog does: on,
/// the daemon's account, and an allow-list naming `users`.
async fn ssh_allow_list(app: &TestApp, seeded: &SeededTenant, agent_id: &str, users: &[&str]) {
    let resp = app
        .auth_put(
            &format!(
                "/api/tenant/{}/agent/{agent_id}/ssh-policy",
                seeded.tenant_id
            ),
            &seeded.admin.access_token,
        )
        .json(&json!({
            "mode": "on",
            "account_mode": "daemon",
            "allowed_user_ids": users,
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "the allow-list: {:?}",
        resp.status()
    );
}

/// One pod whose re-check no cell reaches. The org's member holds
/// `SSH_DEVICE` through a role of its own, and a device that says
/// `ssh-revoke` holds a live grant of the member's and one of the org's
/// owner.
struct OnePod {
    app: TestApp,
    seeded: SeededTenant,
    role: String,
    dev: Device,
    mine: String,
}

impl OnePod {
    async fn new(slug: &str, ip: &str) -> Self {
        let app =
            TestApp::spawn_with_settings(|s| s.rc.access_recheck_secs = NO_RECHECK_SECS).await;
        let seeded = app.seed_tenant(slug).await;
        enable_org_ssh(&app, &seeded).await;
        let role = member_holds_ssh(&app, &seeded).await;
        let mut dev = device(&app, &seeded, &format!("{slug}-device"), ip, REVOKING).await;
        let mine = granted(&app, &seeded, &mut dev, &seeded.member).await;
        granted(&app, &seeded, &mut dev, &seeded.admin).await;
        Self {
            app,
            seeded,
            role,
            dev,
            mine,
        }
    }
}

/// A member removed from the org: the removal's own pass sends the device
/// one `rc:ssh.revoke`, naming the member's grant only.
#[tokio::test]
async fn a_removed_members_grant_ends() {
    let mut one = OnePod::new("fr163p2sshremoved", "100.64.0.61").await;
    remove(&one.app, &one.seeded, &one.seeded.member).await;
    told(
        &mut one.dev.ws,
        std::slice::from_ref(&one.mine),
        "the member removed",
    )
    .await;
    reaches(
        || passes(&one.app).member.load(Ordering::SeqCst),
        1,
        "the removal's pass",
    )
    .await;
}

/// A member whose role is taken back: their grant ends, and the owner's does
/// not.
#[tokio::test]
async fn a_taken_role_ends_the_grant() {
    let mut one = OnePod::new("fr163p2sshtaken", "100.64.0.62").await;
    hold_role(&one.app, &one.seeded, &one.role, &one.seeded.member, false).await;
    told(
        &mut one.dev.ws,
        std::slice::from_ref(&one.mine),
        "the role taken back",
    )
    .await;
}

/// A role whose permissions are edited to leave `SSH_DEVICE` out: its
/// holder's grant ends, and the owner's does not.
#[tokio::test]
async fn a_role_edited_without_the_right_ends_the_grant() {
    let mut one = OnePod::new("fr163p2sshmask", "100.64.0.63").await;
    set_mask(
        &one.app,
        &one.seeded,
        &one.role,
        permissions::VIEW_SSH_AUDIT,
    )
    .await;
    told(
        &mut one.dev.ws,
        std::slice::from_ref(&one.mine),
        "the role's permissions edited",
    )
    .await;
}

/// The device's SSH allow-list edited to name the owner alone: the member's
/// grant ends, and the owner's does not.
#[tokio::test]
async fn an_ssh_allow_list_that_leaves_the_person_out_ends_the_grant() {
    let mut one = OnePod::new("fr163p2sshlist", "100.64.0.64").await;
    let owner = one.seeded.admin.id.clone();
    ssh_allow_list(&one.app, &one.seeded, &one.dev.agent_id, &[owner.as_str()]).await;
    told(
        &mut one.dev.ws,
        std::slice::from_ref(&one.mine),
        "the device's SSH allow-list edited",
    )
    .await;
}

/// A granted row of `user`'s on `agent_id`, for a session the device's worker
/// serves, as the server writes it, stamped `at`: its grant id.
async fn granted_row(
    app: &TestApp,
    seeded: &SeededTenant,
    agent_id: ObjectId,
    user: &SeededUser,
    at: bson::DateTime,
) -> String {
    let grant_id = ObjectId::new().to_hex();
    app.state
        .network()
        .ssh_audit
        .record(SshAuditEvent {
            id: None,
            tenant_id: oid(&seeded.tenant_id),
            agent_id,
            user_id: oid(&user.id),
            origin_agent_id: None,
            grant_id: Some(grant_id.clone()),
            source: "api".to_string(),
            caller: user.username.clone(),
            account_mode: Some("daemon".to_string()),
            session_secs: Some(3600),
            at,
            denied: None,
            ran_as: Some("worker".to_string()),
        })
        .await
        .unwrap();
    grant_id
}

/// A pass ends only the grants written before it began. A grant of the
/// member's on the device whose row is stamped after the removal's pass began
/// is not named by that pass: it is the next pass's. The control: the
/// member's grant written before the pass is named, and no one else's.
#[tokio::test]
async fn a_pass_ends_only_the_grants_written_before_it_began() {
    let mut one = OnePod::new("fr163p2sshafter", "100.64.0.71").await;
    let later = bson::DateTime::from_millis(bson::DateTime::now().timestamp_millis() + 600_000);
    let after = granted_row(
        &one.app,
        &one.seeded,
        oid(&one.dev.agent_id),
        &one.seeded.member,
        later,
    )
    .await;
    remove(&one.app, &one.seeded, &one.seeded.member).await;
    let named = revoke_within(&mut one.dev.ws, ENDS_WITHIN)
        .await
        .expect("the removal's pass sends the device rc:ssh.revoke");
    assert!(
        !named.contains(&after),
        "a grant written after the pass began is the next pass's: {named:?}"
    );
    assert_eq!(
        named,
        vec![one.mine.clone()],
        "the control: the member's grant written before the pass, and no one else's"
    );
}

/// A grant of `user`'s through the device's SYSTEM service, which claims it:
/// its id.
async fn claimed_by_the_service(
    app: &TestApp,
    seeded: &SeededTenant,
    dev: &mut crate::ssh_service_tests::Device,
    user: &SeededUser,
) -> String {
    let (agent_id, service) = (dev.agent_id.clone(), dev.service.clone());
    let ws = &mut dev.ws;
    let service_side = async {
        let grant_id = next_grant(ws).await;
        let claimed = claim(app, &service, &grant_id).await;
        assert_eq!(claimed.status(), 200, "the service claims {grant_id}");
        grant_id
    };
    let (grant_id, answer) = tokio::join!(service_side, ask(app, seeded, &agent_id, user));
    assert_eq!(answer["grant_id"], json!(grant_id), "{answer}");
    assert_eq!(
        answer["port"],
        json!(ssh_limits::SERVICE_PORT),
        "the service's port: {answer}"
    );
    grant_id
}

/// A grant of `user`'s through the device's SYSTEM service that the service
/// has not claimed. Both of its rows are written directly: its decision, as
/// granted, and its pending row, as the service left it. Its id.
async fn unclaimed_service_grant(
    app: &TestApp,
    seeded: &SeededTenant,
    agent_id: ObjectId,
    user: &SeededUser,
) -> String {
    let network = app.state.network();
    let grant_id = ObjectId::new().to_hex();
    let tenant_id = oid(&seeded.tenant_id);
    let now = bson::DateTime::now();
    let later = |secs: i64| bson::DateTime::from_millis(now.timestamp_millis() + secs * 1000);
    network
        .ssh_pending
        .insert(&SshPending {
            id: None,
            grant_id: grant_id.clone(),
            tenant_id,
            agent_id,
            public_key: SESSION_KEY.to_string(),
            caller: user.username.clone(),
            account_mode: "daemon".to_string(),
            expires_at_ms: now.timestamp_millis() as u64 + 60_000,
            session_secs: 3600,
            consent_mode: None,
            state: SshPending::PENDING.to_string(),
            created_at: now,
            claim_by: later(600),
            expires_at: later(1200),
            claimed_at: None,
        })
        .await
        .unwrap();
    network
        .ssh_audit
        .record(SshAuditEvent {
            id: None,
            tenant_id,
            agent_id,
            user_id: oid(&user.id),
            origin_agent_id: None,
            grant_id: Some(grant_id.clone()),
            source: "api".to_string(),
            caller: user.username.clone(),
            account_mode: Some("daemon".to_string()),
            session_secs: Some(3600),
            at: now,
            denied: None,
            ran_as: Some("system".to_string()),
        })
        .await
        .unwrap();
    grant_id
}

/// The state of `grant_id`'s pending row.
async fn pending_state(app: &TestApp, grant_id: &str) -> String {
    app.state
        .network()
        .ssh_pending
        .base
        .find_one(doc! { "grant_id": grant_id })
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("the pending row of {grant_id}"))
        .state
}

/// A refused grant of the device's SYSTEM service is named to the device in
/// the same `rc:ssh.revoke` as the person's other grant there, and one the
/// service has not claimed is withdrawn, so no claim takes it after the end.
/// A row the service claimed stays claimed. The control: the owner's
/// unclaimed grant, decided in the same pass, stays pending.
#[tokio::test]
async fn a_refused_grant_of_the_system_service_is_named_and_withdrawn() {
    let app = TestApp::spawn_with_settings(|s| s.rc.access_recheck_secs = NO_RECHECK_SECS).await;
    let seeded = app.seed_tenant("fr163p2sshsvc").await;
    enable_org_ssh(&app, &seeded).await;
    let role = member_holds_ssh(&app, &seeded).await;
    let mut dev = service_device(
        &app,
        &seeded,
        "fr163p2sshsvc-device",
        "100.64.0.65",
        "daemon",
        "system",
        SERVICE_REVOKING,
    )
    .await;
    let claimed = claimed_by_the_service(&app, &seeded, &mut dev, &seeded.member).await;
    let agent = oid(&dev.agent_id);
    let unclaimed = unclaimed_service_grant(&app, &seeded, agent, &seeded.member).await;
    let owners = unclaimed_service_grant(&app, &seeded, agent, &seeded.admin).await;
    let org = held_for(
        &|| passes(&app).org.load(Ordering::SeqCst),
        Duration::from_secs(2),
    )
    .await;

    set_mask(&app, &seeded, &role, permissions::VIEW_SSH_AUDIT).await;
    told(
        &mut dev.ws,
        &[claimed.clone(), unclaimed.clone()],
        "the member's right taken",
    )
    .await;
    reaches(
        || passes(&app).org.load(Ordering::SeqCst),
        org + 1,
        "the change's pass",
    )
    .await;
    assert_eq!(
        pending_state(&app, &unclaimed).await,
        SshPending::CANCELLED,
        "the member's grant the service has not claimed is withdrawn"
    );
    assert_eq!(
        pending_state(&app, &claimed).await,
        SshPending::CLAIMED,
        "the member's grant the service claimed"
    );
    assert_eq!(
        pending_state(&app, &owners).await,
        SshPending::PENDING,
        "the owner's grant"
    );
}

/// A refused grant that the device's SYSTEM service claimed is told again at
/// the next re-check, on the same connection: every pass that refuses it
/// names it. The controls: the owner's grant through the service is never
/// named, and the member's grant on a device whose worker holds it is told
/// once on its connection over the same passes.
#[tokio::test]
async fn a_refused_grant_of_the_system_service_is_told_again_at_the_next_recheck() {
    let app = TestApp::spawn_with_settings(|s| s.rc.access_recheck_secs = 1).await;
    let seeded = app.seed_tenant("fr163p2sshagain").await;
    enable_org_ssh(&app, &seeded).await;
    let role = member_holds_ssh(&app, &seeded).await;
    let mut svc = service_device(
        &app,
        &seeded,
        "fr163p2sshagain-device",
        "100.64.0.72",
        "daemon",
        "system",
        SERVICE_REVOKING,
    )
    .await;
    let mut wkr = device(
        &app,
        &seeded,
        "fr163p2sshagain-worker",
        "100.64.0.73",
        REVOKING,
    )
    .await;
    let claimed = claimed_by_the_service(&app, &seeded, &mut svc, &seeded.member).await;
    claimed_by_the_service(&app, &seeded, &mut svc, &seeded.admin).await;
    let on_worker = granted(&app, &seeded, &mut wkr, &seeded.member).await;

    set_mask(&app, &seeded, &role, permissions::VIEW_SSH_AUDIT).await;
    told(
        &mut svc.ws,
        std::slice::from_ref(&claimed),
        "the first pass that refuses the service's grant",
    )
    .await;
    told(
        &mut wkr.ws,
        std::slice::from_ref(&on_worker),
        "the worker's grant",
    )
    .await;
    let rechecked = passes(&app).recheck.load(Ordering::SeqCst);
    told(
        &mut svc.ws,
        std::slice::from_ref(&claimed),
        "a later pass, on the same connection",
    )
    .await;
    reaches(
        || passes(&app).recheck.load(Ordering::SeqCst),
        rechecked + 2,
        "two re-checks after the worker's grant was told",
    )
    .await;
    let heard = frames(&mut wkr.ws, Duration::from_millis(500)).await;
    assert!(
        heard.iter().all(|f| f["t"] != "rc:ssh.revoke"),
        "the worker's grant was told again on its connection: {heard:?}"
    );
}

/// A device that does not say `ssh-revoke` is sent nothing over a change's
/// pass and two re-checks after it, and its next grant still acks. Counted
/// through the seam: the passes tell one grant, once, the one on the device
/// that says the word, which is the control: it is sent `rc:ssh.revoke`.
#[tokio::test]
async fn a_device_without_the_verb_is_sent_nothing_and_its_next_grant_acks() {
    let app = TestApp::spawn_with_settings(|s| s.rc.access_recheck_secs = 1).await;
    let seeded = app.seed_tenant("fr163p2sshold").await;
    enable_org_ssh(&app, &seeded).await;
    let role = member_holds_ssh(&app, &seeded).await;
    let mut old = device(
        &app,
        &seeded,
        "fr163p2sshold-device",
        "100.64.0.66",
        PRE_REVOKE,
    )
    .await;
    let mut new = device(
        &app,
        &seeded,
        "fr163p2sshnew-device",
        "100.64.0.67",
        REVOKING,
    )
    .await;
    let on_old = granted(&app, &seeded, &mut old, &seeded.member).await;
    let on_new = granted(&app, &seeded, &mut new, &seeded.member).await;
    let org = held_for(
        &|| passes(&app).org.load(Ordering::SeqCst),
        Duration::from_secs(2),
    )
    .await;
    let told_before = passes(&app).told.load(Ordering::SeqCst);

    set_mask(&app, &seeded, &role, permissions::VIEW_SSH_AUDIT).await;
    told(
        &mut new.ws,
        std::slice::from_ref(&on_new),
        "the device that says ssh-revoke",
    )
    .await;
    reaches(
        || passes(&app).org.load(Ordering::SeqCst),
        org + 1,
        "the change's pass",
    )
    .await;
    let rechecked = passes(&app).recheck.load(Ordering::SeqCst);
    reaches(
        || passes(&app).recheck.load(Ordering::SeqCst),
        rechecked + 2,
        "two re-checks after it",
    )
    .await;
    assert_eq!(
        passes(&app).told.load(Ordering::SeqCst) - told_before,
        1,
        "the passes told one grant, once: the one on the device that says ssh-revoke"
    );
    let heard = frames(&mut old.ws, Duration::from_millis(500)).await;
    assert!(
        heard
            .iter()
            .all(|f| f["t"] != "rc:ssh.revoke" && !f.to_string().contains(&on_old)),
        "the device without the word was sent: {heard:?}"
    );
    granted(&app, &seeded, &mut old, &seeded.admin).await;
}

/// With `rc.device_access_ends` off, an edit of a device's SSH allow-list
/// starts no pass: the pod that takes it runs none of its own, and asks the
/// pod that holds the device for none, so the device is sent nothing.
///
/// The pods differ on purpose. Pod 1, which holds the device, has the switch
/// on, so it runs and counts every pass another pod asks it for. Pod 2, which
/// takes the edit, has it off. Two controls in the same setup: a role given
/// through pod 2 asks pod 1 for remote's pass (`RemoteState::access_passes`),
/// so pod 2's changes reach pod 1; and a pass on pod 1 ends the grant the
/// edit left out. The role is given once pod 2 sees the device.
#[tokio::test]
async fn with_the_switch_off_an_ssh_allow_list_edit_starts_no_pass() {
    let (app1, app2) = TestApp::spawn_pair(|s| {
        s.rc.device_access_ends = s
            .app
            .pod_id
            .as_deref()
            .is_some_and(|pod| pod.starts_with("testpod1-"));
        s.rc.access_recheck_secs = NO_RECHECK_SECS;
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
    let seeded = app1.seed_tenant("fr163p2sshoff").await;
    enable_org_ssh(&app1, &seeded).await;
    let mut dev = device(
        &app1,
        &seeded,
        "fr163p2sshoff-device",
        "100.64.0.68",
        REVOKING,
    )
    .await;
    seen_from(&app2, oid(&dev.agent_id)).await;
    let remote_asked = || remote(&app1).access_passes.asked.load(Ordering::SeqCst);
    let given = remote_asked();
    let role = member_holds_ssh(&app2, &seeded).await;
    reaches(
        remote_asked,
        given + 1,
        "the role given through pod 2 asks the device's pod for remote's pass",
    )
    .await;
    let mine = granted(&app1, &seeded, &mut dev, &seeded.member).await;
    granted(&app1, &seeded, &mut dev, &seeded.admin).await;

    let owner = seeded.admin.id.clone();
    ssh_allow_list(&app2, &seeded, &dev.agent_id, &[owner.as_str()]).await;
    let sent = revoke_within(&mut dev.ws, Duration::from_secs(3)).await;
    assert_eq!(sent, None, "the edit through pod 2 ended a grant");
    assert_eq!(
        passes(&app2).org.load(Ordering::SeqCst),
        0,
        "pod 2 ran a pass of its own"
    );
    assert_eq!(
        passes(&app1).asked.load(Ordering::SeqCst),
        0,
        "pod 2 asked pod 1 for a pass"
    );

    let kept = permissions::SSH_DEVICE | permissions::VIEW_SSH_AUDIT;
    set_mask(&app1, &seeded, &role, kept).await;
    told(
        &mut dev.ws,
        std::slice::from_ref(&mine),
        "the control: a pass on pod 1, whose switch is on",
    )
    .await;
}

/// A pod that never hears about a change ends the grant at its own re-check.
/// Both pods drop the message a change sends (`access_bus_drop`), and pod 1,
/// which holds the device, re-checks every second. The member is removed
/// through pod 2, so pod 1 runs no pass that a change asks for: its count of
/// passes asked stays 0, and its re-check sends the device `rc:ssh.revoke`
/// within FR-163's bound.
#[tokio::test]
async fn a_pod_that_drops_the_message_ends_the_grant_at_its_recheck() {
    let (app1, app2) = TestApp::spawn_pair(|s| {
        s.rc.access_bus_drop = true;
        s.rc.access_recheck_secs = 1;
    })
    .await;
    if !wait_bus(&app1, &app2).await {
        eprintln!("skipping: no Redis available");
        return;
    }
    let seeded = app1.seed_tenant("fr163p2sshdrop").await;
    enable_org_ssh(&app1, &seeded).await;
    let mut dev = device(
        &app1,
        &seeded,
        "fr163p2sshdrop-device",
        "100.64.0.69",
        REVOKING,
    )
    .await;
    seen_from(&app2, oid(&dev.agent_id)).await;
    member_holds_ssh(&app2, &seeded).await;
    let mine = granted(&app1, &seeded, &mut dev, &seeded.member).await;
    granted(&app1, &seeded, &mut dev, &seeded.admin).await;
    let changes_here = || {
        let here = passes(&app1);
        here.member.load(Ordering::SeqCst) + here.org.load(Ordering::SeqCst)
    };
    let before = changes_here();
    let rechecked = passes(&app1).recheck.load(Ordering::SeqCst);

    remove(&app2, &seeded, &seeded.member).await;
    told(&mut dev.ws, std::slice::from_ref(&mine), "pod 1's re-check").await;
    reaches(
        || passes(&app1).recheck.load(Ordering::SeqCst),
        rechecked + 1,
        "pod 1's re-check",
    )
    .await;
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
        changes_here(),
        before,
        "pod 1 ran a pass of a change of its own"
    );
}

/// A removal through another pod ends the grant where it is held. The
/// device is on pod 1; the member is removed through pod 2, whose message
/// reaches pod 1, and pod 1's pass sends the device `rc:ssh.revoke` within
/// FR-163's bound, well inside its own re-check's period.
#[tokio::test]
async fn a_removal_through_another_pod_ends_the_grant_where_it_is_held() {
    let (app1, app2) = TestApp::spawn_pair(|s| s.rc.access_recheck_secs = NO_RECHECK_SECS).await;
    if !wait_bus(&app1, &app2).await {
        eprintln!("skipping: no Redis available");
        return;
    }
    let seeded = app1.seed_tenant("fr163p2sshbus").await;
    enable_org_ssh(&app1, &seeded).await;
    let mut dev = device(
        &app1,
        &seeded,
        "fr163p2sshbus-device",
        "100.64.0.70",
        REVOKING,
    )
    .await;
    seen_from(&app2, oid(&dev.agent_id)).await;
    member_holds_ssh(&app2, &seeded).await;
    let mine = granted(&app1, &seeded, &mut dev, &seeded.member).await;
    granted(&app1, &seeded, &mut dev, &seeded.admin).await;
    let asked = held_for(
        &|| passes(&app1).asked.load(Ordering::SeqCst),
        Duration::from_secs(2),
    )
    .await;

    remove(&app2, &seeded, &seeded.member).await;
    told(
        &mut dev.ws,
        std::slice::from_ref(&mine),
        "a removal through another pod",
    )
    .await;
    reaches(
        || passes(&app1).asked.load(Ordering::SeqCst),
        asked + 1,
        "pod 1 ran the pass pod 2 asked for",
    )
    .await;
    assert_eq!(
        passes(&app1).recheck.load(Ordering::SeqCst),
        0,
        "and no re-check of its own"
    );
}
