// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-163 — a person's access ends with their membership of the org, or with
//! their right, through real servers and real sockets.
//!
//! * **Remote control**: a member removed from the org loses their live
//!   session at once, on the pod that holds it and across pods; so does a
//!   member whose role, the role's permissions or the device's allow-list
//!   stops granting it, and an owner whose device is handed to someone else.
//!   Both ends are told `rc:terminate` `admin_terminated` with the limit
//!   `access_ended`, the pod holds no session, and the row and the audit end
//!   with that reason. A pod that never hears about a change ends the session
//!   at its own re-check.
//! * **Ownership** admits a device's owner only while the owner is a member of
//!   the device's org: otherwise their request is refused as a non-member's is.
//! * **Consent** that asks the device's owner asks them only while they are a
//!   member, and a consent link counts only while its recipient is one.
//! * **Tunnels**: a grant that names a person forwards for the devices they own
//!   only while they are a member, read on each forward.
//! * **Overlay**: a rule that names a person matches their devices only while
//!   they are a member, and a removal re-fans the org.
//! * **Tunnel clients** are admitted only while their owner is a member: at the
//!   upgrade, at each open and each forward, on the HTTP routes and at the 60 s
//!   check.
//!
//! Every cell that needs two pods prints "skipping: no Redis available" and
//! returns when the harness has no Redis.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bson::{Document, doc, oid::ObjectId};
use roomler_ai_db::models::consent_request::ConsentRequestStatus;
use roomler_ai_db::models::role::permissions;
use roomler_ai_mod_fleet::consent_consumer::{ConsentConsumerDeps, handle_consent_event};
use roomler_ai_mod_fleet::hub::ConsentEvent;
use roomler_ai_mod_network::tunnel::REJECT_REASON_ORIGIN_REFUSED;
use roomler_ai_mod_network::tunnel_admission::NotAdmitted;
use roomler_ai_remote_control::models::ConsentMode;
use roomler_ai_services::EmailService;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::fixtures::seed::{SeededTenant, SeededUser};
use crate::fixtures::test_app::TestApp;
use crate::member_role_ids_tests::{delta_for, join, node_id_of, peer_ids, settle};
use crate::rc_cross_pod_hangup_tests::{seen_from, terminate_for};
use crate::rc_resume_claim_tests::{
    QUIET, REMOTE_CONTROL, WITHIN, Ws, end_reason, ended, enroll, give_member, hello, next_of, oid,
    open, registered, row, tenant_of, wait_audit, wait_row,
};
use crate::rc_resume_ends_tests::remote;
use crate::rc_resume_rejoin_tests::{controller, live_session, request, wait_bus};
use crate::tunnel_policy_permission_tests::{
    call, connect_tunnel_client, frame_for_flow, owner_creates, person_with_role, send,
};
use crate::tunnel_role_subject_tests::{
    assert_acl_denied, enroll_client, grant, open_session as open_tunnel, request as ask_forward,
};
use crate::tunnel_tests::{
    connect_agent_ws, enroll_agent, open_answer, revoked_then_closed, served_unrevoked,
    tunnel_client_row, wait_agent_online,
};

/// FR-163's bound on an end at a change: a removal, or a change of rights,
/// ends the sessions it does not admit within this.
const ENDS_WITHIN: Duration = Duration::from_secs(10);

/// One pod with no org cap: these cells hold more than one session in an org.
async fn uncapped() -> TestApp {
    TestApp::spawn_with_settings(|s| s.rc.org_session_cap = false).await
}

/// The owner removes `user` from the org, through the route people use.
pub(crate) async fn remove(app: &TestApp, seeded: &SeededTenant, user: &SeededUser) {
    let (status, body) = call(
        app,
        "DELETE",
        &format!("/api/tenant/{}/member/{}", seeded.tenant_id, user.id),
        &seeded.admin.access_token,
        None,
    )
    .await;
    assert_eq!(status, 200, "the owner removes {}: {body}", user.username);
}

/// The person's membership row goes, and nothing else is written: what
/// refuses them from here is the membership alone.
async fn end_membership_row(app: &TestApp, seeded: &SeededTenant, user: &SeededUser) {
    let gone = app
        .db
        .collection::<Document>("tenant_members")
        .delete_one(doc! { "tenant_id": tenant_of(seeded), "user_id": oid(&user.id) })
        .await
        .unwrap();
    assert_eq!(gone.deleted_count, 1, "{}'s membership row", user.username);
}

/// The owner writes `body` to the device's row, as the device dialog does.
async fn put_device(app: &TestApp, seeded: &SeededTenant, agent_id: ObjectId, body: Value) {
    put_device_answered(app, seeded, agent_id, body, 200).await;
}

/// The owner writes `body` to the device's row and is answered `want`.
async fn put_device_answered(
    app: &TestApp,
    seeded: &SeededTenant,
    agent_id: ObjectId,
    body: Value,
    want: u16,
) {
    let (status, answer) = call(
        app,
        "PUT",
        &format!(
            "/api/tenant/{}/agent/{}",
            seeded.tenant_id,
            agent_id.to_hex()
        ),
        &seeded.admin.access_token,
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, want, "the device answers {body}: {answer}");
}

/// The owner hands the device to `owner`.
pub(crate) async fn hand_device(
    app: &TestApp,
    seeded: &SeededTenant,
    agent_id: ObjectId,
    owner: &str,
) {
    put_device(app, seeded, agent_id, json!({ "owner_user_id": owner })).await;
}

/// A role carrying `mask`, minted by the org's owner: its id.
pub(crate) async fn role_with(
    app: &TestApp,
    seeded: &SeededTenant,
    name: &str,
    mask: u64,
) -> String {
    let (status, role) = call(
        app,
        "POST",
        &format!("/api/tenant/{}/role", seeded.tenant_id),
        &seeded.admin.access_token,
        Some(json!({ "name": name, "permissions": mask })),
    )
    .await;
    assert_eq!(status, 200, "the owner mints {name}: {role}");
    role["id"].as_str().expect("a role id").to_string()
}

/// The owner gives `user` the role (`held`), or takes it back.
pub(crate) async fn hold_role(
    app: &TestApp,
    seeded: &SeededTenant,
    role: &str,
    user: &SeededUser,
    held: bool,
) {
    let method = if held { "POST" } else { "DELETE" };
    let (status, body) = call(
        app,
        method,
        &format!(
            "/api/tenant/{}/role/{role}/assign/{}",
            seeded.tenant_id, user.id
        ),
        &seeded.admin.access_token,
        None,
    )
    .await;
    assert_eq!(status, 200, "{method} {role} for {}: {body}", user.username);
}

/// The owner sets the role's permissions to `mask`.
pub(crate) async fn set_mask(app: &TestApp, seeded: &SeededTenant, role: &str, mask: u64) {
    let (status, body) = call(
        app,
        "PUT",
        &format!("/api/tenant/{}/role/{role}", seeded.tenant_id),
        &seeded.admin.access_token,
        Some(json!({ "permissions": mask })),
    )
    .await;
    assert_eq!(status, 200, "{role} takes the mask {mask}: {body}");
}

/// `ws` is told `rc:terminate` for `sid`, naming `admin_terminated` and the
/// limit `access_ended`, within FR-163's bound.
async fn told_access_end(ws: &mut Ws, sid: ObjectId, who: &str, what: &str) {
    let told = terminate_for(ws, sid, ENDS_WITHIN)
        .await
        .unwrap_or_else(|| panic!("{what}: {who} is told within {ENDS_WITHIN:?}"));
    assert_eq!(told["reason"], "admin_terminated", "{what}: {who}: {told}");
    assert_eq!(told["limit"], "access_ended", "{what}: {who}: {told}");
}

/// The end of `sid` at a change: the device and the viewer told, the pod
/// holds no session, and the row ends `admin_terminated`, with the audit's
/// end marked `access_ended`.
async fn ended_for_access(
    app: &TestApp,
    sid: ObjectId,
    agent: &mut Ws,
    viewer: &mut Ws,
    what: &str,
) {
    told_access_end(agent, sid, "the device", what).await;
    told_access_end(viewer, sid, "the viewer", what).await;
    assert!(
        app.state.fleet().rc_hub.session_snapshot(sid).is_none(),
        "{what}: the pod holds no session"
    );
    let r = wait_row(app, sid, what, ended).await;
    assert_eq!(end_reason(&r), Some("admin_terminated"), "{what}: {r}");
    let events = wait_audit(app, sid, "session_ended").await;
    let last = events
        .iter()
        .rev()
        .find(|e| e.get_str("kind") == Ok("session_ended"))
        .expect("the audit's end");
    assert_eq!(last.get_str("limit"), Ok("access_ended"), "{what}: {last}");
}

/// The first `rc:request` naming `sid` the device is sent within 5 s.
async fn request_for(agent: &mut Ws, sid: &Value) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + WITHIN;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        let asked = next_of(agent, "rc:request", left).await?;
        if asked["session_id"] == *sid {
            return Some(asked);
        }
    }
}

/// A public `POST` with no body, as an approve link's page sends it.
async fn post_public(app: &TestApp, path: &str) -> (u16, Value) {
    let resp = app.client.post(app.url(path)).send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

// ─── remote control ─────────────────────────────────────────────────────────

/// A member removed from the org loses their live session at once: the device
/// and the viewer are told `rc:terminate` `admin_terminated` with the limit
/// `access_ended`, the pod holds no session, and the row and the audit end
/// with that reason. Another person's session on another of the org's devices
/// is left as it is.
#[tokio::test]
async fn a_removed_members_live_session_ends_at_once() {
    let app = uncapped().await;
    let seeded = app.seed_tenant("fr163end").await;
    give_member(&app, &seeded, "controller", REMOTE_CONTROL).await;
    let (mine_id, mine_token) = enroll(&app, &seeded, "fr163-end-mine").await;
    let (theirs_id, theirs_token) = enroll(&app, &seeded, "fr163-end-theirs").await;
    let mut mine = hello(&app, &mine_token, &[], &[]).await;
    let mut theirs = hello(&app, &theirs_token, &[], &[]).await;
    let (mut ctl, sid, _) =
        live_session(&app, &seeded.member.access_token, mine_id, &mut mine).await;
    let (_owners_ctl, owners, _) =
        live_session(&app, &seeded.admin.access_token, theirs_id, &mut theirs).await;
    wait_row(&app, sid, "the member's session goes live", open).await;
    wait_row(&app, owners, "the owner's session goes live", open).await;

    remove(&app, &seeded, &seeded.member).await;

    ended_for_access(&app, sid, &mut mine, &mut ctl, "a removal").await;
    tokio::time::sleep(QUIET).await;
    assert!(
        app.state.fleet().rc_hub.session_snapshot(owners).is_some(),
        "another person's session is left as it is"
    );
    assert!(open(&row(&app, owners).await), "and its row is live");
}

/// The removal reaches the pod that holds the session. The device's socket and
/// the viewer's are on pod 1, and the owner removes the member through pod 2:
/// pod 1 ends the session as on one pod, within FR-163's bound.
#[tokio::test]
async fn a_removal_through_another_pod_ends_the_session_where_it_is_held() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    if !wait_bus(&app1, &app2).await {
        eprintln!("skipping: no Redis available");
        return;
    }
    let seeded = app1.seed_tenant("fr163pods").await;
    give_member(&app1, &seeded, "controller", REMOTE_CONTROL).await;
    let (agent_id, token) = enroll(&app1, &seeded, "fr163-pods").await;
    let mut agent = hello(&app1, &token, &[], &[]).await;
    let (mut ctl, sid, _) =
        live_session(&app1, &seeded.member.access_token, agent_id, &mut agent).await;
    wait_row(&app1, sid, "the session goes live", open).await;
    // Pod 2 finds the device on pod 1 by its presence record.
    seen_from(&app2, agent_id).await;

    remove(&app2, &seeded, &seeded.member).await;

    ended_for_access(&app1, sid, &mut agent, &mut ctl, "a removal through pod 2").await;
}

/// A change of rights ends the session it does not admit, each within FR-163's
/// bound and with the same end: the role that grants remote control taken from
/// the member; the role's permissions edited to leave it out; the device's
/// allow-list set to name only someone else; the device handed to someone else
/// while its owner, with no right to control others' devices, holds a session
/// on it, and the same hand-over in an edit that is refused for a field after
/// the owner. The pod re-checks at the default period, so each end is the
/// change's own. An edit that keeps the right is
/// `an_edit_that_keeps_the_right_leaves_the_session_as_it_is`.
#[tokio::test]
async fn a_change_of_rights_ends_the_session_it_does_not_admit() {
    let app = uncapped().await;
    let seeded = app.seed_tenant("fr163rights").await;
    let member = &seeded.member;
    let role = role_with(&app, &seeded, "controller", REMOTE_CONTROL).await;
    hold_role(&app, &seeded, &role, member, true).await;
    let (agent_id, token) = enroll(&app, &seeded, "fr163-rights").await;
    let mut agent = hello(&app, &token, &[], &[]).await;

    // The role taken.
    let (mut ctl, sid, _) = live_session(&app, &member.access_token, agent_id, &mut agent).await;
    hold_role(&app, &seeded, &role, member, false).await;
    ended_for_access(&app, sid, &mut agent, &mut ctl, "the role taken").await;

    // The role's permissions edited to leave it out.
    hold_role(&app, &seeded, &role, member, true).await;
    let (mut ctl, sid, _) = live_session(&app, &member.access_token, agent_id, &mut agent).await;
    set_mask(&app, &seeded, &role, permissions::VIEW_REMOTE_AUDIT).await;
    ended_for_access(
        &app,
        sid,
        &mut agent,
        &mut ctl,
        "the role's permissions edited",
    )
    .await;

    // The device's allow-list names only someone else.
    set_mask(&app, &seeded, &role, REMOTE_CONTROL).await;
    let (mut ctl, sid, _) = live_session(&app, &member.access_token, agent_id, &mut agent).await;
    put_device(
        &app,
        &seeded,
        agent_id,
        json!({ "access_policy": { "allowed_user_ids": [seeded.admin.id] } }),
    )
    .await;
    ended_for_access(&app, sid, &mut agent, &mut ctl, "the device's allow-list").await;

    // The device handed to someone else, while the member who owned it holds a
    // session on it and no right to control others' devices.
    hold_role(&app, &seeded, &role, member, false).await;
    hand_device(&app, &seeded, agent_id, &member.id).await;
    let (mut ctl, sid, _) = live_session(&app, &member.access_token, agent_id, &mut agent).await;
    hand_device(&app, &seeded, agent_id, &seeded.admin.id).await;
    ended_for_access(&app, sid, &mut agent, &mut ctl, "the device handed over").await;

    // The same hand-over in an edit refused for a field after the owner, a
    // tag one character too long: the owner is written, and the session ends.
    hand_device(&app, &seeded, agent_id, &member.id).await;
    let (mut ctl, sid, _) = live_session(&app, &member.access_token, agent_id, &mut agent).await;
    let too_long = "t".repeat(41);
    put_device_answered(
        &app,
        &seeded,
        agent_id,
        json!({ "owner_user_id": seeded.admin.id, "tags": [too_long] }),
        400,
    )
    .await;
    let device = app
        .db
        .collection::<Document>("agents")
        .find_one(doc! { "_id": agent_id })
        .await
        .unwrap()
        .expect("the device's row");
    assert_eq!(
        device.get_object_id("owner_user_id").ok(),
        Some(oid(&seeded.admin.id)),
        "the refused edit wrote the owner before the field it refused"
    );
    ended_for_access(
        &app,
        sid,
        &mut agent,
        &mut ctl,
        "the device handed over in a refused edit",
    )
    .await;
}

/// The access passes `app` has finished: those another pod asked for, and its
/// own re-checks (`RemoteState::access_passes`).
fn passes(app: &TestApp) -> (u64, u64) {
    let counted = &remote(app).access_passes;
    (
        counted.asked.load(Ordering::SeqCst),
        counted.recheck.load(Ordering::SeqCst),
    )
}

/// Waits, within FR-163's bound, until `app` has finished at least `asked`
/// passes another pod asked for and `recheck` re-checks of its own.
async fn passes_reach(app: &TestApp, asked: u64, recheck: u64, what: &str) {
    let deadline = Instant::now() + ENDS_WITHIN;
    loop {
        let (a, r) = passes(app);
        if a >= asked && r >= recheck {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: within {ENDS_WITHIN:?}, {a} of {asked} asked passes and {r} of {recheck} re-checks"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// An edit of a role's permissions that keeps the right leaves the session as
/// it is. The pod re-checks every second, and the session is read once the pod
/// has finished two re-checks since the edit, so a whole pass decided it under
/// the new permissions. The control: an edit that leaves the right out ends it.
#[tokio::test]
async fn an_edit_that_keeps_the_right_leaves_the_session_as_it_is() {
    let app = TestApp::spawn_with_settings(|s| {
        s.rc.org_session_cap = false;
        s.rc.access_recheck_secs = 1;
    })
    .await;
    let seeded = app.seed_tenant("fr163kept").await;
    let member = &seeded.member;
    let role = role_with(&app, &seeded, "controller", REMOTE_CONTROL).await;
    hold_role(&app, &seeded, &role, member, true).await;
    let (agent_id, token) = enroll(&app, &seeded, "fr163-kept").await;
    let mut agent = hello(&app, &token, &[], &[]).await;
    let (mut ctl, sid, _) = live_session(&app, &member.access_token, agent_id, &mut agent).await;

    let (_, rechecked) = passes(&app);
    let kept = REMOTE_CONTROL | permissions::VIEW_REMOTE_AUDIT;
    set_mask(&app, &seeded, &role, kept).await;
    passes_reach(&app, 0, rechecked + 2, "an edit that keeps the right").await;
    assert!(
        app.state.fleet().rc_hub.session_snapshot(sid).is_some(),
        "an edit that keeps the right leaves the session as it is"
    );

    set_mask(&app, &seeded, &role, permissions::VIEW_REMOTE_AUDIT).await;
    ended_for_access(
        &app,
        sid,
        &mut agent,
        &mut ctl,
        "the role's permissions edited",
    )
    .await;
}

/// A change of rights reaches the pod that holds the session. The device's
/// socket and the viewer's are on pod 1, both pods re-check every 2 s, and the
/// owner edits the role's permissions through pod 2. An edit that keeps the
/// right leaves the session live once pod 1 has finished a pass that pod 2's
/// message asked for and two re-checks of its own since the edit. An edit that
/// leaves the right out then ends it, within FR-163's bound.
#[tokio::test]
async fn a_change_of_rights_through_another_pod_reaches_the_pod_that_holds_the_session() {
    let (app1, app2) = TestApp::spawn_pair(|s| s.rc.access_recheck_secs = 2).await;
    if !wait_bus(&app1, &app2).await {
        eprintln!("skipping: no Redis available");
        return;
    }
    let seeded = app1.seed_tenant("fr163podrights").await;
    let member = &seeded.member;
    let role = role_with(&app1, &seeded, "controller", REMOTE_CONTROL).await;
    hold_role(&app1, &seeded, &role, member, true).await;
    let (agent_id, token) = enroll(&app1, &seeded, "fr163-podrights").await;
    let mut agent = hello(&app1, &token, &[], &[]).await;
    let (mut ctl, sid, _) = live_session(&app1, &member.access_token, agent_id, &mut agent).await;
    wait_row(&app1, sid, "the session goes live", open).await;
    // Pod 2 finds the device on pod 1 by its presence record.
    seen_from(&app2, agent_id).await;

    let (asked, rechecked) = passes(&app1);
    let kept = REMOTE_CONTROL | permissions::VIEW_REMOTE_AUDIT;
    set_mask(&app2, &seeded, &role, kept).await;
    passes_reach(
        &app1,
        asked + 1,
        rechecked + 2,
        "an edit that keeps the right",
    )
    .await;
    assert!(
        app1.state.fleet().rc_hub.session_snapshot(sid).is_some(),
        "an edit that keeps the right leaves the session as it is"
    );

    set_mask(&app2, &seeded, &role, permissions::VIEW_REMOTE_AUDIT).await;
    ended_for_access(
        &app1,
        sid,
        &mut agent,
        &mut ctl,
        "the role's permissions edited through pod 2",
    )
    .await;
}

/// A pod that never hears about a change ends the session at its own re-check.
/// Both pods of each pair drop the message a change sends (`access_bus_drop`).
/// The device and the viewer are on pod 1; the role is granted, and the member
/// removed, through pod 2, so no pass a change queues runs on pod 1. At the
/// default period of 60 s the session is live 3 s on, so the message was
/// dropped; at a 2 s period, it ends within FR-163's bound, with the same end.
#[tokio::test]
async fn a_pod_that_drops_the_message_ends_the_session_at_its_recheck() {
    /// A member's live session on pod 1, granted and removed through pod 2: the
    /// device's socket, the viewer's and the session.
    async fn removed_through_pod_2(
        app1: &TestApp,
        app2: &TestApp,
        slug: &str,
    ) -> (Ws, Ws, ObjectId) {
        let seeded = app1.seed_tenant(slug).await;
        give_member(app2, &seeded, "controller", REMOTE_CONTROL).await;
        let (agent_id, token) = enroll(app1, &seeded, slug).await;
        let mut agent = hello(app1, &token, &[], &[]).await;
        let (ctl, sid, _) =
            live_session(app1, &seeded.member.access_token, agent_id, &mut agent).await;
        wait_row(app1, sid, "the session goes live", open).await;
        seen_from(app2, agent_id).await;
        remove(app2, &seeded, &seeded.member).await;
        (agent, ctl, sid)
    }

    let started = Instant::now();
    let (held1, held2) = TestApp::spawn_pair(|s| s.rc.access_bus_drop = true).await;
    let (app1, app2) = TestApp::spawn_pair(|s| {
        s.rc.access_bus_drop = true;
        s.rc.access_recheck_secs = 2;
    })
    .await;
    if !wait_bus(&held1, &held2).await || !wait_bus(&app1, &app2).await {
        eprintln!("skipping: no Redis available");
        return;
    }

    let (_agent, _ctl, held) = removed_through_pod_2(&held1, &held2, "fr163drop60").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    // The first re-check of a pod at the default period is 60 s after its
    // start, so the reading counts only before then.
    if started.elapsed() < Duration::from_secs(55) {
        let live = held1.state.fleet().rc_hub.session_snapshot(held).is_some();
        let r = row(&held1, held).await;
        let what = "at the default period the session is live 3 s on: the message was dropped";
        assert!(live, "{what}: {r}");
    }

    let (mut agent, mut ctl, sid) = removed_through_pod_2(&app1, &app2, "fr163drop2").await;
    ended_for_access(&app1, sid, &mut agent, &mut ctl, "the pod's re-check").await;
}

/// Owning a device admits its owner only while they are a member of the
/// device's org. The control: a member with no right to control others'
/// devices is admitted to the device they own. Removed from the org, their
/// session ends, and their next request is refused exactly as the request of a
/// person who was never a member is.
#[tokio::test]
async fn an_owner_who_is_not_a_member_is_refused_as_a_non_member_is() {
    let app = uncapped().await;
    let seeded = app.seed_tenant("fr163own").await;
    let owner = &seeded.member;
    let outsider = app
        .register_user(
            "outsider@fr163own.test",
            "fr163own_outsider",
            "Outsider",
            "Outsider123!",
            None,
            None,
        )
        .await;
    let (agent_id, token) = enroll(&app, &seeded, "fr163-own").await;
    hand_device(&app, &seeded, agent_id, &owner.id).await;
    let mut agent = hello(&app, &token, &[], &[]).await;

    let (mut ctl, sid, _) = live_session(&app, &owner.access_token, agent_id, &mut agent).await;
    remove(&app, &seeded, owner).await;
    ended_for_access(&app, sid, &mut agent, &mut ctl, "the owner's session").await;

    registered(&app, agent_id).await;
    let mut again = controller(&app, &owner.access_token).await;
    let refused = request(&mut again, agent_id, None).await;
    let mut never = controller(&app, &outsider.access_token).await;
    let never = request(&mut never, agent_id, None).await;
    assert_eq!(never["t"], "rc:error", "{never}");
    assert_eq!(never["code"], "permission_denied", "{never}");
    assert_eq!(
        (&refused["t"], &refused["code"], &refused["message"]),
        (&never["t"], &never["code"], &never["message"]),
        "the owner, not a member, is refused as a person who never was one"
    );
}

// ─── consent ────────────────────────────────────────────────────────────────

/// Consent that asks the device's owner asks them only while they are a member
/// of the device's org. The member's device asks its owner by email: a request
/// while the owner is a member is created asking the owner; once the owner is
/// removed, a request is created asking the person at the device, and the
/// device is sent it.
#[tokio::test]
async fn consent_that_asks_the_owner_asks_them_only_while_they_are_a_member() {
    let app = uncapped().await;
    let seeded = app.seed_tenant("fr163ask").await;
    let owner = &seeded.member;
    let (agent_id, token) = enroll(&app, &seeded, "fr163-ask").await;
    put_device(
        &app,
        &seeded,
        agent_id,
        json!({ "owner_user_id": owner.id, "access_policy": { "consent_mode": "email" } }),
    )
    .await;
    let mut agent = hello(&app, &token, &[], &[]).await;
    registered(&app, agent_id).await;

    let mut first = controller(&app, &seeded.admin.access_token).await;
    let created = request(&mut first, agent_id, None).await;
    assert_eq!(created["t"], "rc:session.created", "{created}");
    assert_eq!(
        created["consent_asks"], "owner",
        "while the owner is a member, the owner is asked: {created}"
    );

    remove(&app, &seeded, owner).await;

    let mut second = controller(&app, &seeded.admin.access_token).await;
    let created = request(&mut second, agent_id, None).await;
    assert_eq!(created["t"], "rc:session.created", "{created}");
    assert_eq!(
        created["consent_asks"], "host",
        "once the owner is not a member, the person at the device is asked: {created}"
    );
    assert!(
        request_for(&mut agent, &created["session_id"])
            .await
            .is_some(),
        "the device is sent the request"
    );
}

/// The token of a consent link to `recipient` on the device, in `state`:
/// `"waiting"`, `"decided"` (approved) or `"expired"` (a minute ago).
async fn consent_link(
    app: &TestApp,
    seeded: &SeededTenant,
    agent_id: ObjectId,
    recipient: ObjectId,
    state: &str,
) -> String {
    let links = &app.state.fleet().consent_requests;
    let ttl_secs = if state == "expired" { -60 } else { 600 };
    let link = links
        .create(
            tenant_of(seeded),
            ObjectId::new(),
            agent_id,
            oid(&seeded.admin.id),
            "Owner".into(),
            recipient,
            ttl_secs,
        )
        .await
        .expect("a consent link");
    if state == "decided" {
        let id = link.id.expect("the link's id");
        let decided = links
            .resolve(id, ConsentRequestStatus::Approved)
            .await
            .unwrap();
        assert!(decided, "the {state} link");
    }
    link.token
}

/// A consent link counts only while its recipient, the device's owner, is a
/// member of the device's org: the link of a person removed from the org is
/// answered as a link that is not there, approving or denying, whatever its
/// state (waiting, decided or expired), and decides nothing. The control: a
/// member's links answer by their state. A waiting one resolves, a decided one
/// was already handled, and an expired one has expired.
#[tokio::test]
async fn a_consent_link_counts_only_while_its_recipient_is_a_member() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr163link").await;
    let (agent_id, _) = enroll(&app, &seeded, "fr163-link").await;
    let links = &app.state.fleet().consent_requests;
    let (removed, member) = (oid(&seeded.member.id), oid(&seeded.admin.id));
    let mut removed_links = Vec::new();
    let mut member_links = Vec::new();
    for state in ["waiting", "decided", "expired"] {
        let token = consent_link(&app, &seeded, agent_id, removed, state).await;
        removed_links.push((state, token));
        member_links.push(consent_link(&app, &seeded, agent_id, member, state).await);
    }
    let not_there = post_public(&app, "/api/consent/no-such-link/approve").await;
    assert_eq!(
        not_there.0, 404,
        "a link that is not there: {}",
        not_there.1
    );

    remove(&app, &seeded, &seeded.member).await;

    for (state, token) in &removed_links {
        for verb in ["approve", "deny"] {
            let answer = post_public(&app, &format!("/api/consent/{token}/{verb}")).await;
            assert_eq!(
                answer, not_there,
                "{verb}: the removed person's {state} link is answered as one that is not there"
            );
        }
    }
    let row = links
        .find_by_token(&removed_links[0].1)
        .await
        .unwrap()
        .expect("the waiting link's row");
    assert_eq!(
        row.status,
        ConsentRequestStatus::Pending,
        "it decided nothing"
    );

    let (status, body) =
        post_public(&app, &format!("/api/consent/{}/approve", member_links[0])).await;
    assert_eq!(status, 200, "a member's waiting link: {body}");
    assert_eq!(body["resolved"], true, "{body}");
    let (status, body) = post_public(&app, &format!("/api/consent/{}/deny", member_links[1])).await;
    assert_eq!(
        (status, body["message"].as_str()),
        (400, Some("This request has already been handled")),
        "a member's decided link: {body}"
    );
    let (status, body) =
        post_public(&app, &format!("/api/consent/{}/approve", member_links[2])).await;
    // The database's TTL index removes an expired row at its own pace.
    let gone = links
        .find_by_token(&member_links[2])
        .await
        .unwrap()
        .is_none();
    if status == 404 && gone {
        eprintln!("the member's expired link was removed by its TTL first: that state went unread");
    } else {
        assert_eq!(
            (status, body["message"].as_str()),
            (400, Some("This request has expired")),
            "a member's expired link: {body}"
        );
    }
}

/// A mail server on a loopback port that takes every message it is sent: its
/// port, and how many messages it took.
async fn mail_sink() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let taken = Arc::new(AtomicUsize::new(0));
    let count = taken.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let count = count.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let _ = write.write_all(b"220 sink\r\n").await;
                let mut in_data = false;
                while let Ok(Some(line)) = lines.next_line().await {
                    let verb = line.to_ascii_uppercase();
                    let answer: &[u8] = if in_data {
                        if line != "." {
                            continue;
                        }
                        in_data = false;
                        count.fetch_add(1, Ordering::SeqCst);
                        b"250 taken\r\n"
                    } else if verb.starts_with("DATA") {
                        in_data = true;
                        b"354 go on\r\n"
                    } else if verb.starts_with("QUIT") {
                        let _ = write.write_all(b"221 bye\r\n").await;
                        return;
                    } else {
                        b"250 ok\r\n"
                    };
                    if write.write_all(answer).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, taken)
}

/// A consent event for a new session on the device, from the org's owner: an
/// approval asked of the device's owner by email or, with a reason, a
/// break-glass notice to them, as the hub sends each.
fn consent_event(
    seeded: &SeededTenant,
    agent_id: ObjectId,
    override_reason: Option<&str>,
) -> ConsentEvent {
    ConsentEvent {
        session_id: ObjectId::new(),
        agent_id,
        tenant_id: tenant_of(seeded),
        controller_user_id: oid(&seeded.admin.id),
        controller_name: "Owner".into(),
        // A break-glass session asks nobody.
        mode: if override_reason.is_some() {
            ConsentMode::Auto
        } else {
            ConsentMode::Email
        },
        timeout_secs: 300,
        override_reason: override_reason.map(str::to_string),
    }
}

/// What a consent event left for its session: request rows, and the
/// notifications that name the session.
async fn consent_left(app: &TestApp, session: ObjectId) -> (u64, u64) {
    let rows = app
        .db
        .collection::<Document>("consent_requests")
        .count_documents(doc! { "session_id": session })
        .await
        .unwrap();
    let notices = app
        .db
        .collection::<Document>("notifications")
        .count_documents(doc! { "source.entity_id": session })
        .await
        .unwrap();
    (rows, notices)
}

/// Nothing goes to a device's owner who is not a member of its org: an
/// approval asked of them and a break-glass notice to them each leave no
/// request row, no mail and no notification. The control: while the owner is
/// a member, the approval leaves its row, and each event its notification and
/// its mail, at the same mail server.
#[tokio::test]
async fn nothing_goes_to_an_owner_who_is_not_a_member() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr163notice").await;
    let (agent_id, _) = enroll(&app, &seeded, "fr163-notice").await;
    hand_device(&app, &seeded, agent_id, &seeded.member.id).await;
    let (port, mails) = mail_sink().await;
    let mut mailer = app.settings.email.clone();
    mailer.api_key = String::new();
    mailer.smtp_host = Some("127.0.0.1".into());
    mailer.smtp_port = Some(port);
    let email = EmailService::from_settings(&mailer).expect("a mailer at the sink");
    let fleet = app.state.fleet();
    let deps = ConsentConsumerDeps {
        agents: fleet.agents.clone(),
        users: fleet.core.users.clone(),
        consent_requests: fleet.consent_requests.clone(),
        push_subscriptions: fleet.core.push_subscriptions.clone(),
        email: Some(Arc::new(email)),
        push: None,
        base_url: app.base_url.clone(),
        notifications: fleet.core.notifications.clone(),
        ws_storage: fleet.core.ws_storage.clone(),
        redis_pubsub: None,
        tenants: fleet.core.tenants.clone(),
    };

    let approval = consent_event(&seeded, agent_id, None);
    let notice = consent_event(&seeded, agent_id, Some("an outage"));
    for event in [&approval, &notice] {
        handle_consent_event(&deps, event)
            .await
            .expect("a member's event");
    }
    assert_eq!(
        consent_left(&app, approval.session_id).await,
        (1, 1),
        "a member is asked: the request row and the notification"
    );
    assert_eq!(
        consent_left(&app, notice.session_id).await,
        (0, 1),
        "a member is told: the notification"
    );
    assert_eq!(mails.load(Ordering::SeqCst), 2, "and mailed both");

    remove(&app, &seeded, &seeded.member).await;

    let approval = consent_event(&seeded, agent_id, None);
    let notice = consent_event(&seeded, agent_id, Some("an outage"));
    for event in [&approval, &notice] {
        handle_consent_event(&deps, event)
            .await
            .expect("the event is handled");
    }
    assert_eq!(
        consent_left(&app, approval.session_id).await,
        (0, 0),
        "an approval asked of an owner who is not a member: no row and no notification"
    );
    assert_eq!(
        consent_left(&app, notice.session_id).await,
        (0, 0),
        "a break-glass notice to them: no notification"
    );
    assert_eq!(mails.load(Ordering::SeqCst), 2, "and no mail");
}

// ─── tunnels and the overlay ────────────────────────────────────────────────

/// A grant whose subject names a person (`user_id`) forwards for the device
/// that person owns only while they are a member of the org, read on each
/// forward: once they are removed, the device's next forward under that grant
/// is refused `acl_denied` on the same open session, while a grant to the
/// device itself and a grant to all users forward.
#[tokio::test]
async fn a_grant_naming_a_person_forwards_for_their_device_while_they_are_a_member() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr163fwd").await;
    let (target_id, target_token) = enroll_agent(&app, &seeded, "mach-fr163fwd-dst", "dst").await;
    let mut target = connect_agent_ws(&app, &target_token, "dst").await;
    wait_agent_online(&app, &seeded, &target_id).await;
    let holder = person_with_role(&app, &seeded, "holder", "member").await;
    let (origin_id, origin_token) =
        enroll_agent(&app, &seeded, "mach-fr163fwd-src", "origin").await;
    let person = json!([{ "kind": "user_id", "id": holder.id }]);
    let device = json!([{ "kind": "agent_id", "id": origin_id }]);
    let everyone = json!([{ "kind": "all_users" }]);
    owner_creates(&app, &seeded, grant("the holder", person, 9000)).await;
    owner_creates(&app, &seeded, grant("the origin device", device, 9001)).await;
    owner_creates(&app, &seeded, grant("everyone", everyone, 9002)).await;
    // The origin device is the holder's. Its owner is read when its socket
    // connects, so the hand-over comes first.
    hand_device(&app, &seeded, oid(&origin_id), &holder.id).await;
    let mut origin = connect_agent_ws(&app, &origin_token, "origin").await;
    wait_agent_online(&app, &seeded, &origin_id).await;
    let session = open_tunnel(&mut origin, &target_id).await;

    ask_forward(&mut origin, &session, 1, 9000).await;
    assert!(
        frame_for_flow(&mut target, "rc:tunnel.tcp.forward", 1)
            .await
            .is_some(),
        "the holder's grant, while the holder is a member"
    );

    remove(&app, &seeded, &holder).await;
    ask_forward(&mut origin, &session, 2, 9000).await;
    assert_acl_denied(
        &mut origin,
        2,
        "the holder's grant, once the holder is not a member",
    )
    .await;
    for (flow, port, what) in [
        (3_u32, 9001, "a grant to the device itself"),
        (4, 9002, "a grant to all users"),
    ] {
        ask_forward(&mut origin, &session, flow, port).await;
        assert!(
            frame_for_flow(&mut target, "rc:tunnel.tcp.forward", flow.into())
                .await
                .is_some(),
            "{what} forwards"
        );
    }
}

/// An overlay rule whose source names a person matches the devices that
/// person owns only while they are a member of the org. Two devices under
/// `enforce`: A, the holder's, and B, the owner's; one rule lets the holder
/// reach B. Removed from the org, the holder's device is told at once that B
/// is gone, and its next join reaches nothing. The device stays in the org.
#[tokio::test]
async fn an_overlay_rule_naming_a_person_matches_their_device_while_they_are_a_member() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr163ovl").await;
    let holder = person_with_role(&app, &seeded, "holder", "member").await;
    let (a_id, a_tok) = enroll_agent(&app, &seeded, "fr163ovl-a", "alpha").await;
    let (b_id, b_tok) = enroll_agent(&app, &seeded, "fr163ovl-b", "bravo").await;
    hand_device(&app, &seeded, oid(&a_id), &holder.id).await;
    let mut a = connect_agent_ws(&app, &a_tok, "alpha").await;
    let mut b = connect_agent_ws(&app, &b_tok, "bravo").await;
    wait_agent_online(&app, &seeded, &a_id).await;
    wait_agent_online(&app, &seeded, &b_id).await;
    join(&mut a, 1).await;
    join(&mut b, 2).await;
    let b_node = node_id_of(&app, &seeded, "fr163ovl-b").await;
    let acl = format!("/api/tenant/{}/overlay-acl", seeded.tenant_id);
    let (status, body) = call(
        &app,
        "PUT",
        &format!("{acl}/mode"),
        &seeded.admin.access_token,
        Some(json!({ "mode": "enforce" })),
    )
    .await;
    assert_eq!(status, 200, "enforce: {body}");
    let (status, body) = call(
        &app,
        "POST",
        &acl,
        &seeded.admin.access_token,
        Some(json!({
            "name": "the holder reaches bravo",
            "sources": [{ "kind": "user_id", "id": holder.id }],
            "via": [{ "kind": "node_id", "id": b_node }],
            "destinations": [{ "cidr": "100.64.0.0/10" }],
        })),
    )
    .await;
    assert_eq!(status, 200, "the rule: {body}");

    let netmap = join(&mut a, 1).await;
    assert_eq!(
        peer_ids(&netmap),
        BTreeSet::from([b_node.clone()]),
        "while the holder is a member, their device reaches B: {netmap}"
    );
    settle(&mut a).await;

    remove(&app, &seeded, &holder).await;
    assert!(
        delta_for(&mut a, &b_node, true, Duration::from_secs(8))
            .await
            .is_some(),
        "the removal tells the holder's device that B is gone"
    );
    let netmap = join(&mut a, 1).await;
    assert!(
        peer_ids(&netmap).is_empty(),
        "and its next join reaches nothing: {netmap}"
    );
    drop(b);
}

/// A tunnel client acts for its owner, so it is admitted only while its owner
/// is a member of its org, wherever the admission rule is asked. The member's
/// membership row goes and nothing else is written. Then the client's next
/// forward on its open session is refused for its origin, its next open is
/// answered `origin_revoked`, its renewal and the agent roster answer 401, a
/// new upgrade is told `rc:tunnel.revoked`, and its socket is told
/// `rc:tunnel.revoked` and closed at its 60 s check (waited for here at most
/// 75 s). Each says the owner's reason. A client whose owner is a member is
/// served past its own check and renews.
#[tokio::test]
async fn a_tunnel_client_is_admitted_only_while_its_owner_is_a_member() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("fr163tc").await;
    let tid = tenant_of(&seeded);
    let owner_not_member = NotAdmitted::OwnerNotMember.reason();
    let everyone = json!([{ "kind": "all_users" }]);
    owner_creates(&app, &seeded, grant("everyone", everyone, 9000)).await;
    let (exit_id, exit_token) = enroll_agent(&app, &seeded, "mach-fr163tc-exit", "exit").await;
    let mut exit = connect_agent_ws(&app, &exit_token, "exit").await;
    wait_agent_online(&app, &seeded, &exit_id).await;

    // The owner's client, connected first, so its check is due no later than
    // the member's.
    let (theirs_id, theirs_token) =
        enroll_client(&app, &seeded, &seeded.admin, "mach-fr163tc-theirs").await;
    let theirs_cid = oid(&theirs_id);
    let mut theirs = connect_tunnel_client(&app, &theirs_token).await;
    served_unrevoked(&mut theirs)
        .await
        .expect("the upgrade admits the owner's client");
    let seen_at_connect = tunnel_client_row(&app, tid, theirs_cid).await.last_seen_at;

    let (_, mine_token) = enroll_client(&app, &seeded, &seeded.member, "mach-fr163tc-mine").await;
    let mut mine = connect_tunnel_client(&app, &mine_token).await;
    let checked_by = tokio::time::Instant::now() + Duration::from_secs(75);
    let session = open_tunnel(&mut mine, &exit_id).await;
    ask_forward(&mut mine, &session, 1, 9000).await;
    assert!(
        frame_for_flow(&mut exit, "rc:tunnel.tcp.forward", 1)
            .await
            .is_some(),
        "while its owner is a member, the client's forward reaches the exit"
    );

    end_membership_row(&app, &seeded, &seeded.member).await;

    // Each forward on the open session.
    ask_forward(&mut mine, &session, 2, 9000).await;
    let reject = frame_for_flow(&mut mine, "rc:tunnel.tcp.reject", 2)
        .await
        .expect("the forward is refused");
    assert_eq!(reject["kind"], "acl_denied", "{reject}");
    assert_eq!(
        reject["reason"].as_str(),
        Some(format!("{REJECT_REASON_ORIGIN_REFUSED}: {owner_not_member}").as_str()),
        "{reject}"
    );
    // Each open on the socket.
    send(
        &mut mine,
        json!({ "t": "rc:tunnel.open", "agent_id": exit_id, "transport": "webrtc-dc-v1" }),
    )
    .await;
    let answer = open_answer(&mut mine).await;
    assert_eq!(
        (
            answer["t"].as_str(),
            answer["code"].as_str(),
            answer["message"].as_str()
        ),
        (
            Some("rc:error"),
            Some("origin_revoked"),
            Some(owner_not_member)
        ),
        "{answer}"
    );
    // The HTTP routes.
    for (route, req) in [
        (
            "the renewal",
            app.auth_post("/api/tunnel-client/renew", &mine_token),
        ),
        (
            "the agent roster",
            app.auth_get("/api/tunnel-client/agents", &mine_token),
        ),
    ] {
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        assert_eq!(
            (status, body["message"].as_str()),
            (401, Some(owner_not_member)),
            "{route}: {body}"
        );
    }
    // A new upgrade.
    let mut again = connect_tunnel_client(&app, &mine_token).await;
    let told = revoked_then_closed(&mut again, tokio::time::Instant::now() + WITHIN).await;
    assert_eq!(told.as_deref(), Ok(owner_not_member), "a new upgrade");
    // The socket's own check, read the whole time beside the other client's.
    let reader = tokio::spawn(async move { revoked_then_closed(&mut mine, checked_by).await });

    // The owner's client is served until its check has run (its
    // `last_seen_at` moved), and past it, and renews.
    loop {
        served_unrevoked(&mut theirs)
            .await
            .expect("the owner's client is served");
        if tunnel_client_row(&app, tid, theirs_cid).await.last_seen_at > seen_at_connect {
            break;
        }
        assert!(
            tokio::time::Instant::now() < checked_by,
            "the owner's client's check ran within 75 s"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    served_unrevoked(&mut theirs)
        .await
        .expect("the owner's client is served past its check");
    let renewed = app
        .auth_post("/api/tunnel-client/renew", &theirs_token)
        .send()
        .await
        .unwrap();
    assert_eq!(renewed.status().as_u16(), 200, "the owner's client renews");

    let told = reader.await.expect("the reader ends");
    assert_eq!(told.as_deref(), Ok(owner_not_member), "the 60 s check");
}
