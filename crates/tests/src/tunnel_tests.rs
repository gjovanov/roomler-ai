// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! Phase 5 — tunnel subsystem integration tests.
//!
//! Covers the REST + ACL surface end-to-end against a live `TestApp`.
//! Higher-leverage than unit tests in `crates/tunnel-core/` because
//! it exercises the full request → DAO → response cycle (incl. JSON
//! adjacent-tagged serde for `PolicySubject` / `PolicyTarget` /
//! `DestinationRule`), the cross-tenant gate, and the tunnel-client
//! enrollment idempotence the rehydrate path is supposed to guarantee.
//!
//! Tests:
//!
//! * `policy_crud_round_trips` — POST → GET list → GET one → PUT →
//!   GET one (verifies update applied) → DELETE → gone-from-listing.
//!   Locks the policy CRUD wire shape (`{kind, id}` subjects) that the
//!   admin UI consumes; a serde drift on any of the adjacently-tagged
//!   enums (e.g. someone renames `kind` to `t`) would break the admin
//!   UI silently — this catches it server-side first.
//!
//! * `tunnel_client_enrollment_idempotent_on_same_machine_id` —
//!   enrol → enrol again with the same `machine_id` → assert the
//!   second response carries the same `tunnel_client_id`. Locks the
//!   `find_by_tenant_and_machine` + `rehydrate` path. Without this
//!   the operator who re-runs `roomler enroll` after a config
//!   loss would mint a fresh row each time and the listing UI would
//!   show ghosts.
//!
//! * `cross_tenant_enrollment_rejected` — admin from tenant A
//!   cannot issue an enrollment token for tenant B. Validates the
//!   `is_member` gate at the route level. Sev0 per the tunnel
//!   architecture (cross-tenant boundary is the only defence
//!   against an admin in tenant A exfiltrating an enrollment token
//!   that grants tunnel access into tenant B's agents).
//!
//! * `the_check_closes_a_socket_the_rule_refuses_within_one_period` (#4574)
//!   — the 60 s check applies the upgrade's rule (`tunnel_admission::refusal`):
//!   a socket per refusal the rule gives is told `rc:tunnel.revoked` with the
//!   rule's reason and closed within one period, and a socket the rule admits
//!   is still served once its check has run.
//!
//! * `a_tunnel_clients_open_asks_the_admission_rule` (#4574) — each
//!   `rc:tunnel.open` asks the same rule, with the generation the socket was
//!   admitted at: an open the rule refuses is answered `rc:error` with code
//!   `origin_revoked` and the rule's reason, and a socket the rule admits opens.
//!
//! * `the_upgrade_tells_a_client_refused_for_its_row_the_rules_own_reason`
//!   (#4671) — the upgrade asks the same rule, with the token it is handed: a
//!   connect the rule refuses reads `rc:tunnel.revoked` with the rule's
//!   reason, for a deleted, quarantined or unenrolled row its own, then the
//!   close 4003.
//!
//! * `agent_originates_tunnel_authorized_and_relayed_to_target` (P3b-2)
//!   — an agent drives the tunnel-CLIENT role over its own agent WS
//!   (`Principal::Agent`), opens a tunnel to another agent, and the
//!   server authorizes it (via an `all_users` policy) + relays the TCP
//!   forward to the target. Locks the identity-model-(b) origination
//!   path end-to-end.
//!
//! * `an_exit_is_asked_to_close_the_connection_of_a_session_the_server_ends`
//!   (#4542) — the originator's own `rc:tunnel.terminate`, relayed to the
//!   exit, carries `close_connection: false`; once the server ends the
//!   originating agent (its device removed), the teardown's terminate carries
//!   `close_connection: true`.
//!
//! * `a_removal_ends_the_devices_tunnel_sessions_within_its_bound` (#4670) —
//!   the server ends a removed device's control socket within its bound, and
//!   the socket's teardown ends every tunnel session the device holds: each
//!   exit of a session it opened is told `close_connection: true`, and the
//!   client of a session it is the exit of is told the session ended.
//!
//! * `the_exits_frames_reach_its_sessions_client_and_again_after_it_reconnects`
//!   (#4608) — one frame of each kind the server relays from a session's exit
//!   reaches the session's client, and again from the exit's next control
//!   socket after it reconnects within `rc.tunnel_grace_secs`.
//!
//! * `a_tunnel_client_that_reads_stays_connected_while_the_exit_relays_to_it`
//!   (#4662) — a tunnel client's own socket takes a burst of 768 frames from
//!   a session's exit (256 flows, three frames each), in order, and one frame
//!   of each relayed kind, and stays connected, its queue still registered.
//!
//! * `agent_tunnel_open_cross_tenant_rejected` (P3b-2) — the cross-tenant
//!   wall holds for an agent origin (a tenant-1 agent must not open a
//!   tunnel to a tenant-2 agent).
//!
//! * `an_open_from_an_agent_origin_whose_row_is_refused_is_answered_origin_revoked`
//!   (#4639) — step 3b asks fleet's rule for devices about the originating
//!   device's own row: a row it refuses (quarantined, deleted, or both), written
//!   while the device is connected, is answered `rc:error` `origin_revoked` with
//!   the rule's reason, and no session starts.
//!
//! * `an_open_from_an_agent_origin_whose_row_is_gone_is_answered_origin_lookup_failed`
//!   (#4639) — a row that cannot be read, here gone outright, is answered
//!   `origin_lookup_failed`, which every client retries, and no session starts.
//!
//! * `a_forward_from_an_origin_the_server_has_ended_is_refused_and_its_exit_hears_nothing`
//!   (#4749) — once the server has ended a device origin's connection, its next
//!   forward is refused `acl_denied` with `origin refused`, and audited, and the
//!   session's exit hears nothing more from its side: no forward, no SDP offer,
//!   ICE or QUIC candidate.
//!
//! * `a_forward_from_a_device_is_refused_while_its_row_refuses_it_or_cannot_be_read`
//!   (#4749) — a device origin's forward reads its row: quarantined or deleted
//!   refuses it with fleet's reason, a row that cannot be read refuses it too,
//!   and none of it ends the session, whose next forward goes through once the
//!   row is back.
//!
//! * `a_forward_from_a_deleted_tunnel_client_is_refused_before_its_sockets_next_check`
//!   (#4749) — a tunnel client's forward asks the admission rule about its row:
//!   once the client is deleted, its next forward is refused with the rule's
//!   reason before its socket's 60 s check has run.
//!
//! * `a_forward_from_a_live_origin_is_admitted_as_before` (#4749) — the
//!   control: a live device's forward (to another device, and to itself) and a
//!   live tunnel client's reach the exit.
//!
//! * `agent_daemon_originated_forward_reaches_target` (P3b-2 PR-C) — the
//!   DAEMON consumer end-to-end: origin A's REAL signaling loop runs with a
//!   `TunnelClientHub`, the test drives `create_forward` on it (the LocalAPI
//!   verb's path), and then polls `flows()` until the flow reports its
//!   NEGOTIATED transport — which the per-session source records only when it
//!   yields `rc:tunnel.opened` to the driver. That proves the whole consumer
//!   path: `create_forward` → nonce-stamped `rc:tunnel.open` → server
//!   `Principal::Agent` authz (all_users policy) → `rc:tunnel.opened` demuxed
//!   BACK BY NONCE. Also asserts `flows()` reflects the flow + `kill_flow`
//!   tears it down. (Target B stays online so the open passes the server's
//!   target-online check.)
//!
//! * `tunnel_grace_defers_then_terminates_when_target_stays_offline` (R3) — with
//!   `rc.tunnel_grace_secs > 0`, dropping the TARGET agent's WS does NOT
//!   immediately push `rc:tunnel.terminate` to the client; the server holds the
//!   session for the window and terminates only after the agent stays offline.
//!
//! * `tunnel_grace_reregister_cancels_terminate` (R3) — the target re-registers
//!   inside the window and the pending terminate is cancelled, so the client's
//!   session survives the control-WS blip (the server half of peer-survival).
//!
//! The assertion deliberately stops at the OPEN handshake. The subsequent
//! WebRTC DC data plane (peer build → SDP offer → answer → DC pool → TCP byte
//! exchange) is NOT covered here — the in-process ICE flakiness in
//! `agent_tests::agent_answers_sdp_offer_with_real_webrtc_peer` (see its
//! "best-effort" comment) makes it too unstable for CI without a TURN fixture.
//! The flow is killed right after the open, before that data plane; the
//! byte-level round-trip is validated on real hosts via the `tunnel-fleet-test`
//! field gate.

use crate::fixtures::test_app::TestApp;
use crate::tunnel_policy_permission_tests::{
    Ws as TunnelWs, connect_tunnel_client, frame_for_flow,
};
use futures::{SinkExt, StreamExt};
use roomler_ai_mod_fleet::hub::REMOVED_CLOSE_WITHIN;
use roomlerd::config::AgentConfig;
use roomlerd::encode::EncoderPreference;
use roomlerd::tunnel::client_mgr::TunnelClientHub;
use roomlerd::{enrollment, signaling};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};
use tunnel_core::transport::webrtc_dc::Gather;

#[tokio::test]
async fn policy_crud_round_trips() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("tunnel-policy-crud").await;

    // --- CREATE ---
    // Subjects: the seeded admin user.
    // Targets: AllAgents (catch-all — tenant-wide).
    // Allowlist: one rule allowing the loopback range on a high port.
    // Wire shape locks (see crates/remote_control/src/models.rs):
    //   - HostPattern: adjacently-tagged `{kind, value}`,
    //     variants snake_cased — `cidr` / `exact` / `wildcard`.
    //   - PolicySubject: internally-tagged `{kind, id}` — `kind` names
    //     the variant (`user_id` / `role_id` / `tunnel_client_id` /
    //     `agent_id` / `all_users`) and the data field is ALWAYS `id`
    //     (`#[serde(rename = "id")]`), NOT the kind's own name. Locked
    //     against the admin UI, which posts `{kind, id}` (see
    //     ui/src/stores/tunnelPolicies.ts). `all_users` is a bare
    //     `{kind: "all_users"}` unit.
    //   - PolicyTarget: internally-tagged the same way — `{kind, id}`
    //     for `agent_id`, bare `{kind}` for `all_agents`.
    let create_body = json!({
        "name": "loopback-test",
        "subjects": [
            { "kind": "user_id", "id": seeded.admin.id }
        ],
        "targets": [
            { "kind": "all_agents" }
        ],
        "allowlist": [
            {
                "host_pattern": { "kind": "cidr", "value": "127.0.0.0/8" },
                "port_range": { "low": 9000, "high": 9999 }
            }
        ],
        "max_concurrent_flows": 32,
        "max_bytes_per_session": 1048576
    });
    let created: Value = app
        .auth_post(
            &format!("/api/tenant/{}/tunnel-policy", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .json(&create_body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let policy_id = created["id"]
        .as_str()
        .expect("policy id in create response");
    assert_eq!(created["name"].as_str(), Some("loopback-test"));
    assert_eq!(
        created["tenant_id"].as_str(),
        Some(seeded.tenant_id.as_str()),
        "policy must be tenant-scoped"
    );
    assert_eq!(
        created["max_concurrent_flows"].as_u64(),
        Some(32),
        "max_concurrent_flows round-trips"
    );

    // --- LIST ---
    let list: Value = app
        .auth_get(
            &format!("/api/tenant/{}/tunnel-policy", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = list["items"].as_array().expect("items in list response");
    assert_eq!(items.len(), 1, "exactly one policy");
    assert_eq!(items[0]["id"].as_str(), Some(policy_id));

    // --- GET one ---
    let fetched: Value = app
        .auth_get(
            &format!(
                "/api/tenant/{}/tunnel-policy/{}",
                seeded.tenant_id, policy_id
            ),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fetched["name"].as_str(), Some("loopback-test"));
    // Adjacent-tag wire-shape lock: the allowlist must round-trip with
    // the exact `kind` discriminator the admin UI's TypeScript expects.
    let allowlist = fetched["allowlist"].as_array().expect("allowlist array");
    assert_eq!(allowlist.len(), 1);
    assert_eq!(
        allowlist[0]["host_pattern"]["kind"].as_str(),
        Some("cidr"),
        "host_pattern.kind must serialise as adjacently-tagged 'cidr'"
    );
    assert_eq!(
        allowlist[0]["host_pattern"]["value"].as_str(),
        Some("127.0.0.0/8")
    );

    // --- UPDATE (rename + clear max_concurrent_flows via null) ---
    let update_body = json!({
        "name": "loopback-renamed",
        "max_concurrent_flows": null
    });
    let updated: Value = app
        .auth_put(
            &format!(
                "/api/tenant/{}/tunnel-policy/{}",
                seeded.tenant_id, policy_id
            ),
            &seeded.admin.access_token,
        )
        .json(&update_body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        updated["name"].as_str(),
        Some("loopback-renamed"),
        "update must apply"
    );
    assert!(
        updated["max_concurrent_flows"].is_null(),
        "max_concurrent_flows null clears the ceiling"
    );
    // Subjects/targets/allowlist were OMITTED in the update body —
    // they must be unchanged (locks the partial-update semantic).
    let allowlist_after = updated["allowlist"]
        .as_array()
        .expect("allowlist still present");
    assert_eq!(
        allowlist_after.len(),
        1,
        "omitted fields must NOT be cleared by partial update"
    );

    // --- DELETE ---
    let resp = app
        .auth_delete(
            &format!(
                "/api/tenant/{}/tunnel-policy/{}",
                seeded.tenant_id, policy_id
            ),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "delete returns 2xx; got {}",
        resp.status()
    );

    // --- After delete: removal is FINAL on every per-policy route (#1829) ---
    // `soft_delete` sets `deleted_at` and the row stays as a tombstone. The
    // listing the admin UI reads and the forward gate's compile set
    // (`list_for_tenant` / `list_active_for_tenant`) filter `deleted_at:
    // null`, and the per-id lookup now agrees with them: GET-one is a 404,
    // PUT is a 404 and writes nothing, a repeat DELETE is a 404. This
    // assertion once said "GET-one still returns the tombstone — a deferred
    // API-semantics call"; #1824 made that call for agents, and a deleted
    // POLICY has even less business being served or edited.
    //
    // Negative control (recorded on the PR): with the `deleted_at` predicate
    // taken out of the lookup this fails at "GET of a removed policy" with
    // 200; with it taken out of the write filter, at "a write must not land
    // on a tombstone".
    use bson::{Bson, doc, oid::ObjectId};
    use roomler_ai_services::dao::base::DaoError;
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let pid = ObjectId::parse_str(policy_id).unwrap();
    let policies = app.db.collection::<bson::Document>("tunnel_policies");
    let row = policies
        .find_one(doc! { "_id": pid })
        .await
        .unwrap()
        .expect("a deleted policy tombstones in place");
    let removed_at = match row.get("deleted_at") {
        Some(Bson::DateTime(at)) => *at,
        other => panic!("tombstone must carry a removal time, got {other:?}"),
    };
    let one = format!(
        "/api/tenant/{}/tunnel-policy/{}",
        seeded.tenant_id, policy_id
    );

    // GET: 404, exactly like a bogus id.
    let resp = app
        .auth_get(&one, &seeded.admin.access_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 404, "GET of a removed policy");

    // PUT: 404 — and nothing lands on the tombstone (the earlier PUT left
    // the name at `loopback-renamed`; that is what the row must still say).
    let resp = app
        .auth_put(&one, &seeded.admin.access_token)
        .json(&json!({ "name": "zombie" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 404, "PUT on a removed policy");
    let row = policies
        .find_one(doc! { "_id": pid })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.get_str("name").unwrap(),
        "loopback-renamed",
        "the PUT must not land on the tombstone"
    );

    // The writes are live-scoped on their own, not only behind the routes'
    // lookup ("a gate applies at every entry point, or it is a courtesy").
    let network = app.state.network();
    assert!(
        !network
            .tunnel_policies
            .update(tid, pid, Some("dao".into()), None, None, None, None, None)
            .await
            .unwrap(),
        "a write must not land on a tombstone"
    );
    // The removal time is written once: a repeat tombstoning is a no-op.
    assert!(!network.tunnel_policies.soft_delete(tid, pid).await.unwrap());
    let row = policies
        .find_one(doc! { "_id": pid })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.get_datetime("deleted_at").unwrap(), &removed_at);
    assert_eq!(row.get_str("name").unwrap(), "loopback-renamed");

    // The two lookups differ by NAME: LIVE is NotFound, ANY still sees the
    // tombstone (the reader an audit log of this policy would need).
    assert!(matches!(
        network.tunnel_policies.find_live_in_tenant(tid, pid).await,
        Err(DaoError::NotFound)
    ));
    assert!(
        network
            .tunnel_policies
            .find_any_in_tenant(tid, pid)
            .await
            .unwrap()
            .deleted_at
            .is_some()
    );

    // The gate's compile input no longer carries it — a deleted policy is
    // never COMPILED, and the evaluator would skip it even if it were
    // (`tunnel_core::policy`, locked by `soft_deleted_policy_is_ignored`).
    let active = network
        .tunnel_policies
        .list_active_for_tenant(tid)
        .await
        .unwrap();
    assert!(
        active.iter().all(|p| p.id != Some(pid)),
        "a deleted policy must not reach the forward gate"
    );

    // A repeat DELETE is a 404 — the same answer the listing gives, and the
    // one that leaves the removal time alone.
    let resp = app
        .auth_delete(&one, &seeded.admin.access_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 404, "a repeat DELETE");

    // --- LIST after delete → policy gone from the active listing ---
    let list_after: Value = app
        .auth_get(
            &format!("/api/tenant/{}/tunnel-policy", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let remaining = list_after["items"].as_array().expect("items after delete");
    assert!(
        remaining
            .iter()
            .all(|p| p["id"].as_str() != Some(policy_id)),
        "soft-deleted policy must not appear in the active listing"
    );
}

/// #1829 — the live predicate is `deleted_at: null`, which is null OR
/// ABSENT: a row that never carried the field was never tombstoned, and it is
/// the predicate the listing and the gate's compile set use, so the three
/// views agree by construction. `tunnel_policies` has no `$type: "null"`
/// partial index to mirror (no unique index at all — only the plain
/// `(tenant_id, deleted_at)` compound that serves this very equality); a
/// `$type` predicate here would 404 a live policy whose field is missing and
/// drop it from the per-id view while the gate still compiled it.
#[tokio::test]
async fn a_live_tunnel_policy_whose_deleted_at_field_is_absent_is_still_live() {
    use bson::{doc, oid::ObjectId};

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("tunnel-policy-absent").await;
    let admin = &seeded.admin.access_token;
    let created: Value = app
        .auth_post(
            &format!("/api/tenant/{}/tunnel-policy", seeded.tenant_id),
            admin,
        )
        .json(&json!({
            "name": "absent-field",
            "subjects": [{ "kind": "all_users" }],
            "targets": [{ "kind": "all_agents" }],
            "allowlist": [{
                "host_pattern": { "kind": "cidr", "value": "127.0.0.0/8" },
                "port_range": { "low": 9000, "high": 9999 }
            }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let policy_id = created["id"].as_str().expect("policy id").to_string();
    let pid = ObjectId::parse_str(&policy_id).unwrap();
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let one = format!(
        "/api/tenant/{}/tunnel-policy/{}",
        seeded.tenant_id, policy_id
    );

    app.db
        .collection::<bson::Document>("tunnel_policies")
        .update_one(doc! { "_id": pid }, doc! { "$unset": { "deleted_at": "" } })
        .await
        .unwrap();

    let resp = app.auth_get(&one, admin).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200, "GET: absent is live");
    let resp = app
        .auth_put(&one, admin)
        .json(&json!({ "name": "still-here" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "PUT: absent is live");
    let list: Value = app
        .auth_get(
            &format!("/api/tenant/{}/tunnel-policy", seeded.tenant_id),
            admin,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        list["items"].as_array().unwrap().len(),
        1,
        "the listing agrees"
    );
    let active = app
        .state
        .network()
        .tunnel_policies
        .list_active_for_tenant(tid)
        .await
        .unwrap();
    assert!(
        active.iter().any(|p| p.id == Some(pid)),
        "the gate still compiles it"
    );
}

/// Enrol a tunnel client the way the CLI does: an admin mints the enrollment
/// token, the client exchanges it. Returns the new row's id.
async fn enroll_tunnel_client(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    machine_id: &str,
    machine_name: &str,
) -> String {
    enroll_tunnel_client_with_token(app, seeded, machine_id, machine_name)
        .await
        .0
}

/// [`enroll_tunnel_client`], with the client's token: `(id, token)`.
pub(crate) async fn enroll_tunnel_client_with_token(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    machine_id: &str,
    machine_name: &str,
) -> (String, String) {
    let et: Value = app
        .auth_post(
            &format!(
                "/api/tenant/{}/tunnel-client/enroll-token",
                seeded.tenant_id
            ),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let enrolled: Value = app
        .client
        .post(format!("{}/api/tunnel-client/enroll", app.base_url))
        .json(&json!({
            "enrollment_token": et["enrollment_token"].as_str().expect("enrollment_token"),
            "machine_id": machine_id,
            "machine_name": machine_name,
            "os": "linux",
            "client_version": "0.3.0-test"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    (
        enrolled["tunnel_client_id"]
            .as_str()
            .expect("tunnel_client_id in enroll response")
            .to_string(),
        enrolled["tunnel_client_token"]
            .as_str()
            .expect("tunnel_client_token in enroll response")
            .to_string(),
    )
}

/// #1829 — removal is FINAL on the per-client routes, not only in the
/// listing. `find_by_id_in_tenant` filtered `{_id, tenant_id}` and nothing
/// else, so after `DELETE …/tunnel-client/{id}` the tombstone still took
/// `PUT` (rename, display name, tags) and a repeat `DELETE` re-ran the whole
/// removal on it. The lookup both routes sit on is live-scoped now, and so
/// are the admin setters underneath it. (There is no `GET …/{id}` for tunnel
/// clients — the listing is the only read.)
///
/// Negative control (recorded on the PR): with the `deleted_at` predicate
/// taken out of the lookup this fails at "PUT on a removed client" with 200;
/// with it taken out of the setters' filter, at "a setter must not land on a
/// tombstone".
#[tokio::test]
async fn a_removed_tunnel_client_is_a_404_on_its_per_client_routes() {
    use bson::{Bson, doc, oid::ObjectId};
    use roomler_ai_services::dao::base::DaoError;

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("tunnel-client-gone").await;
    let admin = seeded.admin.access_token.clone();
    let client_id = enroll_tunnel_client(&app, &seeded, "mach-tcgone-A", "Gone laptop").await;
    let one = format!(
        "/api/tenant/{}/tunnel-client/{}",
        seeded.tenant_id, client_id
    );
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let cid = ObjectId::parse_str(&client_id).unwrap();
    let clients = app.db.collection::<bson::Document>("tunnel_clients");

    // The positive control: the LAST write before the removal — what the
    // tombstone must still say after every write below it has been refused.
    let resp = app
        .auth_put(&one, &admin)
        .json(&json!({ "tags": ["before"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        200,
        "control: settings write on a live client"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["client"]["tags"], json!(["before"]));

    // Remove it.
    let resp = app.auth_delete(&one, &admin).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["deleted"], true);

    // The row is a TOMBSTONE, not gone — the case the bug lived in.
    let row = clients
        .find_one(doc! { "_id": cid })
        .await
        .unwrap()
        .expect("a removed tunnel client tombstones in place");
    let removed_at = match row.get("deleted_at") {
        Some(Bson::DateTime(at)) => *at,
        other => panic!("tombstone must carry a removal time, got {other:?}"),
    };

    // PUT: 404, exactly like a bogus id — and none of its three writes
    // reaches the tombstone.
    let resp = app
        .auth_put(&one, &admin)
        .json(&json!({ "name": "zombie", "display_name": "Zombie", "tags": ["after"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 404, "PUT on a removed client");
    let row = clients
        .find_one(doc! { "_id": cid })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.get_str("name").unwrap(), "Gone laptop");
    assert!(row.get("display_name").is_none());
    assert_eq!(
        row.get_array("tags").unwrap(),
        &vec![Bson::String("before".into())],
        "the settings write must not land on the tombstone"
    );

    // The setters are live-scoped on their own, not only behind the route's
    // lookup ("a gate applies at every entry point, or it is a courtesy").
    let network = app.state.network();
    assert!(
        !network
            .tunnel_clients
            .set_tags(tid, cid, &["dao".into()])
            .await
            .unwrap(),
        "a setter must not land on a tombstone"
    );
    assert!(
        !network
            .tunnel_clients
            .rename(tid, cid, "dao")
            .await
            .unwrap()
    );
    // The removal time is written once: a repeat tombstoning is a no-op.
    assert!(!network.tunnel_clients.soft_delete(tid, cid).await.unwrap());
    let row = clients
        .find_one(doc! { "_id": cid })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.get_datetime("deleted_at").unwrap(), &removed_at);
    assert_eq!(row.get_str("name").unwrap(), "Gone laptop");

    // The two lookups differ by NAME. LIVE is NotFound; ANY still sees the
    // tombstone — the contract the tunnel WS connect-time check and the 60 s
    // revocation poll rely on to send the typed `rc:tunnel.revoked` (a LIVE
    // read there would turn a removal into "lookup failed; keeping
    // connection open").
    assert!(matches!(
        network.tunnel_clients.find_live_in_tenant(tid, cid).await,
        Err(DaoError::NotFound)
    ));
    assert!(
        network
            .tunnel_clients
            .find_any_in_tenant(tid, cid)
            .await
            .unwrap()
            .deleted_at
            .is_some()
    );

    // A repeat DELETE is a 404 — the same answer the listing gives, and the
    // one that leaves the state alone (re-finding the tombstone would re-run
    // the overlay release and re-stamp the removal time).
    let resp = app.auth_delete(&one, &admin).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 404, "a repeat DELETE");

    // The two views agree: gone from the listing too.
    let list: Value = app
        .auth_get(
            &format!("/api/tenant/{}/tunnel-client", seeded.tenant_id),
            &admin,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 0);
}

/// #1829 — the live predicate is `deleted_at: null` (null OR ABSENT), the
/// one every live listing on `tunnel_clients` uses, so the per-id view and
/// the listing agree by construction. The collection's unique index is
/// unconditional (re-enrolling a machine rehydrates its tombstone, as for
/// agents), so no `$type: "null"` partial-index rule binds here; in a query
/// that spelling would 404 a live client whose field is missing.
#[tokio::test]
async fn a_live_tunnel_client_whose_deleted_at_field_is_absent_is_still_live() {
    use bson::{doc, oid::ObjectId};

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("tunnel-client-absent").await;
    let admin = &seeded.admin.access_token;
    let client_id = enroll_tunnel_client(&app, &seeded, "mach-tcabsent-A", "Absent laptop").await;
    let cid = ObjectId::parse_str(&client_id).unwrap();
    let one = format!(
        "/api/tenant/{}/tunnel-client/{}",
        seeded.tenant_id, client_id
    );

    app.db
        .collection::<bson::Document>("tunnel_clients")
        .update_one(doc! { "_id": cid }, doc! { "$unset": { "deleted_at": "" } })
        .await
        .unwrap();

    let resp = app
        .auth_put(&one, admin)
        .json(&json!({ "tags": ["still-here"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "PUT: absent is live");
    let list: Value = app
        .auth_get(
            &format!("/api/tenant/{}/tunnel-client", seeded.tenant_id),
            admin,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        list["items"].as_array().unwrap().len(),
        1,
        "the listing agrees"
    );
}

/// The tunnel client's row, deleted or not.
pub(crate) async fn tunnel_client_row(
    app: &TestApp,
    tid: bson::oid::ObjectId,
    cid: bson::oid::ObjectId,
) -> roomler_ai_remote_control::models::TunnelClient {
    app.state
        .network()
        .tunnel_clients
        .find_any_in_tenant(tid, cid)
        .await
        .expect("the tunnel client's row")
}

/// The socket answers a ping within 5 s, and no frame it reads on the way to
/// the pong is `rc:tunnel.revoked`.
pub(crate) async fn served_unrevoked(ws: &mut TunnelWs) -> Result<(), String> {
    ws.send(Message::Ping(b"admission".to_vec().into()))
        .await
        .map_err(|e| format!("ping: {e}"))?;
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match tokio::time::timeout_at(until, ws.next()).await {
            Ok(Some(Ok(Message::Pong(_)))) => return Ok(()),
            Ok(Some(Ok(Message::Text(t))))
                if serde_json::from_str::<Value>(&t)
                    .is_ok_and(|v| v["t"] == "rc:tunnel.revoked") =>
            {
                return Err(format!("told {}", t.as_str()));
            }
            Ok(Some(Ok(Message::Close(frame)))) => return Err(format!("closed: {frame:?}")),
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(e))) => return Err(format!("read: {e}")),
            Ok(None) => return Err("the socket ended".into()),
            Err(_) => return Err("no pong in 5 s".into()),
        }
    }
}

/// The reason of the `rc:tunnel.revoked` the socket is told, once the socket
/// has closed too, both by `until`.
pub(crate) async fn revoked_then_closed(
    ws: &mut TunnelWs,
    until: tokio::time::Instant,
) -> Result<String, String> {
    let mut reason = None;
    loop {
        match tokio::time::timeout_at(until, ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                let v: Value =
                    serde_json::from_str(&t).map_err(|e| format!("{e}: {}", t.as_str()))?;
                if v["t"] == "rc:tunnel.revoked" {
                    reason = Some(v["reason"].as_str().unwrap_or_default().to_string());
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => {
                return reason.ok_or_else(|| "closed, and never told rc:tunnel.revoked".into());
            }
            Ok(Some(Ok(_))) => {}
            Err(_) => {
                return Err(match reason {
                    Some(r) => format!("told rc:tunnel.revoked ({r}), and still open"),
                    None => "not told rc:tunnel.revoked".into(),
                });
            }
        }
    }
}

/// #4574 — the 60 s check applies the upgrade's rule,
/// `tunnel_admission::refusal`, with the generation the socket was admitted
/// at. One socket per refusal the rule gives, each named by its refusal, and
/// each row changed so that the rule gives it (the generation's row stays
/// live): every one is told `rc:tunnel.revoked` with the rule's reason, and is
/// closed, within one period of the check (60 s, waited for here at most
/// 75 s). A socket whose row the rule admits is still served once its check
/// has run (its `last_seen_at` moved).
#[tokio::test]
async fn the_check_closes_a_socket_the_rule_refuses_within_one_period() {
    use bson::{doc, oid::ObjectId};
    use roomler_ai_mod_network::tunnel_admission::{Refusal, refusal};

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("tunnel-admission-rule").await;
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let network = app.state.network();
    let clients = app.db.collection::<bson::Document>("tunnel_clients");
    // `rc.token_generation_check`, on in every test app.
    let enforced = app.state.settings.rc.token_generation_check;
    assert!(enforced, "the generation's case needs the switch on");

    // The socket whose row the rule admits. Connected first, so its check is
    // due no later than any other socket's.
    let (id, token) =
        enroll_tunnel_client_with_token(&app, &seeded, "mach-rule-admits", "Admitted").await;
    let admitted_cid = ObjectId::parse_str(&id).unwrap();
    // Enrollment mints the token at the row's generation.
    let admitted_gen = tunnel_client_row(&app, tid, admitted_cid).await.token_gen;
    let mut admitted = connect_tunnel_client(&app, &token).await;
    // A pong means the socket's loop runs, so its connect-time `last_seen_at`
    // write is done.
    served_unrevoked(&mut admitted)
        .await
        .expect("the upgrade admits the socket");
    let seen_at_connect = tunnel_client_row(&app, tid, admitted_cid)
        .await
        .last_seen_at;

    // One socket per refusal the rule gives, named by it.
    let generation = Refusal::Generation(
        roomler_ai_mod_fleet::auth_agent::generation_refusal(0, 1, false, true)
            .expect("fleet's generation reason"),
    );
    let mut refused = Vec::new();
    for want in [
        Refusal::Deleted,
        Refusal::Quarantined,
        Refusal::Unenrolled,
        generation,
    ] {
        let name = match want {
            Refusal::Deleted => "Deleted",
            Refusal::Quarantined => "Quarantined",
            Refusal::Unenrolled => "Unenrolled",
            Refusal::Generation(_) => "Generation",
        };
        let machine = format!("mach-rule-{name}");
        let (id, token) = enroll_tunnel_client_with_token(&app, &seeded, &machine, name).await;
        let cid = ObjectId::parse_str(&id).unwrap();
        // The token's generation, the row's at enrollment, as above.
        let socket_gen = tunnel_client_row(&app, tid, cid).await.token_gen;
        let mut ws = connect_tunnel_client(&app, &token).await;
        served_unrevoked(&mut ws)
            .await
            .unwrap_or_else(|e| panic!("{name}: the upgrade admits the socket: {e}"));
        match want {
            Refusal::Deleted => {
                assert!(network.tunnel_clients.soft_delete(tid, cid).await.unwrap());
            }
            Refusal::Quarantined => {
                assert!(network.tunnel_clients.quarantine(tid, cid).await.unwrap());
            }
            Refusal::Unenrolled => {
                clients
                    .update_one(
                        doc! { "_id": cid },
                        doc! { "$set": { "status": "unenrolled" } },
                    )
                    .await
                    .unwrap();
            }
            // The row stays live, at the next generation.
            Refusal::Generation(_) => {
                clients
                    .update_one(doc! { "_id": cid }, doc! { "$inc": { "token_gen": 1 } })
                    .await
                    .unwrap();
            }
        }
        let row = tunnel_client_row(&app, tid, cid).await;
        assert_eq!(
            refusal(&row, socket_gen, enforced),
            Some(want),
            "{name}: the rule gives it for the changed row"
        );
        refused.push((name, want, ws));
    }

    // Each is told the rule's reason and closed within one period. Every
    // socket is read the whole time, side by side, so it answers whatever the
    // server sends it meanwhile.
    let until = tokio::time::Instant::now() + Duration::from_secs(75);
    let readers: Vec<_> = refused
        .into_iter()
        .map(|(name, want, mut ws)| {
            tokio::spawn(async move { (name, want, revoked_then_closed(&mut ws, until).await) })
        })
        .collect();

    // The admitted socket is pinged until its check has run: its
    // `last_seen_at`, written at connect and by the check alone, moved.
    loop {
        served_unrevoked(&mut admitted)
            .await
            .expect("the admitted socket stays served");
        let row = tunnel_client_row(&app, tid, admitted_cid).await;
        if row.last_seen_at > seen_at_connect {
            assert_eq!(
                refusal(&row, admitted_gen, enforced),
                None,
                "the rule admits the row"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < until,
            "the admitted socket's check ran within 75 s"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    served_unrevoked(&mut admitted)
        .await
        .expect("the admitted socket is open past its check");

    for reader in readers {
        let (name, want, told) = reader.await.expect("the reader task ends");
        let told = told.unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(told, want.reason(), "{name}: the rule's reason");
    }
}

/// The goodbye the upgrade gives a socket it refuses, read in order within
/// 10 s: the reason of the `rc:tunnel.revoked` that comes first, then the
/// close frame's code and reason. A Ping or a Pong is passed over; any other
/// frame, or a socket that ends without a close frame, is an `Err` naming
/// what came.
async fn the_upgrades_goodbye(ws: &mut TunnelWs) -> Result<(String, u16, String), String> {
    let until = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut reason: Option<String> = None;
    loop {
        let frame = match tokio::time::timeout_at(until, ws.next()).await {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(e))) => return Err(format!("read: {e}, told {reason:?}")),
            Ok(None) => {
                return Err(format!(
                    "the socket ended with no close frame, told {reason:?}"
                ));
            }
            Err(_) => return Err(format!("no close frame within 10 s, told {reason:?}")),
        };
        match frame {
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Text(t) if reason.is_none() => {
                let v: Value =
                    serde_json::from_str(&t).map_err(|e| format!("{e}: {}", t.as_str()))?;
                if v["t"] != "rc:tunnel.revoked" {
                    return Err(format!("told {} before rc:tunnel.revoked", t.as_str()));
                }
                let said = v["reason"]
                    .as_str()
                    .ok_or_else(|| format!("no reason: {v}"))?;
                reason = Some(said.to_string());
            }
            Message::Close(Some(close)) if reason.is_some() => {
                return Ok((
                    reason.unwrap_or_default(),
                    u16::from(close.code),
                    close.reason.as_str().to_string(),
                ));
            }
            other => return Err(format!("{other:?}, told {reason:?}")),
        }
    }
}

/// #4671 — the upgrade tells a client it refuses for its own row the rule's
/// reason (`Refusal::reason`), as the 60 s check, an open's `origin_revoked`
/// and the HTTP routes' 401 do. One client per refusal the rule gives, each
/// row changed so that the rule gives it before the client dials (the
/// generation's row stays live): every connect reads `rc:tunnel.revoked` with
/// the rule's reason, then the close 4003. Its reason is the deleted row's,
/// `tunnel_client_deleted`, for every refusal of the row, and
/// `tunnel_client_superseded` for the generation's.
#[tokio::test]
async fn the_upgrade_tells_a_client_refused_for_its_row_the_rules_own_reason() {
    use crate::tunnel_policy_permission_tests::assert_no_problems;
    use bson::{doc, oid::ObjectId};
    use roomler_ai_mod_network::tunnel_admission::{Refusal, refusal};

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("tunnel-upgrade-refusal").await;
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let network = app.state.network();
    let clients = app.db.collection::<bson::Document>("tunnel_clients");
    // `rc.token_generation_check`, on in every test app.
    let enforced = app.state.settings.rc.token_generation_check;
    assert!(enforced, "the generation's case needs the switch on");

    // One client per refusal the rule gives, named by it, with the reason of
    // the close its goodbye ends on.
    let generation = Refusal::Generation(
        roomler_ai_mod_fleet::auth_agent::generation_refusal(0, 1, false, true)
            .expect("fleet's generation reason"),
    );
    let mut wrong = Vec::new();
    for (want, close_reason) in [
        (Refusal::Deleted, "tunnel_client_deleted"),
        (Refusal::Quarantined, "tunnel_client_deleted"),
        (Refusal::Unenrolled, "tunnel_client_deleted"),
        (generation, "tunnel_client_superseded"),
    ] {
        let name = match want {
            Refusal::Deleted => "Deleted",
            Refusal::Quarantined => "Quarantined",
            Refusal::Unenrolled => "Unenrolled",
            Refusal::Generation(_) => "Generation",
        };
        let machine = format!("mach-upgrade-refuses-{name}");
        let (id, token) = enroll_tunnel_client_with_token(&app, &seeded, &machine, name).await;
        let cid = ObjectId::parse_str(&id).unwrap();
        // Enrollment mints the token at the row's generation.
        let token_gen = tunnel_client_row(&app, tid, cid).await.token_gen;
        match want {
            Refusal::Deleted => {
                assert!(network.tunnel_clients.soft_delete(tid, cid).await.unwrap());
            }
            Refusal::Quarantined => {
                assert!(network.tunnel_clients.quarantine(tid, cid).await.unwrap());
            }
            Refusal::Unenrolled => {
                clients
                    .update_one(
                        doc! { "_id": cid },
                        doc! { "$set": { "status": "unenrolled" } },
                    )
                    .await
                    .unwrap();
            }
            // The row stays live, at a later generation.
            Refusal::Generation(_) => {
                clients
                    .update_one(doc! { "_id": cid }, doc! { "$inc": { "token_gen": 1 } })
                    .await
                    .unwrap();
            }
        }
        let row = tunnel_client_row(&app, tid, cid).await;
        assert_eq!(
            refusal(&row, token_gen, enforced),
            Some(want),
            "{name}: the rule gives it for the changed row"
        );

        let mut ws = connect_tunnel_client(&app, &token).await;
        match the_upgrades_goodbye(&mut ws).await {
            Ok((reason, code, close))
                if reason == want.reason() && code == 4003 && close == close_reason => {}
            Ok((reason, code, close)) => wrong.push(format!(
                "{name}: told {reason:?}, then close {code} {close:?}; the rule's reason is {:?}, \
                 then close 4003 {close_reason:?}",
                want.reason()
            )),
            Err(e) => wrong.push(format!("{name}: {e}")),
        }
    }
    assert_no_problems("the upgrade's goodbye to a client the rule refuses", &wrong);
}

/// The answer an `rc:tunnel.open` gets on `ws`: the first `rc:tunnel.opened`
/// or `rc:error` within 5 s, or `null` when neither comes.
pub(crate) async fn open_answer(ws: &mut TunnelWs) -> Value {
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

/// #4574 — each `rc:tunnel.open` a tunnel client sends asks the admission
/// rule, `tunnel_admission::refusal`, with the generation its socket was
/// admitted at. One socket per refusal the rule gives, each named by its
/// refusal: the socket is open and served, its row is changed so that the rule
/// gives it (the generation's row stays live), and the open it sends at once
/// is answered `rc:error` with code `origin_revoked` and the rule's reason. A
/// socket whose row the rule admits opens.
#[tokio::test]
async fn a_tunnel_clients_open_asks_the_admission_rule() {
    use crate::tunnel_policy_permission_tests::assert_no_problems;
    use bson::{doc, oid::ObjectId};
    use roomler_ai_mod_network::tunnel_admission::{Refusal, refusal};

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("tunnel-open-rule").await;
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let network = app.state.network();
    let clients = app.db.collection::<bson::Document>("tunnel_clients");
    // `rc.token_generation_check`, on in every test app.
    let enforced = app.state.settings.rc.token_generation_check;
    assert!(enforced, "the generation's case needs the switch on");

    // The device every open names: of the org, live and online.
    let (target_id, target_token) =
        enroll_agent(&app, &seeded, "mach-open-rule-target", "target").await;
    let _target = connect_agent_ws(&app, &target_token, "target").await;
    wait_agent_online(&app, &seeded, &target_id).await;
    let open = json!({
        "t": "rc:tunnel.open",
        "agent_id": target_id,
        "transport": "webrtc-dc-v1",
    });

    // A socket whose row the rule admits opens.
    let (_, token) =
        enroll_tunnel_client_with_token(&app, &seeded, "mach-open-rule-admits", "Admitted").await;
    let mut admitted = connect_tunnel_client(&app, &token).await;
    send_frame(&mut admitted, open.clone()).await;
    let answer = open_answer(&mut admitted).await;
    assert_eq!(
        answer["t"], "rc:tunnel.opened",
        "the rule admits the row, so the client opens: {answer}"
    );

    // One socket per refusal the rule gives, named by it.
    let generation = Refusal::Generation(
        roomler_ai_mod_fleet::auth_agent::generation_refusal(0, 1, false, true)
            .expect("fleet's generation reason"),
    );
    let mut wrong = Vec::new();
    for want in [
        Refusal::Deleted,
        Refusal::Quarantined,
        Refusal::Unenrolled,
        generation,
    ] {
        let name = match want {
            Refusal::Deleted => "Deleted",
            Refusal::Quarantined => "Quarantined",
            Refusal::Unenrolled => "Unenrolled",
            Refusal::Generation(_) => "Generation",
        };
        let machine = format!("mach-open-rule-{name}");
        let (id, token) = enroll_tunnel_client_with_token(&app, &seeded, &machine, name).await;
        let cid = ObjectId::parse_str(&id).unwrap();
        // Enrollment mints the token at the row's generation.
        let socket_gen = tunnel_client_row(&app, tid, cid).await.token_gen;
        let mut ws = connect_tunnel_client(&app, &token).await;
        // A pong means the socket's loop runs: the upgrade admitted it.
        served_unrevoked(&mut ws)
            .await
            .unwrap_or_else(|e| panic!("{name}: the upgrade admits the socket: {e}"));
        match want {
            Refusal::Deleted => {
                assert!(network.tunnel_clients.soft_delete(tid, cid).await.unwrap());
            }
            Refusal::Quarantined => {
                assert!(network.tunnel_clients.quarantine(tid, cid).await.unwrap());
            }
            Refusal::Unenrolled => {
                clients
                    .update_one(
                        doc! { "_id": cid },
                        doc! { "$set": { "status": "unenrolled" } },
                    )
                    .await
                    .unwrap();
            }
            // The row stays live, at a later generation.
            Refusal::Generation(_) => {
                clients
                    .update_one(doc! { "_id": cid }, doc! { "$inc": { "token_gen": 1 } })
                    .await
                    .unwrap();
            }
        }
        let row = tunnel_client_row(&app, tid, cid).await;
        assert_eq!(
            refusal(&row, socket_gen, enforced),
            Some(want),
            "{name}: the rule gives it for the changed row"
        );
        send_frame(&mut ws, open.clone()).await;
        let answer = open_answer(&mut ws).await;
        let told = (
            answer["t"].as_str(),
            answer["code"].as_str(),
            answer["message"].as_str(),
        );
        let refused = (
            Some("rc:error"),
            Some("origin_revoked"),
            Some(want.reason()),
        );
        if told != refused {
            wrong.push(format!(
                "{name}: wants rc:error origin_revoked with {:?}",
                want.reason()
            ));
        }
    }
    assert_no_problems("an open the admission rule refuses", &wrong);
}

/// #4649 — a new `rc:tunnel.open` on a tunnel client's socket ends the session
/// the socket holds, as a close does: the session's exit is told once, with a
/// close's terminate, the session leaves the session map and the by-exit
/// index, and its close is audited; the new session is the one the socket
/// holds. An open the admission rule refuses leaves the held session alone,
/// and the socket's end then ends it.
#[tokio::test]
async fn a_new_open_ends_the_session_it_replaces() {
    use bson::{doc, oid::ObjectId};

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("tunnel-open-replaces").await;
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let network = app.state.network();
    let (exit_id, exit_token) =
        enroll_agent(&app, &seeded, "mach-open-replaces-exit", "exit").await;
    let mut exit = connect_agent_ws(&app, &exit_token, "exit").await;
    wait_agent_online(&app, &seeded, &exit_id).await;
    let exit_oid = ObjectId::parse_str(&exit_id).unwrap();
    let (client_id, token) =
        enroll_tunnel_client_with_token(&app, &seeded, "mach-open-replaces", "Replaces").await;
    let mut client = connect_tunnel_client(&app, &token).await;
    let open = json!({
        "t": "rc:tunnel.open",
        "agent_id": exit_id,
        "transport": "webrtc-dc-v1",
    });
    let opened = |answer: &Value| {
        assert_eq!(answer["t"], "rc:tunnel.opened", "the open opens: {answer}");
        ObjectId::parse_str(answer["session_id"].as_str().unwrap()).unwrap()
    };
    let by_exit = || {
        network
            .tunnel_sessions_by_target_agent
            .get(&exit_oid)
            .map(|sessions| sessions.value().clone())
            .unwrap_or_default()
    };

    send_frame(&mut client, open.clone()).await;
    let first = opened(&open_answer(&mut client).await);
    send_frame(&mut client, open.clone()).await;
    let second = opened(&open_answer(&mut client).await);
    assert_ne!(first, second, "the second open is a session of its own");

    let told = read_until(&mut exit, "rc:tunnel.terminate")
        .await
        .expect("the exit is told the replaced session ended");
    assert_eq!(told["session_id"].as_str(), Some(first.to_hex().as_str()));
    assert_eq!(
        (&told["reason"], &told["close_connection"]),
        (&json!("client_shutdown"), &json!(false)),
        "a close's terminate: {told}"
    );
    assert!(
        !network.tunnel_clients_by_session.contains_key(&first),
        "the replaced session leaves the session map"
    );
    assert!(
        network.tunnel_clients_by_session.contains_key(&second),
        "the new session is in the session map"
    );
    assert_eq!(
        by_exit(),
        std::collections::HashSet::from([second]),
        "the by-exit index holds the new session alone"
    );
    let closes = app
        .db
        .collection::<bson::Document>("tunnel_audit")
        .count_documents(doc! { "tunnel_session_id": first, "kind": "peer_close" })
        .await
        .unwrap();
    assert_eq!(closes, 1, "the replaced session's close is audited");

    // An open the admission rule refuses leaves the held session alone.
    let cid = ObjectId::parse_str(&client_id).unwrap();
    assert!(network.tunnel_clients.quarantine(tid, cid).await.unwrap());
    send_frame(&mut client, open).await;
    let refused = open_answer(&mut client).await;
    assert_eq!(
        (refused["t"].as_str(), refused["code"].as_str()),
        (Some("rc:error"), Some("origin_revoked")),
        "the rule refuses the open: {refused}"
    );
    assert!(
        network.tunnel_clients_by_session.contains_key(&second),
        "a refused open leaves the held session in the session map"
    );
    assert_eq!(by_exit(), std::collections::HashSet::from([second]));

    // The socket's end ends the session it holds, and only that one.
    let _ = client.close(None).await;
    let torn = read_until(&mut exit, "rc:tunnel.terminate")
        .await
        .expect("the exit is told the held session ended");
    assert_eq!(
        torn["session_id"].as_str(),
        Some(second.to_hex().as_str()),
        "the next terminate the exit is told is the held session's: {torn}"
    );
}

/// #4662 — a tunnel client that reads stays connected while its session's
/// exit relays to it. A burst of 768 frames, 256 flows opened at once and each
/// accepted, half-closed and closed (the flows' part of the burst the queue is
/// sized for, `OUTBOUND_CAP`), reaches the client in the order the exit sent
/// it; the socket is then still served, and its queue is still registered for
/// the session; and one frame of each kind the server relays reaches it too.
/// The socket never joined the overlay, so it holds no overlay entry
/// (FR-162 P3: the entry is the socket's that joined).
#[tokio::test]
async fn a_tunnel_client_that_reads_stays_connected_while_the_exit_relays_to_it() {
    use bson::oid::ObjectId;

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("tunnel-client-relays").await;
    let network = app.state.network();
    let (exit_id, exit_token) = enroll_agent(&app, &seeded, "mach-relays-exit", "exit").await;
    let mut exit = connect_agent_ws(&app, &exit_token, "exit").await;
    wait_agent_online(&app, &seeded, &exit_id).await;
    let (client_id, token) =
        enroll_tunnel_client_with_token(&app, &seeded, "mach-relays-client", "Reads").await;
    let mut client = connect_tunnel_client(&app, &token).await;
    send_frame(
        &mut client,
        json!({
            "t": "rc:tunnel.open",
            "agent_id": exit_id,
            "transport": "webrtc-dc-v1",
        }),
    )
    .await;
    let opened = open_answer(&mut client).await;
    assert_eq!(opened["t"], "rc:tunnel.opened", "the open opens: {opened}");
    let session = opened["session_id"]
        .as_str()
        .expect("the session's id")
        .to_owned();

    // The exit relays the burst while the client reads it.
    let burst: Vec<Value> = (0..256u64)
        .flat_map(|flow| {
            [
                json!({
                    "t": "rc:tunnel.tcp.accept",
                    "session_id": session,
                    "flow_id": flow,
                    "dc_index": 1,
                }),
                json!({
                    "t": "rc:tunnel.tcp.half_close",
                    "session_id": session,
                    "flow_id": flow,
                    "direction": "dst_to_src",
                }),
                json!({
                    "t": "rc:tunnel.tcp.closed",
                    "session_id": session,
                    "flow_id": flow,
                    "reason": "eof",
                }),
            ]
        })
        .collect();
    let sent: Vec<(String, u64)> = burst
        .iter()
        .map(|f| {
            (
                f["t"].as_str().unwrap().to_owned(),
                f["flow_id"].as_u64().unwrap(),
            )
        })
        .collect();
    let exit_relays = tokio::spawn(async move {
        for frame in burst {
            send_frame(&mut exit, frame).await;
        }
        exit
    });
    let mut read = Vec::new();
    let until = tokio::time::Instant::now() + Duration::from_secs(30);
    while read.len() < sent.len() {
        match tokio::time::timeout_at(until, client.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => {
                let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                if v["session_id"] == json!(session)
                    && let (Some(name), Some(flow)) = (v["t"].as_str(), v["flow_id"].as_u64())
                {
                    read.push((name.to_owned(), flow));
                }
            }
            Ok(Some(Ok(_))) => {}
            other => panic!(
                "the burst did not reach the client: {} of {} frames, then {other:?}",
                read.len(),
                sent.len()
            ),
        }
    }
    assert_eq!(
        read, sent,
        "every frame reaches the client, in the exit's order"
    );
    let mut exit = exit_relays.await.unwrap();
    served_unrevoked(&mut client)
        .await
        .expect("the client's socket is still served");
    let session_oid = ObjectId::parse_str(&session).unwrap();
    let client_oid = ObjectId::parse_str(&client_id).unwrap();
    assert!(
        network.tunnel_clients_by_session.contains_key(&session_oid),
        "the client's queue is still registered for the session"
    );
    assert!(
        !network.overlay_nodes_by_id.contains_key(&client_oid),
        "a socket that never joined the overlay holds no overlay entry"
    );

    exit_frames_reach_the_client(&mut exit, &mut client, &session, 1000).await;
}

#[tokio::test]
async fn tunnel_client_enrollment_idempotent_on_same_machine_id() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("tunnel-enroll-idemp").await;

    // Mint an enrollment token (admin).
    let et: Value = app
        .auth_post(
            &format!(
                "/api/tenant/{}/tunnel-client/enroll-token",
                seeded.tenant_id
            ),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let enroll_token = et["enrollment_token"]
        .as_str()
        .expect("enrollment_token in response")
        .to_string();

    // Enrol once.
    let machine_id = "tunnel-mach-idemp-1";
    let first: Value = app
        .client
        .post(format!("{}/api/tunnel-client/enroll", app.base_url))
        .json(&json!({
            "enrollment_token": enroll_token,
            "machine_id": machine_id,
            "machine_name": "Operator Laptop A",
            "os": "linux",
            "client_version": "0.3.0-test"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let first_id = first["tunnel_client_id"]
        .as_str()
        .expect("tunnel_client_id in first enroll");
    assert!(!first["tunnel_client_token"].as_str().unwrap().is_empty());

    // Mint a second enrollment token. The first one is single-use
    // (JTI tracked server-side) and won't work again.
    let et2: Value = app
        .auth_post(
            &format!(
                "/api/tenant/{}/tunnel-client/enroll-token",
                seeded.tenant_id
            ),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Enrol again with the SAME machine_id but a different label —
    // server should rehydrate the existing row, not mint a new one.
    let second: Value = app
        .client
        .post(format!("{}/api/tunnel-client/enroll", app.base_url))
        .json(&json!({
            "enrollment_token": et2["enrollment_token"].as_str().unwrap(),
            "machine_id": machine_id,
            "machine_name": "Operator Laptop A (renamed)",
            "os": "linux",
            "client_version": "0.3.0-test"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let second_id = second["tunnel_client_id"]
        .as_str()
        .expect("tunnel_client_id in second enroll");

    assert_eq!(
        first_id, second_id,
        "re-enrolment with same machine_id must reuse the row (rehydrate); \
         minting a fresh row would surface as ghost rows in the admin UI"
    );

    // List should show exactly ONE client, not two.
    let list: Value = app
        .auth_get(
            &format!("/api/tenant/{}/tunnel-client", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = list["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "rehydrate must not duplicate the row");
    // The rehydrate also updated the friendly name.
    assert_eq!(
        items[0]["name"].as_str(),
        Some("Operator Laptop A (renamed)"),
        "rehydrate must apply the new name"
    );
}

#[tokio::test]
async fn cross_tenant_enrollment_token_request_rejected() {
    // Two separate tenants; admin from tenant A tries to mint an
    // enrollment token for tenant B's id. Server's `is_member` gate
    // must reject with 403. Locks the cross-tenant boundary at the
    // REST layer — the WS-layer cross-tenant gate (in handle_tunnel_
    // open) is a second line of defence; this one is the first.
    let app = TestApp::spawn().await;
    let tenant_a = app.seed_tenant("tunnel-xtenant-a").await;
    let tenant_b = app.seed_tenant("tunnel-xtenant-b").await;

    let resp = app
        .auth_post(
            &format!(
                "/api/tenant/{}/tunnel-client/enroll-token",
                tenant_b.tenant_id
            ),
            &tenant_a.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        403,
        "admin from tenant A must not mint enrollment tokens for tenant B; \
         got {}",
        resp.status()
    );
}

// ────────────────────────────────────────────────────────────────────────────
// P3b-2: an agent drives the tunnel-CLIENT role over its own agent WS
// ────────────────────────────────────────────────────────────────────────────

type AgentWs = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Enroll an agent via the REST flow; returns `(agent_id_hex, agent_token)`.
/// Mirrors `remote_control_tests::enroll_helper` (duplicated so the tunnel
/// suite stands alone).
pub(crate) async fn enroll_agent(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    machine_id: &str,
    machine_name: &str,
) -> (String, String) {
    let et: Value = app
        .auth_post(
            &format!("/api/tenant/{}/agent/enroll-token", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ej: Value = app
        .client
        .post(app.url("/api/agent/enroll"))
        .json(&json!({
            "enrollment_token": et["enrollment_token"].as_str().unwrap(),
            "machine_id": machine_id,
            "machine_name": machine_name,
            "os": "linux",
            "agent_version": "0.3.0",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    (
        ej["agent_id"].as_str().unwrap().to_string(),
        ej["agent_token"].as_str().unwrap().to_string(),
    )
}

fn urlencode(s: &str) -> String {
    s.replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D")
}

/// Connect a RAW agent WS (`?role=agent`) and send `rc:agent.hello` so the
/// Hub registers the agent. Returns the live stream.
pub(crate) async fn connect_agent_ws(
    app: &TestApp,
    agent_token: &str,
    machine_name: &str,
) -> AgentWs {
    connect_agent_ws_inner(app, agent_token, machine_name, None).await
}

/// PR-1 — keyed variant: dials with the S6 tenant-affinity `tid=` like a
/// real (rc.29x+) agent build does. The rehome direction rule only trusts
/// keyed, provably-newer conns, so cross-pod tests that expect a NUDGE
/// must dial keyed.
pub(crate) async fn connect_agent_ws_keyed(
    app: &TestApp,
    agent_token: &str,
    machine_name: &str,
    tid: &str,
) -> AgentWs {
    connect_agent_ws_inner(app, agent_token, machine_name, Some(tid)).await
}

async fn connect_agent_ws_inner(
    app: &TestApp,
    agent_token: &str,
    machine_name: &str,
    tid: Option<&str>,
) -> AgentWs {
    let tid_param = tid.map(|t| format!("&tid={t}")).unwrap_or_default();
    let ws_url = format!(
        "ws://{}/ws?token={}&role=agent{tid_param}",
        app.addr,
        urlencode(agent_token)
    );
    let (mut ws, _) = connect_async(&ws_url).await.expect("agent ws connect");
    ws.send(Message::Text(
        json!({
            "t": "rc:agent.hello",
            "machine_name": machine_name,
            "os": "linux",
            "agent_version": "0.3.0",
            "displays": [],
            "caps": {
                "hw_encoders": [],
                "codecs": ["h264"],
                "has_input_permission": true,
                "supports_clipboard": false,
                "supports_file_transfer": false,
                "max_simultaneous_sessions": 4,
            }
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    ws
}

/// Poll the agent row until `status == "online"` (hello processed → Hub
/// registered), so a subsequent `send_to_agent` relay lands.
///
/// Up to 10 s: it returns the moment the row says online. ⚠️ A reconnect
/// waits for [`wait_agent_offline`] first. Raising this from 2 s to 10 s for
/// a test failure read as load (2026-10-18, run 39155622658)
/// did not help: that failure was the reconnect race, and it came back on
/// 10 s (2026-10-19, run 39306461861).
pub(crate) async fn wait_agent_online(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    agent_id: &str,
) {
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let row: Value = app
            .auth_get(
                &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id),
                &seeded.admin.access_token,
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if row["status"].as_str() == Some("online") {
            return;
        }
    }
    panic!("agent {agent_id} never came online");
}

/// Poll the agent row until it no longer says online: the closed
/// connection's teardown has run. A reconnect waits for this first, as a real
/// restart's gap does.
///
/// ⚠️ Without it, the new hello can race the old connection's teardown. The
/// hello writes `online` before it registers with the hub, so the teardown
/// can still find the hub's slot its own and write `offline`, and that write
/// can land after the hello's. The row then reads offline while the hub holds
/// the new connection. Only a heartbeat writes it online again, and no test
/// device sends one.
pub(crate) async fn wait_agent_offline(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    agent_id: &str,
) {
    for _ in 0..200 {
        let row: Value = app
            .auth_get(
                &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id),
                &seeded.admin.access_token,
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if row["status"].as_str() != Some("online") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("agent {agent_id} never went offline");
}

/// Read WS frames until one arrives whose `t` == `want`, or a 5 s deadline
/// elapses. Non-matching frames are skipped.
pub(crate) async fn read_until(ws: &mut AgentWs, want: &str) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(250), ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&text)
                    && v.get("t").and_then(|x| x.as_str()) == Some(want)
                {
                    return Some(v);
                }
            }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(_))) | Ok(None) => return None,
            Err(_) => continue,
        }
    }
    None
}

#[tokio::test]
async fn agent_originates_tunnel_authorized_and_relayed_to_target() {
    // P3b-2 identity model (b): agent A opens a tunnel to agent B (same
    // tenant) over A's OWN agent WS (Principal::Agent). An `all_users`
    // policy authorizes the forward — PR-A proved AllUsers matches an agent
    // principal — and the server relays the TCP forward to target B.
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("p3b2-agentorig").await;

    // Policy: any user (⇒ any principal, incl. an agent) may reach
    // 127.0.0.1:9000-9999 on any agent in the tenant.
    let policy = json!({
        "name": "allow-loopback",
        "subjects": [{ "kind": "all_users" }],
        "targets": [{ "kind": "all_agents" }],
        "allowlist": [{
            "host_pattern": { "kind": "cidr", "value": "127.0.0.0/8" },
            "port_range": { "low": 9000, "high": 9999 }
        }],
        "max_concurrent_flows": 32,
        "max_bytes_per_session": 1048576
    });
    app.auth_post(
        &format!("/api/tenant/{}/tunnel-policy", seeded.tenant_id),
        &seeded.admin.access_token,
    )
    .json(&policy)
    .send()
    .await
    .unwrap();

    let (a_id, a_tok) = enroll_agent(&app, &seeded, "mach-p3b2-A", "origin-A").await;
    let (b_id, b_tok) = enroll_agent(&app, &seeded, "mach-p3b2-B", "target-B").await;
    let mut a_ws = connect_agent_ws(&app, &a_tok, "origin-A").await;
    let mut b_ws = connect_agent_ws(&app, &b_tok, "target-B").await;
    wait_agent_online(&app, &seeded, &a_id).await;
    wait_agent_online(&app, &seeded, &b_id).await;

    // A drives the tunnel-client role: hello, then open a peer to B.
    a_ws.send(Message::Text(
        json!({
            "t": "rc:tunnel.hello",
            "role": "client",
            "version": "0.3.0",
            "supported_transports": ["webrtc-dc-v1"],
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    a_ws.send(Message::Text(
        json!({
            "t": "rc:tunnel.open",
            "agent_id": b_id,
            "transport": "webrtc-dc-v1",
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let opened = read_until(&mut a_ws, "rc:tunnel.opened")
        .await
        .expect("agent A must receive rc:tunnel.opened for its own origination");
    let session_id = opened["session_id"]
        .as_str()
        .expect("session_id in rc:tunnel.opened")
        .to_string();

    // A requests a TCP forward to 127.0.0.1:9000 — the all_users policy
    // authorizes it for the agent principal.
    a_ws.send(Message::Text(
        json!({
            "t": "rc:tunnel.tcp.request",
            "session_id": session_id,
            "flow_id": 1,
            "dst_host": "127.0.0.1",
            "dst_port": 9000,
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    // The server must relay the forward to TARGET agent B — proving the
    // agent-principal authz passed AND the relay reached the target.
    let fwd = read_until(&mut b_ws, "rc:tunnel.tcp.forward")
        .await
        .expect("target agent B must receive the relayed rc:tunnel.tcp.forward");
    assert_eq!(fwd["session_id"].as_str(), Some(session_id.as_str()));
    assert_eq!(fwd["dst_host"].as_str(), Some("127.0.0.1"));
    assert_eq!(fwd["dst_port"].as_u64(), Some(9000));
}

/// Send one JSON frame on an agent WS.
async fn send_frame(ws: &mut AgentWs, frame: Value) {
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

/// Open a tunnel from the agent on `ws` to `target`; returns the session id.
async fn open_tunnel_from(ws: &mut AgentWs, target: &str) -> String {
    send_frame(
        ws,
        json!({
            "t": "rc:tunnel.open",
            "agent_id": target,
            "transport": "webrtc-dc-v1",
        }),
    )
    .await;
    let opened = read_until(ws, "rc:tunnel.opened")
        .await
        .expect("the originating agent receives rc:tunnel.opened");
    opened["session_id"]
        .as_str()
        .expect("session_id in rc:tunnel.opened")
        .to_string()
}

/// #4542 — what the exit hears for sessions an agent originated: the agent's
/// own terminate, relayed, does not ask the exit to close the connection; once
/// the server ends the agent itself (its device is removed), the terminate the
/// teardown sends does.
#[tokio::test]
async fn an_exit_is_asked_to_close_the_connection_of_a_session_the_server_ends() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("t4542-close").await;
    let (a_id, a_tok) = enroll_agent(&app, &seeded, "mach-4542-A", "origin-A").await;
    let (b_id, b_tok) = enroll_agent(&app, &seeded, "mach-4542-B", "exit-B").await;
    let mut a_ws = connect_agent_ws(&app, &a_tok, "origin-A").await;
    let mut b_ws = connect_agent_ws(&app, &b_tok, "exit-B").await;
    wait_agent_online(&app, &seeded, &a_id).await;
    wait_agent_online(&app, &seeded, &b_id).await;
    send_frame(
        &mut a_ws,
        json!({
            "t": "rc:tunnel.hello",
            "role": "client",
            "version": "0.3.0",
            "supported_transports": ["webrtc-dc-v1"],
        }),
    )
    .await;

    let first = open_tunnel_from(&mut a_ws, &b_id).await;
    send_frame(
        &mut a_ws,
        json!({
            "t": "rc:tunnel.terminate",
            "session_id": first,
            "reason": "client_shutdown",
        }),
    )
    .await;
    let relayed = read_until(&mut b_ws, "rc:tunnel.terminate")
        .await
        .expect("the exit receives the originator's terminate");
    assert_eq!(relayed["session_id"].as_str(), Some(first.as_str()));
    assert_eq!(
        relayed["close_connection"],
        json!(false),
        "the originator's own terminate does not ask the exit to close: {relayed}"
    );

    let second = open_tunnel_from(&mut a_ws, &b_id).await;
    let resp = app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, a_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the removal itself");
    assert!(
        read_until(&mut a_ws, "rc:goodbye").await.is_some(),
        "the removed device is told"
    );
    // The daemon closes its socket on the goodbye; the teardown follows.
    let _ = a_ws.close(None).await;
    let torn = read_until(&mut b_ws, "rc:tunnel.terminate")
        .await
        .expect("the exit receives the teardown's terminate");
    assert_eq!(torn["session_id"].as_str(), Some(second.as_str()));
    assert_eq!(
        torn["close_connection"],
        json!(true),
        "a session the server ends asks the exit to close the connection: {torn}"
    );
}

/// The `rc:tunnel.terminate` frames `ws` hears for `sessions` until each has
/// one or `deadline` passes, by session id. Other frames are skipped.
async fn terminates_by(
    ws: &mut AgentWs,
    sessions: &[&str],
    deadline: tokio::time::Instant,
) -> std::collections::HashMap<String, Value> {
    let mut heard = std::collections::HashMap::new();
    while heard.len() < sessions.len() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&text)
                    && v["t"] == "rc:tunnel.terminate"
                    && let Some(sid) = v["session_id"].as_str()
                    && sessions.contains(&sid)
                {
                    heard.insert(sid.to_string(), v);
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(_))) | Ok(None) | Err(_) => break,
        }
    }
    heard
}

/// #4670 — a removal ends the device's control socket within its bound, and
/// the socket's teardown ends every tunnel session the device holds. Each exit
/// of a session the device opened is told `rc:tunnel.terminate` with
/// `close_connection: true`, and the client of a session the device is the
/// exit of is told its session ended.
#[tokio::test]
async fn a_removal_ends_the_devices_tunnel_sessions_within_its_bound() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("t4670-ends").await;
    let (a_id, a_tok) = enroll_agent(&app, &seeded, "mach-4670-A", "removed-A").await;
    let (b_id, b_tok) = enroll_agent(&app, &seeded, "mach-4670-B", "exit-B").await;
    let (c_id, c_tok) = enroll_agent(&app, &seeded, "mach-4670-C", "exit-C").await;
    let mut a_ws = connect_agent_ws(&app, &a_tok, "removed-A").await;
    let mut b_ws = connect_agent_ws(&app, &b_tok, "exit-B").await;
    let mut c_ws = connect_agent_ws(&app, &c_tok, "exit-C").await;
    for id in [&a_id, &b_id, &c_id] {
        wait_agent_online(&app, &seeded, id).await;
    }
    let hello = json!({
        "t": "rc:tunnel.hello",
        "role": "client",
        "version": "0.3.0",
        "supported_transports": ["webrtc-dc-v1"],
    });
    send_frame(&mut a_ws, hello.clone()).await;
    send_frame(&mut b_ws, hello).await;
    let to_b = open_tunnel_from(&mut a_ws, &b_id).await;
    let to_c = open_tunnel_from(&mut a_ws, &c_id).await;
    // And one that B opens to A: A is that session's exit.
    let from_b = open_tunnel_from(&mut b_ws, &a_id).await;

    let resp = app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, a_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the removal itself");
    let deadline = tokio::time::Instant::now() + REMOVED_CLOSE_WITHIN + Duration::from_secs(3);
    assert!(
        read_until(&mut a_ws, "rc:goodbye").await.is_some(),
        "the removed device is told"
    );

    let at_c = terminates_by(&mut c_ws, &[to_c.as_str()], deadline).await;
    let at_b = terminates_by(&mut b_ws, &[to_b.as_str(), from_b.as_str()], deadline).await;
    for (exit, heard, session) in [("C", &at_c, &to_c), ("B", &at_b, &to_b)] {
        let told = heard.get(session).unwrap_or_else(|| {
            panic!(
                "exit {exit} is told within the bound that the session {session} the \
                 removed device opened ended; heard {heard:?}"
            )
        });
        assert_eq!(
            told["close_connection"],
            json!(true),
            "exit {exit} is asked to close the session's connection: {told}"
        );
    }
    assert!(
        at_b.contains_key(&from_b),
        "the client of a session the removed device is the exit of is told it ended \
         within the bound; heard {at_b:?}"
    );
}

/// One frame of each kind the server relays from a session's exit, sent on
/// `exit` for `session`. Each must reach `client` as the server's frame of the
/// same name, carrying every field the exit set as the exit set it. `base`
/// numbers the flows and marks the texts, so one call's frames are never read
/// as another's.
async fn exit_frames_reach_the_client(
    exit: &mut AgentWs,
    client: &mut AgentWs,
    session: &str,
    base: u64,
) {
    let frames = [
        json!({
            "t": "rc:tunnel.tcp.accept",
            "session_id": session,
            "flow_id": base,
            "dc_index": 1,
        }),
        json!({
            "t": "rc:tunnel.tcp.reject",
            "session_id": session,
            "flow_id": base + 1,
            "kind": "dial_failed",
            "reason": format!("refused {base}"),
        }),
        json!({
            "t": "rc:tunnel.tcp.half_close",
            "session_id": session,
            "flow_id": base,
            "direction": "dst_to_src",
        }),
        json!({
            "t": "rc:tunnel.tcp.closed",
            "session_id": session,
            "flow_id": base,
            "reason": "eof",
        }),
        json!({
            "t": "rc:tunnel.udp.accept",
            "session_id": session,
            "flow_id": base + 2,
            "dc_index": 2,
        }),
        json!({
            "t": "rc:tunnel.udp.reject",
            "session_id": session,
            "flow_id": base + 3,
            "kind": "dial_failed",
            "reason": format!("refused {base}"),
        }),
        json!({
            "t": "rc:tunnel.udp.closed",
            "session_id": session,
            "flow_id": base + 2,
            "reason": "idle_timeout",
        }),
        json!({
            "t": "rc:tunnel.sdp.answer",
            "session_id": session,
            "sdp": format!("v=0 answer {base}"),
        }),
        json!({
            "t": "rc:tunnel.ice",
            "session_id": session,
            "candidate": {
                "candidate": format!("candidate:{base} 1 udp 1 127.0.0.1 9 typ host"),
            },
        }),
        json!({
            "t": "rc:tunnel.quic.ready",
            "session_id": session,
            "cert_fingerprint": format!("{base:064x}"),
            "addrs": [format!("127.0.0.1:{}", 4000 + base)],
            "derp_pubkey": format!("{:064x}", base + 1),
        }),
        json!({
            "t": "rc:tunnel.terminate",
            "session_id": session,
            "reason": "io_error",
        }),
    ];
    for sent in frames {
        let t = sent["t"].as_str().expect("a frame's name").to_owned();
        send_frame(exit, sent.clone()).await;
        let got = read_until(client, &t)
            .await
            .unwrap_or_else(|| panic!("the client receives the exit's {t} ({base})"));
        for (field, value) in sent.as_object().expect("a frame is an object") {
            assert_eq!(
                &got[field], value,
                "{t} ({base}): {field} as the exit sent it: {got}"
            );
        }
    }
}

/// #4608 — the server relays the exit's frames to the client of the session
/// it serves: one frame of each relayed kind, and the same again from the
/// exit's next control socket, after its first one drops and the exit
/// reconnects within the grace.
#[tokio::test]
async fn the_exits_frames_reach_its_sessions_client_and_again_after_it_reconnects() {
    let app = TestApp::spawn_with_settings(|s| {
        // The grace keeps the session while the exit is away (R3).
        s.rc.tunnel_grace_secs = 30;
        // Fast presence writes, so the reconnect's offline and online marks
        // land inside their waits.
        s.rc.presence_batch_ms = 50;
    })
    .await;
    let seeded = app.seed_tenant("t4608-exit").await;
    let (a_id, a_tok) = enroll_agent(&app, &seeded, "mach-4608-A", "client-A").await;
    let (b_id, b_tok) = enroll_agent(&app, &seeded, "mach-4608-B", "exit-B").await;
    let mut a_ws = connect_agent_ws(&app, &a_tok, "client-A").await;
    let mut b_ws = connect_agent_ws(&app, &b_tok, "exit-B").await;
    wait_agent_online(&app, &seeded, &a_id).await;
    wait_agent_online(&app, &seeded, &b_id).await;
    send_frame(
        &mut a_ws,
        json!({
            "t": "rc:tunnel.hello",
            "role": "client",
            "version": "0.3.0",
            "supported_transports": ["webrtc-dc-v1"],
        }),
    )
    .await;
    let session = open_tunnel_from(&mut a_ws, &b_id).await;

    exit_frames_reach_the_client(&mut b_ws, &mut a_ws, &session, 1).await;

    // The exit's control socket drops, and the exit comes back on a new one
    // within the grace, after the gap a real reconnect has
    // (`wait_agent_offline`).
    let _ = b_ws.close(None).await;
    drop(b_ws);
    wait_agent_offline(&app, &seeded, &b_id).await;
    let mut b_ws = connect_agent_ws(&app, &b_tok, "exit-B").await;
    wait_agent_online(&app, &seeded, &b_id).await;

    exit_frames_reach_the_client(&mut b_ws, &mut a_ws, &session, 101).await;
}

#[tokio::test]
async fn agent_tunnel_open_cross_tenant_rejected() {
    // The cross-tenant wall holds for the agent-origination path: an agent
    // in tenant 1 must not open a tunnel to an agent in tenant 2.
    let app = TestApp::spawn().await;
    let t1 = app.seed_tenant("p3b2-xtenant-1").await;
    let t2 = app.seed_tenant("p3b2-xtenant-2").await;

    let (_a_id, a_tok) = enroll_agent(&app, &t1, "mach-p3b2-xt-A", "A").await;
    let (c_id, _c_tok) = enroll_agent(&app, &t2, "mach-p3b2-xt-C", "C").await;

    let mut a_ws = connect_agent_ws(&app, &a_tok, "A").await;

    a_ws.send(Message::Text(
        json!({
            "t": "rc:tunnel.open",
            "agent_id": c_id,
            "transport": "webrtc-dc-v1",
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();

    let err = read_until(&mut a_ws, "rc:error")
        .await
        .expect("agent A must receive rc:error for a cross-tenant open");
    assert_eq!(
        err["code"].as_str(),
        Some("cross_tenant"),
        "cross-tenant open must be refused with code=cross_tenant"
    );
}

/// What a test writes to an originating device's row, directly, while the device
/// is connected: the window a removal's write opens before its `rc:goodbye`.
enum OriginRow {
    /// `$set` these fields on the row.
    Set(bson::Document),
    /// Delete the row outright, as a temporary device's removal does.
    Gone,
}

/// #4639 — an originating device of `seeded`'s org, online, whose row is then
/// changed as `row` says: the answer to the `rc:tunnel.open` it sends next to
/// `target_id` over its own agent socket ([`open_answer`]), and whether a
/// session started for it (the by-origin index holds one, or a `peer_open` is
/// audited for it).
async fn open_from_an_origin_whose_row(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    target_id: &str,
    name: &str,
    row: OriginRow,
) -> (Value, bool) {
    use bson::{doc, oid::ObjectId};

    let machine = format!("mach-4639-origin-{name}");
    let (origin_id, token) = enroll_agent(app, seeded, &machine, name).await;
    let oid = ObjectId::parse_str(&origin_id).unwrap();
    let mut ws = connect_agent_ws(app, &token, name).await;
    // Online: the upgrade admitted the socket, and the hub registered it.
    wait_agent_online(app, seeded, &origin_id).await;
    let agents = app.db.collection::<bson::Document>("agents");
    match row {
        OriginRow::Set(fields) => {
            let changed = agents
                .update_one(doc! { "_id": oid }, doc! { "$set": fields })
                .await
                .unwrap();
            assert_eq!(changed.matched_count, 1, "{name}: the row is changed");
        }
        OriginRow::Gone => {
            let deleted = agents.delete_one(doc! { "_id": oid }).await.unwrap();
            assert_eq!(deleted.deleted_count, 1, "{name}: the row is deleted");
        }
    }
    send_frame(
        &mut ws,
        json!({
            "t": "rc:tunnel.open",
            "agent_id": target_id,
            "transport": "webrtc-dc-v1",
        }),
    )
    .await;
    let answer = open_answer(&mut ws).await;
    let indexed = app
        .state
        .network()
        .tunnel_sessions_by_origin_agent
        .get(&oid)
        .is_some_and(|sessions| !sessions.is_empty());
    let audited = app
        .db
        .collection::<bson::Document>("tunnel_audit")
        .count_documents(doc! { "origin_agent_id": oid, "kind": "peer_open" })
        .await
        .unwrap();
    (answer, indexed || audited > 0)
}

/// #4639 — each `rc:tunnel.open` a device sends over its own agent socket asks
/// fleet's rule for devices (`auth_agent::refusal_reason`) about the device's
/// own row, at step 3b of the open, as a tunnel client's open asks the
/// admission rule. A row the rule refuses, written while the device is connected,
/// is answered `rc:error` with code `origin_revoked` and the rule's reason, and
/// no session starts. One origin per refusal, each named by it; the rule reads
/// the deletion before the status. A live origin's open opens
/// (`agent_originates_tunnel_authorized_and_relayed_to_target`).
#[tokio::test]
async fn an_open_from_an_agent_origin_whose_row_is_refused_is_answered_origin_revoked() {
    use crate::tunnel_policy_permission_tests::assert_no_problems;
    use bson::doc;

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("t4639-origin-refused").await;
    // The device every open names: of the org, live and online.
    let (target_id, target_token) =
        enroll_agent(&app, &seeded, "mach-4639-refused-target", "target").await;
    let _target = connect_agent_ws(&app, &target_token, "target").await;
    wait_agent_online(&app, &seeded, &target_id).await;

    let mut wrong = Vec::new();
    for (name, fields, reason) in [
        (
            "Quarantined",
            doc! { "status": "quarantined" },
            "device is quarantined",
        ),
        // A tombstone that still reads `online`.
        (
            "Deleted",
            doc! { "deleted_at": bson::DateTime::now() },
            "device has been deleted",
        ),
        (
            "DeletedQuarantined",
            doc! { "deleted_at": bson::DateTime::now(), "status": "quarantined" },
            "device has been deleted",
        ),
    ] {
        let (answer, started) =
            open_from_an_origin_whose_row(&app, &seeded, &target_id, name, OriginRow::Set(fields))
                .await;
        let told = (
            answer["t"].as_str(),
            answer["code"].as_str(),
            answer["message"].as_str(),
        );
        if told != (Some("rc:error"), Some("origin_revoked"), Some(reason)) {
            wrong.push(format!(
                "{name}: wants rc:error origin_revoked with {reason:?}"
            ));
        }
        if started {
            wrong.push(format!("{name}: wants no session"));
        }
    }
    assert_no_problems("an open whose origin's row is refused", &wrong);
}

/// #4639 — an originating device whose row cannot be read is answered
/// `rc:error` with code `origin_lookup_failed`, which every client retries,
/// and never `origin_revoked`, which ends a route: here the row is deleted
/// outright while the device is connected, as a temporary device's removal
/// deletes it. No session starts.
#[tokio::test]
async fn an_open_from_an_agent_origin_whose_row_is_gone_is_answered_origin_lookup_failed() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("t4639-origin-gone").await;
    let (target_id, target_token) =
        enroll_agent(&app, &seeded, "mach-4639-gone-target", "target").await;
    let _target = connect_agent_ws(&app, &target_token, "target").await;
    wait_agent_online(&app, &seeded, &target_id).await;

    let (answer, started) =
        open_from_an_origin_whose_row(&app, &seeded, &target_id, "Gone", OriginRow::Gone).await;
    assert_eq!(
        (
            answer["t"].as_str(),
            answer["code"].as_str(),
            answer["message"].as_str(),
        ),
        (
            Some("rc:error"),
            Some("origin_lookup_failed"),
            Some("originating device could not be read; retry the open"),
        ),
        "a row that cannot be read is retried, never refused for good"
    );
    assert!(!started, "no session starts");
}

/// #4749 — the hello a device or a tunnel client sends before it opens a
/// session as that session's client.
fn client_hello() -> Value {
    json!({
        "t": "rc:tunnel.hello",
        "role": "client",
        "version": "0.3.0",
        "supported_transports": ["webrtc-dc-v1"],
    })
}

/// #4749 — the policy the forward cells run under: any principal of the org,
/// a device's or a tunnel client's, may reach the loopback range's high ports
/// on any of its devices, over TCP or UDP.
async fn allow_loopback_forwards(app: &TestApp, seeded: &crate::fixtures::seed::SeededTenant) {
    let resp = app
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
                "port_range": { "low": 9000, "high": 9999 }
            }],
        }))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "the policy is created: {}",
        resp.status()
    );
}

/// #4749 — a forward request over `proto` (`tcp` or `udp`) for `flow` on
/// `session`, to a port [`allow_loopback_forwards`] grants.
fn forward_request(proto: &str, session: &str, flow: u64) -> Value {
    json!({
        "t": format!("rc:tunnel.{proto}.request"),
        "session_id": session,
        "flow_id": flow,
        "dst_host": "127.0.0.1",
        "dst_port": 9000,
    })
}

/// #4749 — one of each frame, other than a forward request, that the server
/// relays from a session's client to its exit, under the name the exit hears
/// it by: an SDP offer, an ICE candidate and a QUIC candidate. `mark` tells
/// one call's frames from another's.
fn client_signals(session: &str, mark: u64) -> [Value; 3] {
    [
        json!({
            "t": "rc:tunnel.sdp.offer",
            "session_id": session,
            "sdp": format!("v=0 offer {mark}"),
        }),
        json!({
            "t": "rc:tunnel.ice",
            "session_id": session,
            "candidate": {
                "candidate": format!("candidate:{mark} 1 udp 1 127.0.0.1 9 typ host"),
            },
        }),
        json!({
            "t": "rc:tunnel.quic.candidate",
            "session_id": session,
            "addrs": [format!("127.0.0.1:{}", 4000 + mark)],
        }),
    ]
}

/// #4749 — the forward of `flow` over `proto`, refused for its origin: the
/// reject the session's client is told within 5 s, `acl_denied` with a reason
/// that starts `origin refused`. The reason, or what was wrong.
async fn refused_for_its_origin(
    ws: &mut AgentWs,
    proto: &str,
    flow: u64,
) -> Result<String, String> {
    use roomler_ai_mod_network::tunnel::REJECT_REASON_ORIGIN_REFUSED;

    let Some(reject) = frame_for_flow(ws, &format!("rc:tunnel.{proto}.reject"), flow).await else {
        return Err(format!(
            "{proto} flow {flow}: wants a reject, and none came within 5 s"
        ));
    };
    let reason = reject["reason"].as_str().unwrap_or_default();
    if reject["kind"] != "acl_denied" || !reason.starts_with(REJECT_REASON_ORIGIN_REFUSED) {
        return Err(format!(
            "{proto} flow {flow}: wants acl_denied with {REJECT_REASON_ORIGIN_REFUSED:?}: {reject}"
        ));
    }
    Ok(reason.to_string())
}

/// #4749 — the flows of the forwards the exit hears, in order, up to and with
/// `flow`'s, within 5 s. A forward the exit heard before `flow`'s is listed
/// before it.
async fn forwards_until(ws: &mut AgentWs, flow: u64) -> Vec<u64> {
    let mut heard = Vec::new();
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(until, ws.next()).await {
        let Message::Text(text) = msg else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if v["t"] == "rc:tunnel.tcp.forward" || v["t"] == "rc:tunnel.udp.forward" {
            let at = v["flow_id"].as_u64().unwrap_or_default();
            heard.push(at);
            if at == flow {
                break;
            }
        }
    }
    heard
}

/// #4749 — what the exit hears of `session` that the server relays from the
/// session's client (a forward, an SDP offer, an ICE or a QUIC candidate),
/// until the session's terminate or `until`: each such frame, and whether the
/// terminate came.
async fn relayed_until_its_end(
    ws: &mut AgentWs,
    session: &str,
    until: tokio::time::Instant,
) -> (Vec<Value>, bool) {
    let relayed = [
        "rc:tunnel.tcp.forward",
        "rc:tunnel.udp.forward",
        "rc:tunnel.sdp.offer",
        "rc:tunnel.ice",
        "rc:tunnel.quic.candidate",
    ];
    let mut heard = Vec::new();
    while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(until, ws.next()).await {
        let Message::Text(text) = msg else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if v["session_id"] != session {
            continue;
        }
        if v["t"] == "rc:tunnel.terminate" {
            return (heard, true);
        }
        if relayed.iter().any(|t| v["t"] == *t) {
            heard.push(v);
        }
    }
    (heard, false)
}

/// #4749 — once the server has ended a device origin's connection, the forward
/// gate reads that end before anything else: each forward the device asks for
/// on its session, TCP and UDP, is refused `acl_denied` with `origin refused`,
/// and audited, and the three frames the server relays from a session's client
/// (an SDP offer, an ICE and a QUIC candidate) are relayed no more. The exit
/// hears none of it, up to the session's end within the bound. The device's row
/// stays live throughout: the end alone is what is read. Before the end, each
/// of those frames reaches the exit.
#[tokio::test]
async fn a_forward_from_an_origin_the_server_has_ended_is_refused_and_its_exit_hears_nothing() {
    use crate::tunnel_policy_permission_tests::assert_no_problems;
    use bson::{doc, oid::ObjectId};
    use roomler_ai_mod_fleet::hub::KickOutcome;

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("t4749-ended").await;
    allow_loopback_forwards(&app, &seeded).await;
    let (a_id, a_tok) = enroll_agent(&app, &seeded, "mach-4749-ended-A", "origin-A").await;
    let (b_id, b_tok) = enroll_agent(&app, &seeded, "mach-4749-ended-B", "exit-B").await;
    let mut a_ws = connect_agent_ws(&app, &a_tok, "origin-A").await;
    let mut b_ws = connect_agent_ws(&app, &b_tok, "exit-B").await;
    wait_agent_online(&app, &seeded, &a_id).await;
    wait_agent_online(&app, &seeded, &b_id).await;
    send_frame(&mut a_ws, client_hello()).await;
    let session = open_tunnel_from(&mut a_ws, &b_id).await;

    // While the server holds the device's connection, each frame reaches the
    // exit.
    for sent in client_signals(&session, 1) {
        let t = sent["t"].as_str().expect("a frame's name").to_owned();
        send_frame(&mut a_ws, sent).await;
        let heard = read_until(&mut b_ws, &t)
            .await
            .unwrap_or_else(|| panic!("the exit hears the device's {t}"));
        assert_eq!(heard["session_id"], session.as_str(), "{heard}");
    }
    for (proto, flow) in [("tcp", 1), ("udp", 2)] {
        send_frame(&mut a_ws, forward_request(proto, &session, flow)).await;
        frame_for_flow(&mut b_ws, &format!("rc:tunnel.{proto}.forward"), flow)
            .await
            .unwrap_or_else(|| panic!("the exit hears the device's {proto} forward"));
    }

    // The server ends the device's connection, untold; its row stays live.
    let origin = ObjectId::parse_str(&a_id).unwrap();
    let kicked = app.state.fleet().rc_hub.kick_removed_agent(origin, false);
    assert_eq!(
        kicked,
        KickOutcome::NotTold,
        "the server ends the device's connection"
    );
    let until = tokio::time::Instant::now() + REMOVED_CLOSE_WITHIN + Duration::from_secs(5);

    for sent in client_signals(&session, 2) {
        send_frame(&mut a_ws, sent).await;
    }
    let mut wrong = Vec::new();
    for (proto, flow) in [("tcp", 3), ("udp", 4)] {
        send_frame(&mut a_ws, forward_request(proto, &session, flow)).await;
        if let Err(e) = refused_for_its_origin(&mut a_ws, proto, flow).await {
            wrong.push(e);
        }
    }
    let audited = app
        .db
        .collection::<bson::Document>("tunnel_audit")
        .count_documents(doc! {
            "tunnel_session_id": ObjectId::parse_str(&session).unwrap(),
            "kind": "tcp_reject",
            "reason": { "$regex": "origin refused" },
        })
        .await
        .unwrap();
    if audited != 2 {
        wrong.push(format!("wants both refusals audited, and {audited} are"));
    }
    let (heard, ended) = relayed_until_its_end(&mut b_ws, &session, until).await;
    if !heard.is_empty() {
        wrong.push(format!(
            "wants the exit to hear nothing more from the device, and it heard {heard:?}"
        ));
    }
    if !ended {
        wrong.push("wants the session to end within the bound".into());
    }
    assert_no_problems("a forward from an origin the server has ended", &wrong);
}

/// #4749 — a device origin's forward reads the device's own row, in the read
/// that fetches the exit's, and judges it by fleet's rule for a device
/// (`auth_agent::refusal_reason`), as the device's open does: quarantined or
/// deleted refuses the forward `acl_denied` with `origin refused` and the
/// rule's reason, and a row that cannot be read, here gone outright, refuses
/// it too. A refusal ends neither the session nor the socket: with the row as
/// it was, the next forward reaches the exit, and the exit never hears a
/// refused one. The pod's row round is off here, so what is seen is the
/// forward's own read.
#[tokio::test]
async fn a_forward_from_a_device_is_refused_while_its_row_refuses_it_or_cannot_be_read() {
    use crate::tunnel_policy_permission_tests::assert_no_problems;
    use bson::{doc, oid::ObjectId};
    use roomler_ai_mod_network::tunnel::REJECT_REASON_ORIGIN_REFUSED;

    let app = TestApp::spawn_with_settings(|s| s.rc.row_liveness_check = false).await;
    let seeded = app.seed_tenant("t4749-row").await;
    allow_loopback_forwards(&app, &seeded).await;
    let (a_id, a_tok) = enroll_agent(&app, &seeded, "mach-4749-row-A", "origin-A").await;
    let (b_id, b_tok) = enroll_agent(&app, &seeded, "mach-4749-row-B", "exit-B").await;
    let mut a_ws = connect_agent_ws(&app, &a_tok, "origin-A").await;
    let mut b_ws = connect_agent_ws(&app, &b_tok, "exit-B").await;
    wait_agent_online(&app, &seeded, &a_id).await;
    wait_agent_online(&app, &seeded, &b_id).await;
    send_frame(&mut a_ws, client_hello()).await;
    let session = open_tunnel_from(&mut a_ws, &b_id).await;
    let origin = ObjectId::parse_str(&a_id).unwrap();
    let agents = app.db.collection::<bson::Document>("agents");
    let as_it_was = agents
        .find_one(doc! { "_id": origin })
        .await
        .unwrap()
        .expect("the device's row");

    let mut wrong = Vec::new();
    let mut flow = 0;
    for (name, row, why) in [
        (
            "Quarantined",
            OriginRow::Set(doc! { "status": "quarantined" }),
            Some("device is quarantined"),
        ),
        // A tombstone that still reads `online`.
        (
            "Deleted",
            OriginRow::Set(doc! { "deleted_at": bson::DateTime::now() }),
            Some("device has been deleted"),
        ),
        ("Gone", OriginRow::Gone, None),
    ] {
        // As it was, the forward reaches the exit, and no refused one came
        // before it.
        flow += 1;
        send_frame(&mut a_ws, forward_request("tcp", &session, flow)).await;
        let heard = forwards_until(&mut b_ws, flow).await;
        if heard != [flow] {
            wrong.push(format!(
                "{name}: wants the exit to hear forward {flow} alone, and it heard {heard:?}"
            ));
        }
        match row {
            OriginRow::Set(fields) => {
                let changed = agents
                    .update_one(doc! { "_id": origin }, doc! { "$set": fields })
                    .await
                    .unwrap();
                assert_eq!(changed.matched_count, 1, "{name}: the row is changed");
            }
            OriginRow::Gone => {
                let deleted = agents.delete_one(doc! { "_id": origin }).await.unwrap();
                assert_eq!(deleted.deleted_count, 1, "{name}: the row is deleted");
            }
        }
        flow += 1;
        send_frame(&mut a_ws, forward_request("tcp", &session, flow)).await;
        match refused_for_its_origin(&mut a_ws, "tcp", flow).await {
            Ok(reason) => {
                if let Some(why) = why
                    && reason != format!("{REJECT_REASON_ORIGIN_REFUSED}: {why}")
                {
                    wrong.push(format!(
                        "{name}: wants the rule's reason {why:?}, and the reason is {reason:?}"
                    ));
                }
            }
            Err(e) => wrong.push(format!("{name}: {e}")),
        }
        // The row as it was.
        agents.delete_one(doc! { "_id": origin }).await.unwrap();
        agents.insert_one(as_it_was.clone()).await.unwrap();
    }
    flow += 1;
    send_frame(&mut a_ws, forward_request("tcp", &session, flow)).await;
    let heard = forwards_until(&mut b_ws, flow).await;
    if heard != [flow] {
        wrong.push(format!(
            "wants the session to carry forward {flow} alone to the exit, and it heard {heard:?}"
        ));
    }
    assert_no_problems("a forward from a device whose row refuses it", &wrong);
}

/// #4749 — a tunnel client's forward asks the admission rule
/// (`tunnel_admission::refusal`) about the client's row, with the generation
/// its socket was admitted at, as its open does: once the client is deleted,
/// as its removal writes its row, its next forward is refused `acl_denied`
/// with `origin refused` and the rule's reason, the exit hears no forward, and
/// the socket is still served, its 60 s check yet to run.
#[tokio::test]
async fn a_forward_from_a_deleted_tunnel_client_is_refused_before_its_sockets_next_check() {
    use bson::oid::ObjectId;
    use roomler_ai_mod_network::tunnel::REJECT_REASON_ORIGIN_REFUSED;
    use roomler_ai_mod_network::tunnel_admission::Refusal;

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("t4749-client-deleted").await;
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    allow_loopback_forwards(&app, &seeded).await;
    let (exit_id, exit_token) = enroll_agent(&app, &seeded, "mach-4749-client-exit", "exit").await;
    let mut exit = connect_agent_ws(&app, &exit_token, "exit").await;
    wait_agent_online(&app, &seeded, &exit_id).await;
    let (client_id, token) =
        enroll_tunnel_client_with_token(&app, &seeded, "mach-4749-client", "Deleted").await;
    let cid = ObjectId::parse_str(&client_id).unwrap();
    let mut client = connect_tunnel_client(&app, &token).await;
    send_frame(&mut client, client_hello()).await;
    let session = open_tunnel_from(&mut client, &exit_id).await;

    send_frame(&mut client, forward_request("tcp", &session, 1)).await;
    assert_eq!(
        forwards_until(&mut exit, 1).await,
        [1],
        "the live client's forward reaches the exit"
    );

    assert!(
        app.state
            .network()
            .tunnel_clients
            .soft_delete(tid, cid)
            .await
            .unwrap(),
        "the client's row reads deleted"
    );
    send_frame(&mut client, forward_request("tcp", &session, 2)).await;
    let reason = refused_for_its_origin(&mut client, "tcp", 2)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        reason,
        format!(
            "{REJECT_REASON_ORIGIN_REFUSED}: {}",
            Refusal::Deleted.reason()
        ),
        "the rule's reason"
    );
    served_unrevoked(&mut client)
        .await
        .expect("the socket is still served: its check has not run");
    // A forward relayed to the exit would have been queued to it before the
    // reject was queued to the client.
    let mut heard = Vec::new();
    let until = tokio::time::Instant::now() + Duration::from_secs(1);
    while let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout_at(until, exit.next()).await
    {
        if let Ok(v) = serde_json::from_str::<Value>(&text)
            && v["t"] == "rc:tunnel.tcp.forward"
        {
            heard.push(v);
        }
    }
    assert!(heard.is_empty(), "the exit hears no forward: {heard:?}");
}

/// #4749 — the control: the forwards of a live origin reach their exit, as
/// they did before the forward gate read the origin. A device's TCP and UDP
/// forwards to another device, its forward to itself (the one row is both the
/// origin's and the exit's), and a tunnel client's forward.
#[tokio::test]
async fn a_forward_from_a_live_origin_is_admitted_as_before() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("t4749-live").await;
    allow_loopback_forwards(&app, &seeded).await;
    let (a_id, a_tok) = enroll_agent(&app, &seeded, "mach-4749-live-A", "origin-A").await;
    let (b_id, b_tok) = enroll_agent(&app, &seeded, "mach-4749-live-B", "exit-B").await;
    let mut a_ws = connect_agent_ws(&app, &a_tok, "origin-A").await;
    let mut b_ws = connect_agent_ws(&app, &b_tok, "exit-B").await;
    wait_agent_online(&app, &seeded, &a_id).await;
    wait_agent_online(&app, &seeded, &b_id).await;
    send_frame(&mut a_ws, client_hello()).await;

    let to_b = open_tunnel_from(&mut a_ws, &b_id).await;
    for (proto, flow) in [("tcp", 1), ("udp", 2)] {
        send_frame(&mut a_ws, forward_request(proto, &to_b, flow)).await;
        let heard = frame_for_flow(&mut b_ws, &format!("rc:tunnel.{proto}.forward"), flow)
            .await
            .unwrap_or_else(|| panic!("the device's {proto} forward reaches the other device"));
        assert_eq!(heard["session_id"], to_b.as_str(), "{heard}");
    }

    let to_a = open_tunnel_from(&mut a_ws, &a_id).await;
    send_frame(&mut a_ws, forward_request("tcp", &to_a, 3)).await;
    let heard = frame_for_flow(&mut a_ws, "rc:tunnel.tcp.forward", 3)
        .await
        .expect("the device's forward to itself reaches it");
    assert_eq!(heard["session_id"], to_a.as_str(), "{heard}");

    let (_, token) =
        enroll_tunnel_client_with_token(&app, &seeded, "mach-4749-live-client", "Live").await;
    let mut client = connect_tunnel_client(&app, &token).await;
    send_frame(&mut client, client_hello()).await;
    let from_client = open_tunnel_from(&mut client, &b_id).await;
    send_frame(&mut client, forward_request("tcp", &from_client, 4)).await;
    let heard = frame_for_flow(&mut b_ws, "rc:tunnel.tcp.forward", 4)
        .await
        .expect("the tunnel client's forward reaches the device");
    assert_eq!(heard["session_id"], from_client.as_str(), "{heard}");
}

/// Enroll an agent via the agent LIBRARY (returns a full `AgentConfig` pointed
/// at the test server), so we can run its real `signaling::run` loop in-process.
/// Mirrors `agent_tests::enrol_via_agent_lib` (duplicated so the tunnel suite
/// stands alone).
pub(crate) async fn enrol_agent_lib(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    machine_id: &str,
    machine_name: &str,
) -> AgentConfig {
    let et: Value = app
        .auth_post(
            &format!("/api/tenant/{}/agent/enroll-token", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    enrollment::enroll(enrollment::EnrollInputs {
        server_url: &app.base_url,
        enrollment_token: et["enrollment_token"].as_str().unwrap(),
        machine_id,
        machine_name,
        install: None,
        program: enrollment::EnrollingProgram::new(
            enrollment::EnrollingProgramName::Roomlerd,
            env!("CARGO_PKG_VERSION"),
        ),
    })
    .await
    .expect("agent enrollment")
}

/// Run the origin agent's real signaling loop with a caller-supplied
/// [`TunnelClientHub`] (so the test can drive `create_forward` on the SAME hub
/// the loop publishes its egress into). Mirrors
/// `agent_tests::spawn_agent_signaling` + the extra P3b-2 PR-C hub arg.
pub(crate) fn spawn_origin_signaling(
    cfg: AgentConfig,
    hub: TunnelClientHub,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    spawn_origin_signaling_with(cfg, hub, stop_rx, false)
}

/// [`spawn_origin_signaling`] with FR-158's tunnel switch on
/// (`tunnel_sessions_survive_reattach`), as a device that set it runs.
pub(crate) fn spawn_origin_signaling_keeping(
    cfg: AgentConfig,
    hub: TunnelClientHub,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    spawn_origin_signaling_with(cfg, hub, stop_rx, true)
}

/// [`spawn_origin_signaling`], with the tunnel switch read from the caller
/// rather than the environment.
fn spawn_origin_signaling_with(
    cfg: AgentConfig,
    hub: TunnelClientHub,
    stop_rx: tokio::sync::watch::Receiver<bool>,
    keep_tunnels: bool,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let connected = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (view_tx, _view_rx) = tokio::sync::watch::channel(Default::default());
        let broker = roomlerd::consent::ConsentBroker::new(
            roomlerd::consent::Mode::AutoGrant,
            std::env::temp_dir().join(format!("roomler-test-consent-{}", cfg.agent_id)),
        )
        .expect("consent broker init");
        // Read before `cfg` is moved into the call below.
        let exec_enabled = cfg.exec_enabled;
        let remote_config_enabled = cfg.remote_config_enabled;
        let _ = signaling::run(
            // #4611 — every session peer this loop builds gathers on loopback.
            signaling::OrgCtx::primary(roomlerd::token_slot::TokenSlot::new(
                cfg.agent_token.clone(),
            ))
            .with_rc_gather(Gather::LoopbackOnly)
            .with_tunnel_keep(keep_tunnels),
            // FR-43 P2b — no GUI-worker delegation in tests: `Off` is not a
            // stub but the real production value on every platform except a
            // macOS daemon supervising a worker, or the worker it supervises.
            roomlerd::delegate::Delegation::Off,
            cfg,
            EncoderPreference::Software,
            stop_rx,
            connected,
            view_tx,
            // B1 — the RTT-prober bridge slot. Tests never install a hook, so
            // an empty slot is the correct value, not a stub.
            Default::default(),
            broker,
            hub,
            // Remote config: tests never PUSH one, but the live `exec_enabled`
            // must still be SEEDED from the config this agent was handed —
            // which is exactly what `main.rs` does. See agent_exec_tests for
            // the failure hardcoding `false` produced.
            roomlerd::remote_config::RemoteConfigServices::new(
                std::path::PathBuf::from("unused-in-tests.toml"),
                std::sync::Arc::new(tokio::sync::Mutex::new(())),
                exec_enabled,
                remote_config_enabled,
            ),
            // FR-27 — the live remote-control session registry. Tests never
            // read it back, but the signalling loop registers into it, so a
            // fresh one per harness is the honest value (not a shared global
            // that would leak sessions between tests).
            roomlerd::rc_sessions::RcSessionRegistry::new(),
        )
        .await;
    })
}

/// A free loopback TCP port (bind :0 → read the port → drop). The daemon's
/// `create_forward` re-binds it; the tiny window is a non-issue in a test.
pub(crate) async fn free_local_port() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    port
}

#[tokio::test]
async fn agent_daemon_originated_forward_reaches_target() {
    // P3b-2 PR-C — the DAEMON consumer, end-to-end. Origin agent A runs its REAL
    // signaling loop with a `TunnelClientHub`; the test drives `create_forward`
    // on that same hub (as the LocalAPI verb does). This exercises the full
    // daemon-origination path through BOTH the PR-B2 server code and the PR-C
    // client code:
    //   create_forward → supervised session → DaemonSink stamps `open_nonce`
    //   onto rc:tunnel.open → server relay_tunnel_client_msg_from_agent →
    //   Principal::Agent authz (all_users policy) → rc:tunnel.opened →
    //   client_mgr::intercept_server_msg demuxes it BACK BY NONCE → the driver
    //   builds its peer + sends the SDP offer → the server relays it to target B.
    // Asserting B receives rc:tunnel.sdp.offer is robust: the offer is sent right
    // after create_offer(), NOT gated on ICE completion (the in-process-ICE
    // flakiness the suite avoids happens later, at DC-pool establishment, which
    // this test never reaches — it kills the flow first).
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("p3b2c-daemon-orig").await;

    // all_users loopback policy authorizes A's agent principal to reach B.
    let policy = json!({
        "name": "allow-loopback",
        "subjects": [{ "kind": "all_users" }],
        "targets": [{ "kind": "all_agents" }],
        "allowlist": [{
            "host_pattern": { "kind": "cidr", "value": "127.0.0.0/8" },
            "port_range": { "low": 9000, "high": 9999 }
        }],
        "max_concurrent_flows": 32,
        "max_bytes_per_session": 1048576
    });
    app.auth_post(
        &format!("/api/tenant/{}/tunnel-policy", seeded.tenant_id),
        &seeded.admin.access_token,
    )
    .json(&policy)
    .send()
    .await
    .unwrap();

    // Target B: a raw agent WS kept alive so B stays online (the server checks
    // the target is online at open time). We assert on A's flow state, not B's
    // frames, so B is a keep-alive only.
    let (b_id, b_tok) = enroll_agent(&app, &seeded, "mach-p3b2c-B", "target-B").await;
    let mut b_ws = connect_agent_ws(&app, &b_tok, "target-B").await;
    wait_agent_online(&app, &seeded, &b_id).await;

    // Origin A: its REAL signaling loop + the hub we drive.
    let a_cfg = enrol_agent_lib(&app, &seeded, "mach-p3b2c-A", "origin-A").await;
    let a_id = a_cfg.agent_id.clone();
    let hub = TunnelClientHub::new_with("0.3.0-test".into(), Gather::LoopbackOnly);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig = spawn_origin_signaling(a_cfg, hub.clone(), stop_rx);
    wait_agent_online(&app, &seeded, &a_id).await;

    // Drive the daemon consumer: open a forward to B over A's own agent WS.
    let local = free_local_port().await;
    let flow_id = hub
        .create_forward(&b_id, local, "127.0.0.1:9000", "webrtc", "")
        .await
        .expect("create_forward registers the flow");

    // `flows()` reflects the live flow (structural fields; throughput is P3b-3).
    let snap = hub.flows_snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].id, flow_id);
    assert_eq!(snap[0].target.as_deref(), Some("127.0.0.1:9000"));
    assert_eq!(snap[0].node.as_deref(), Some(b_id.as_str()));

    // FR-86 P1 (AC3) — the flow owns its listener: it is bound when the
    // supervisor starts, before any session exists, so a client that connects
    // while the open is still in flight is ACCEPTED and held — not refused as
    // it was when the session bound the port only after its data plane came
    // up (which this test never reaches). The supervisor binds asynchronously,
    // so the connect is polled briefly.
    let mut early_client = None;
    for _ in 0..40 {
        match tokio::net::TcpStream::connect(("127.0.0.1", local)).await {
            Ok(s) => {
                early_client = Some(s);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let mut early_client =
        early_client.expect("the flow's listener must accept a client before any carrier is ready");
    {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 4];
        assert!(
            tokio::time::timeout(Duration::from_millis(300), early_client.read(&mut buf))
                .await
                .is_err(),
            "a connection arriving before a carrier is held open, not closed"
        );
    }

    // Poll until the flow records its NEGOTIATED transport — proving the open
    // handshake completed AND the hub demuxed `rc:tunnel.opened` BACK BY NONCE
    // (the per-session `ChannelSource` records the negotiated transport only
    // when it yields the `opened` frame to the driver). This is the full
    // daemon-consumer path: create_forward → nonce-stamped `rc:tunnel.open` →
    // server `Principal::Agent` authz (all_users policy) → `rc:tunnel.opened` →
    // nonce demux. It stops at the OPEN, before the in-process WebRTC DC data
    // plane the suite avoids as flaky — the subsequent peer build + offer are
    // aborted with the flow below.
    let mut negotiated = None;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(t) = hub.negotiated_transport(&flow_id) {
            negotiated = Some(t);
            break;
        }
    }
    assert_eq!(
        negotiated.as_deref(),
        Some("webrtc-dc-v1"),
        "the daemon-originated session must open + demux rc:tunnel.opened by nonce \
         (negotiated transport recorded on the flow)"
    );
    // #1685 — an open the server ACCEPTED is not a serving flow: this test never
    // reaches the data plane, so no listener is bound, and the Flows column
    // keeps its liveness word instead of claiming the transport.
    let shown = hub.flows_snapshot()[0].transport.clone();
    assert!(
        shown == "connecting" || shown == "down",
        "an accepted open with no bound listener must not read as serving: {shown}"
    );

    // kill_flow tears it down + deregisters.
    assert!(
        hub.kill_flow(&flow_id),
        "kill_flow removes the registered flow"
    );
    assert!(hub.flows_snapshot().is_empty(), "flows() empty after kill");

    // FR-86 P1 — the kill releases the held connection (the client sees EOF)
    // and unbinds the flow's port.
    {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 4];
        match tokio::time::timeout(Duration::from_secs(2), early_client.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => {}
            Ok(Ok(n)) => panic!("expected the held connection to close on kill, read {n} bytes"),
            Err(_) => panic!("kill_flow must release a connection the flow was holding"),
        }
    }
    let mut rebound = false;
    for _ in 0..40 {
        if tokio::net::TcpListener::bind(("127.0.0.1", local))
            .await
            .is_ok()
        {
            rebound = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(rebound, "kill_flow must unbind the flow's port");

    // #1754 — killing the flow must TELL THE EXIT AGENT, so it drops its
    // per-session peer (ICE sockets + the DC pool) instead of leaking it. B is a
    // raw agent WS here, so we assert the wire contract end to end: kill_flow →
    // `rc:tunnel.terminate` on A's WS → server
    // (`relay_tunnel_client_msg_from_agent`) → `rc:tunnel.terminate` relayed to
    // target B. Before the fix, kill_flow only aborted the supervisor and no
    // terminate was ever sent — field-measured on 0.4.110, a macOS root exit
    // agent's UDP sockets climbed 5 → 11 → 16 across five kills. (A client that
    // never sends one is layer B's job: the agent reaps on its own signals,
    // `agents/roomlerd/src/tunnel/reap.rs`.)
    let terminated = read_until(&mut b_ws, "rc:tunnel.terminate").await;
    assert!(
        terminated.is_some(),
        "after kill_flow the exit agent (B) must receive rc:tunnel.terminate (#1754)"
    );

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(3), sig).await;
}

/// R3 grace fixture — a tunnel CLIENT (agent A) with an OPEN session to target
/// agent B, on an app whose `rc.tunnel_grace_secs` is `grace`. Returns A's WS
/// (watch it for `rc:tunnel.terminate`), B's WS (drop it to fire
/// `terminate_sessions_targeting_agent`), and the pieces to RE-connect B.
struct GraceRig {
    app: TestApp,
    seeded: crate::fixtures::seed::SeededTenant,
    a_ws: AgentWs,
    b_ws: AgentWs,
    b_id: String,
    b_tok: String,
}

async fn open_client_tunnel_to_target(grace: u64, tag: &str) -> GraceRig {
    let app = TestApp::spawn_with_settings(move |s| {
        s.rc.tunnel_grace_secs = grace;
        // Fast presence writes so an offline→online transition on a reconnect
        // lands well inside `wait_agent_online`'s budget.
        s.rc.presence_batch_ms = 50;
    })
    .await;
    let seeded = app.seed_tenant(tag).await;

    // any user (⇒ any principal, incl. an agent) may reach 127.0.0.1:9000-9999
    let policy = json!({
        "name": "allow-loopback",
        "subjects": [{ "kind": "all_users" }],
        "targets": [{ "kind": "all_agents" }],
        "allowlist": [{
            "host_pattern": { "kind": "cidr", "value": "127.0.0.0/8" },
            "port_range": { "low": 9000, "high": 9999 }
        }],
        "max_concurrent_flows": 32,
        "max_bytes_per_session": 1048576
    });
    app.auth_post(
        &format!("/api/tenant/{}/tunnel-policy", seeded.tenant_id),
        &seeded.admin.access_token,
    )
    .json(&policy)
    .send()
    .await
    .unwrap();

    let (a_id, a_tok) = enroll_agent(&app, &seeded, &format!("mach-{tag}-A"), "origin-A").await;
    let (b_id, b_tok) = enroll_agent(&app, &seeded, &format!("mach-{tag}-B"), "target-B").await;
    let mut a_ws = connect_agent_ws(&app, &a_tok, "origin-A").await;
    let b_ws = connect_agent_ws(&app, &b_tok, "target-B").await;
    wait_agent_online(&app, &seeded, &a_id).await;
    wait_agent_online(&app, &seeded, &b_id).await;

    // A drives the tunnel-client role and opens a session to target B — this is
    // what populates `tunnel_sessions_by_target_agent[b_id]`.
    a_ws.send(Message::Text(
        json!({
            "t": "rc:tunnel.hello",
            "role": "client",
            "version": "0.3.0",
            "supported_transports": ["webrtc-dc-v1"],
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    a_ws.send(Message::Text(
        json!({
            "t": "rc:tunnel.open",
            "agent_id": b_id,
            "transport": "webrtc-dc-v1",
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    read_until(&mut a_ws, "rc:tunnel.opened")
        .await
        .expect("A must receive rc:tunnel.opened for its own origination");

    GraceRig {
        app,
        seeded,
        a_ws,
        b_ws,
        b_id,
        b_tok,
    }
}

#[tokio::test]
async fn tunnel_grace_defers_then_terminates_when_target_stays_offline() {
    // R3 — with `rc.tunnel_grace_secs > 0`, a target agent's control-WS drop
    // must NOT immediately terminate the sessions aimed at it (the pre-R3
    // behaviour with grace=0): the server holds them for the window, then
    // terminates BECAUSE the agent stayed offline. This is the server half that
    // lets the agent's surviving QUIC peers ride out a WS blip.
    let mut rig = open_client_tunnel_to_target(2, "r3-grace-expire").await;

    // The event that fires `terminate_sessions_targeting_agent(b_id)`.
    rig.b_ws.close(None).await.ok();

    // Inside the grace window the client (A) must see NO terminate. Earliest a
    // terminate could arrive is detection + 2 s, so a 1 s watch must time out.
    let early = tokio::time::timeout(
        Duration::from_millis(1000),
        read_until(&mut rig.a_ws, "rc:tunnel.terminate"),
    )
    .await;
    assert!(
        early.is_err(),
        "grace must DEFER termination: A received rc:tunnel.terminate inside the grace window"
    );

    // After the window (target still offline) the server DOES terminate; A gets
    // the push. read_until's own 5 s deadline covers the remaining ~1 s + slop.
    let terminated = read_until(&mut rig.a_ws, "rc:tunnel.terminate").await;
    assert!(
        terminated.is_some(),
        "grace expired with the target still offline ⇒ the session must terminate"
    );
}

#[tokio::test]
async fn tunnel_grace_reregister_cancels_terminate() {
    // R3 — if the target agent re-registers within the grace window, the
    // pending termination is CANCELLED and the client's session is preserved:
    // exactly the WS-blip survival the pairing exists for. A 4 s grace leaves
    // the reconnect + hub re-registration comfortably ahead of the deadline.
    let mut rig = open_client_tunnel_to_target(4, "r3-grace-cancel").await;

    // Target's WS blips...
    rig.b_ws.close(None).await.ok();
    // ...a real blip has a GAP: let the server observe the drop (teardown +
    // offline mark) BEFORE the reconnect, so the new hello can't race the old
    // connection's teardown (a presence-layer concern, not this test's
    // subject). Then it reconnects on the SAME machine id (⇒ same agent row /
    // hub key) well inside the 4 s window.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let _b_ws2 = connect_agent_ws(&rig.app, &rig.b_tok, "target-B").await;
    wait_agent_online(&rig.app, &rig.seeded, &rig.b_id).await;

    // Watch A across the grace deadline (~4 s from the drop, i.e. ~3 s from
    // here) and assert NO `rc:tunnel.terminate` arrives — the re-registration
    // cancelled it. A self-controlled 5 s watch (not `read_until`, whose own
    // 5 s cap could stop short of a late deadline) straddles it.
    let saw_terminate = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rig.a_ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&text)
                        && v.get("t").and_then(|x| x.as_str()) == Some("rc:tunnel.terminate")
                    {
                        return true;
                    }
                }
                Some(Ok(_)) => continue,
                Some(Err(_)) | None => return false,
            }
        }
    })
    .await;
    assert!(
        !matches!(saw_terminate, Ok(true)),
        "a re-register within grace must CANCEL the pending terminate (A received one)"
    );
}

/// #3636 — the ids a tunnel-policy answer carries, and what saving one back
/// stores.
///
/// Every answer (create, list, get, update) names a subject's or a target's id
/// as the 24-hex string `docs/api.md` promises. The web app reads it as a
/// string, names the subject by it, and its editor sends it back on save; the
/// answers carried bson's extended JSON `{"$oid": …}` before, which the
/// Tunnel ACL tab printed as `[object Object]`. What a save stores, what the
/// forward gate compiles and what `forget_agent` (#3627) finds are pinned
/// here too: the fix is a projection at the route, and none of them may move.
mod policy_ids_on_the_wire {
    use super::*;
    use crate::fixtures::seed::SeededTenant;
    use crate::tunnel_policy_permission_tests::call;
    use bson::{Bson, RawDocumentBuf, doc, oid::ObjectId, spec::ElementType};
    use std::collections::BTreeMap;

    /// `(kind, id)` of one subject or target as a request names it and an
    /// answer must carry it back; `None` for a catch-all.
    type Entry = (&'static str, Option<String>);

    /// One org with one of every kind a tunnel policy names by id: its owner,
    /// a role of the org, an enrolled tunnel client and an enrolled device.
    struct EveryKind {
        seeded: SeededTenant,
        user: String,
        role: String,
        client: String,
        device: String,
    }

    impl EveryKind {
        fn tenant(&self, tail: &str) -> String {
            format!("/api/tenant/{}{tail}", self.seeded.tenant_id)
        }

        fn token(&self) -> &str {
            &self.seeded.admin.access_token
        }

        fn tid(&self) -> ObjectId {
            ObjectId::parse_str(&self.seeded.tenant_id).unwrap()
        }

        /// The subjects a policy names by id, in the order an admin listed them.
        fn id_subjects(&self) -> Vec<Entry> {
            vec![
                ("user_id", Some(self.user.clone())),
                ("role_id", Some(self.role.clone())),
                ("tunnel_client_id", Some(self.client.clone())),
                ("agent_id", Some(self.device.clone())),
            ]
        }

        fn id_targets(&self) -> Vec<Entry> {
            vec![("agent_id", Some(self.device.clone()))]
        }
    }

    async fn every_kind(app: &TestApp, tag: &str) -> EveryKind {
        let seeded = app.seed_tenant(tag).await;
        let (status, role) = call(
            app,
            "POST",
            &format!("/api/tenant/{}/role", seeded.tenant_id),
            &seeded.admin.access_token,
            Some(json!({ "name": "tunnel operators", "permissions": 0 })),
        )
        .await;
        assert_eq!(status, 200, "the owner makes a role: {role}");
        let role = role["id"].as_str().expect("role id").to_string();
        let client =
            enroll_tunnel_client(app, &seeded, &format!("mach-{tag}-client"), "acl-client").await;
        let (device, _token) =
            enroll_agent(app, &seeded, &format!("mach-{tag}-device"), "acl-device").await;
        let user = seeded.admin.id.clone();
        EveryKind {
            seeded,
            user,
            role,
            client,
            device,
        }
    }

    fn hex_id(id: &str) -> Value {
        json!(id)
    }

    /// The form every answer carried before #3636, which a request still takes.
    fn extended_json_id(id: &str) -> Value {
        json!({ "$oid": id })
    }

    /// `want` as a request body names it: `{kind, id}`, the id written by
    /// `id_form`; a catch-all as a bare `{kind}`.
    fn entries(want: &[Entry], id_form: fn(&str) -> Value) -> Value {
        Value::Array(
            want.iter()
                .map(|(kind, id)| match id {
                    Some(id) => json!({ "kind": kind, "id": id_form(id) }),
                    None => json!({ "kind": kind }),
                })
                .collect(),
        )
    }

    /// A policy that reaches nothing: TEST-NET-1, port 9.
    fn policy_body(name: &str, subjects: Value, targets: Value) -> Value {
        json!({
            "name": name,
            "subjects": subjects,
            "targets": targets,
            "allowlist": [{
                "host_pattern": { "kind": "cidr", "value": "192.0.2.1/32" },
                "port_range": { "low": 9, "high": 9 },
                "proto": "tcp"
            }],
        })
    }

    /// The two policies the cells start from: one that names a user, a role,
    /// a tunnel client and a device (and the device as its target), and one
    /// with the two catch-alls. Their ids, in that order.
    async fn create_both(app: &TestApp, k: &EveryKind) -> (String, String) {
        let mut ids = Vec::new();
        for body in [
            policy_body(
                "names every kind",
                entries(&k.id_subjects(), hex_id),
                entries(&k.id_targets(), hex_id),
            ),
            policy_body(
                "catch-alls",
                json!([{ "kind": "all_users" }]),
                json!([{ "kind": "all_agents" }]),
            ),
        ] {
            let (status, created) = call(
                app,
                "POST",
                &k.tenant("/tunnel-policy"),
                k.token(),
                Some(body),
            )
            .await;
            assert_eq!(status, 201, "create: {created}");
            ids.push(created["id"].as_str().expect("policy id").to_string());
        }
        (ids[0].clone(), ids[1].clone())
    }

    fn is_hex24(s: &str) -> bool {
        s.len() == 24 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// What is wrong with an answer's `subjects` or `targets` as the browser
    /// reads them, against `want`: an id must be the 24-hex string sent, a
    /// catch-all is the single key `kind`, and nothing is lost, added or
    /// reordered.
    fn wire_problems(what: &str, entries: &Value, want: &[Entry]) -> Vec<String> {
        let Some(got) = entries.as_array() else {
            return vec![format!("{what}: not an array: {entries}")];
        };
        let mut wrong = Vec::new();
        if got.len() != want.len() {
            wrong.push(format!(
                "{what}: {} entries, want {}: {entries}",
                got.len(),
                want.len()
            ));
        }
        for (i, (entry, (kind, id))) in got.iter().zip(want).enumerate() {
            let at = format!("{what}[{i}] ({kind})");
            if entry["kind"] != *kind {
                wrong.push(format!("{at}: the kind is {}", entry["kind"]));
            }
            let keys = entry.as_object().map_or(0, |o| o.len());
            match id {
                None if keys != 1 => wrong.push(format!(
                    "{at}: a catch-all is the single key `kind`: {entry}"
                )),
                None => {}
                Some(id) => match entry["id"].as_str() {
                    None => wrong.push(format!("{at}: the id is not a string: {entry}")),
                    Some(s) if !is_hex24(s) => {
                        wrong.push(format!("{at}: the id is not 24 lowercase hex: {s}"))
                    }
                    Some(s) if s != id => {
                        wrong.push(format!("{at}: the id {s} is not the one sent, {id}"))
                    }
                    Some(_) if keys != 2 => {
                        wrong.push(format!("{at}: `kind` and `id` only: {entry}"))
                    }
                    Some(_) => {}
                },
            }
        }
        wrong
    }

    /// Every problem with one policy answer: its subjects, its targets, and
    /// any `$oid` text anywhere in it.
    fn answer_problems(
        what: &str,
        answer: &Value,
        subjects: &[Entry],
        targets: &[Entry],
    ) -> Vec<String> {
        let mut wrong = wire_problems(&format!("{what}: subjects"), &answer["subjects"], subjects);
        wrong.extend(wire_problems(
            &format!("{what}: targets"),
            &answer["targets"],
            targets,
        ));
        if answer.to_string().contains("$oid") {
            wrong.push(format!("{what}: the answer carries `$oid`: {answer}"));
        }
        wrong
    }

    /// GET policy `pid` and PUT its `subjects` and `targets` back exactly as
    /// the answer carried them, as the web app's editor does when it saves.
    async fn echo_policy(app: &TestApp, k: &EveryKind, pid: &str) {
        let one = k.tenant(&format!("/tunnel-policy/{pid}"));
        let (status, got) = call(app, "GET", &one, k.token(), None).await;
        assert_eq!(status, 200, "GET {pid}: {got}");
        let echo =
            json!({ "subjects": got["subjects"].clone(), "targets": got["targets"].clone() });
        let (status, saved) = call(app, "PUT", &one, k.token(), Some(echo)).await;
        assert_eq!(status, 200, "the echo of {pid} is accepted: {saved}");
    }

    /// Policy `pid` as Mongo holds it, raw.
    async fn stored_policy(app: &TestApp, pid: &str) -> RawDocumentBuf {
        app.db
            .collection::<RawDocumentBuf>("tunnel_policies")
            .find_one(doc! { "_id": ObjectId::parse_str(pid).unwrap() })
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("policy {pid} is stored"))
    }

    async fn policy_count(app: &TestApp, tid: ObjectId) -> u64 {
        app.db
            .collection::<bson::Document>("tunnel_policies")
            .count_documents(doc! { "tenant_id": tid })
            .await
            .unwrap()
    }

    /// What differs between two stored rows' `subjects` and `targets`, byte
    /// for byte and `Bson` for `Bson`, and every id element of `after` that
    /// is not an ObjectId. `ids` is how many id elements `after` must hold,
    /// so the check cannot pass over an empty list.
    fn stored_problems(
        what: &str,
        before: &RawDocumentBuf,
        after: &RawDocumentBuf,
        ids: usize,
    ) -> Vec<String> {
        let mut wrong = Vec::new();
        let (b, a) = (before.to_document().unwrap(), after.to_document().unwrap());
        let mut seen = 0;
        for field in ["subjects", "targets"] {
            let (raw_b, raw_a) = (
                before.get_array(field).unwrap(),
                after.get_array(field).unwrap(),
            );
            if raw_b.as_bytes() != raw_a.as_bytes() {
                wrong.push(format!("{what}: {field}: the stored bytes changed"));
            }
            if b.get(field) != a.get(field) {
                wrong.push(format!(
                    "{what}: {field}: was {:?}, is {:?}",
                    b.get(field),
                    a.get(field)
                ));
            }
            for entry in a.get_array(field).unwrap() {
                let Some(id) = entry.as_document().and_then(|e| e.get("id")) else {
                    continue;
                };
                seen += 1;
                if id.element_type() != ElementType::ObjectId {
                    wrong.push(format!(
                        "{what}: {field}: an id is stored as {:?}: {entry}",
                        id.element_type()
                    ));
                }
            }
        }
        if seen != ids {
            wrong.push(format!("{what}: {seen} id elements stored, want {ids}"));
        }
        wrong
    }

    /// The typed policies the forward gate compiles for the org, keyed by
    /// id, each as a document without `updated_at`: the gate's only input
    /// (`list_active_for_tenant`, `crates/modules/network/src/tunnel.rs`).
    async fn gate_input(app: &TestApp, tid: ObjectId) -> BTreeMap<String, bson::Document> {
        let policies = app
            .state
            .network()
            .tunnel_policies
            .list_active_for_tenant(tid)
            .await
            .unwrap();
        policies
            .iter()
            .map(|p| {
                let mut d = bson::to_document(p).unwrap();
                d.remove("updated_at");
                (p.id.expect("a stored policy has an id").to_hex(), d)
            })
            .collect()
    }

    /// Create, list, get and update each answer a policy's ids as the 24-hex
    /// strings sent, and a catch-all as a bare `{"kind"}`.
    #[tokio::test]
    async fn every_tunnel_policy_answer_names_its_ids_as_hex_strings() {
        let app = TestApp::spawn().await;
        let k = every_kind(&app, "tpol-wire").await;
        let named = (k.id_subjects(), k.id_targets());
        let catch_alls: (Vec<Entry>, Vec<Entry>) =
            (vec![("all_users", None)], vec![("all_agents", None)]);
        let mut wrong = Vec::new();

        let mut ids = Vec::new();
        for (what, body, want) in [
            (
                "create",
                policy_body(
                    "names every kind",
                    entries(&named.0, hex_id),
                    entries(&named.1, hex_id),
                ),
                &named,
            ),
            (
                "create (catch-alls)",
                policy_body(
                    "catch-alls",
                    entries(&catch_alls.0, hex_id),
                    entries(&catch_alls.1, hex_id),
                ),
                &catch_alls,
            ),
        ] {
            let (status, created) = call(
                &app,
                "POST",
                &k.tenant("/tunnel-policy"),
                k.token(),
                Some(body),
            )
            .await;
            assert_eq!(status, 201, "{what}: {created}");
            wrong.extend(answer_problems(what, &created, &want.0, &want.1));
            ids.push(created["id"].as_str().expect("policy id").to_string());
        }

        let (status, list) = call(&app, "GET", &k.tenant("/tunnel-policy"), k.token(), None).await;
        assert_eq!(status, 200, "list: {list}");
        let items = list["items"].as_array().expect("items");
        assert_eq!(items.len(), 2, "both policies, on one page: {list}");
        for (id, what, want) in [
            (&ids[0], "list", &named),
            (&ids[1], "list (catch-alls)", &catch_alls),
        ] {
            let item = items
                .iter()
                .find(|p| p["id"] == id.as_str())
                .unwrap_or_else(|| panic!("{what}: {id} is listed: {list}"));
            wrong.extend(answer_problems(what, item, &want.0, &want.1));
        }

        for (id, what, want) in [
            (&ids[0], "", &named),
            (&ids[1], " (catch-alls)", &catch_alls),
        ] {
            let one = k.tenant(&format!("/tunnel-policy/{id}"));
            let (status, got) = call(&app, "GET", &one, k.token(), None).await;
            assert_eq!(status, 200, "get{what}: {got}");
            wrong.extend(answer_problems(
                &format!("get{what}"),
                &got,
                &want.0,
                &want.1,
            ));
            let rename = json!({ "name": format!("renamed{what}") });
            let (status, renamed) = call(&app, "PUT", &one, k.token(), Some(rename)).await;
            assert_eq!(status, 200, "update{what}: {renamed}");
            wrong.extend(answer_problems(
                &format!("update{what}"),
                &renamed,
                &want.0,
                &want.1,
            ));
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// What the editor saves is what the server answered. An echo of a
    /// policy's `subjects` and `targets` (objects before the fix, strings
    /// after it) stores the bytes that were stored, every id still an
    /// ObjectId element. A subject lost, reordered or re-typed on the way out
    /// would be revoked or broken by the next save.
    #[tokio::test]
    async fn an_echoed_tunnel_policy_stores_the_bytes_it_stored() {
        let app = TestApp::spawn().await;
        let k = every_kind(&app, "tpol-echo").await;
        let (named, catch_alls) = create_both(&app, &k).await;
        let mut wrong = Vec::new();
        for (pid, ids) in [(&named, 5), (&catch_alls, 0)] {
            let before = stored_policy(&app, pid).await;
            echo_policy(&app, &k, pid).await;
            let after = stored_policy(&app, pid).await;
            wrong.extend(stored_problems(pid, &before, &after, ids));
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A request names an id as the bare hex or as the `{"$oid": …}` map the
    /// answers carried before #3636, on create and on update, and both store
    /// the same ObjectId elements: a page loaded before the fix still saves
    /// what it shows.
    #[tokio::test]
    async fn a_tunnel_policy_request_takes_a_hex_id_and_an_extended_json_id_alike() {
        let app = TestApp::spawn().await;
        let k = every_kind(&app, "tpol-forms").await;
        let mut rows = Vec::new();
        for (form, id_form) in [
            ("hex", hex_id as fn(&str) -> Value),
            ("$oid", extended_json_id),
        ] {
            let body = policy_body(
                form,
                entries(&k.id_subjects(), id_form),
                entries(&k.id_targets(), id_form),
            );
            let (status, created) = call(
                &app,
                "POST",
                &k.tenant("/tunnel-policy"),
                k.token(),
                Some(body),
            )
            .await;
            assert_eq!(status, 201, "create, ids as {form}: {created}");
            let pid = created["id"].as_str().expect("policy id").to_string();
            rows.push((pid.clone(), stored_policy(&app, &pid).await));
        }
        let mut wrong = stored_problems("create, hex vs $oid", &rows[0].1, &rows[1].1, 5);

        let (pid, before) = &rows[0];
        let update = json!({
            "subjects": entries(&k.id_subjects(), extended_json_id),
            "targets": entries(&k.id_targets(), extended_json_id),
        });
        let one = k.tenant(&format!("/tunnel-policy/{pid}"));
        let (status, saved) = call(&app, "PUT", &one, k.token(), Some(update)).await;
        assert_eq!(status, 200, "update, ids as $oid: {saved}");
        let after = stored_policy(&app, pid).await;
        wrong.extend(stored_problems("update, ids as $oid", before, &after, 5));
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A functional control on the request side: an id that is not one, the
    /// text `"x"` or the number `42`, is refused on create and on update, and
    /// nothing is stored. The status is printed for the record.
    #[tokio::test]
    async fn a_tunnel_policy_request_with_a_malformed_id_is_refused_and_stores_nothing() {
        let app = TestApp::spawn().await;
        let k = every_kind(&app, "tpol-malformed").await;
        let (named, _) = create_both(&app, &k).await;
        let one = k.tenant(&format!("/tunnel-policy/{named}"));
        for bad in [json!("x"), json!(42)] {
            let count = policy_count(&app, k.tid()).await;
            let body = policy_body(
                "malformed",
                json!([{ "kind": "user_id", "id": bad }]),
                json!([{ "kind": "all_agents" }]),
            );
            let (status, answer) = call(
                &app,
                "POST",
                &k.tenant("/tunnel-policy"),
                k.token(),
                Some(body),
            )
            .await;
            eprintln!("#3636 a malformed id {bad}: create answered {status}");
            assert!(
                status == 400 || status == 422,
                "create with the id {bad} is refused: {status} {answer}"
            );
            assert_eq!(
                policy_count(&app, k.tid()).await,
                count,
                "create with the id {bad} stores nothing"
            );

            let before = stored_policy(&app, &named).await;
            let body = json!({ "targets": [{ "kind": "agent_id", "id": bad }] });
            let (status, answer) = call(&app, "PUT", &one, k.token(), Some(body)).await;
            eprintln!("#3636 a malformed id {bad}: update answered {status}");
            assert!(
                status == 400 || status == 422,
                "update with the id {bad} is refused: {status} {answer}"
            );
            assert_eq!(
                stored_policy(&app, &named).await.as_bytes(),
                before.as_bytes(),
                "update with the id {bad} changes nothing"
            );
        }
    }

    /// #3627's guard on an echoed row: after the editor's save, taking the
    /// device out of the org's policies still finds it by the ObjectId the
    /// row holds. A save that wrote the id back as a string would hide the
    /// device from `forget_agent`, and a revived device would keep the
    /// removed one's grants.
    #[tokio::test]
    async fn forget_agent_still_finds_the_device_in_an_echoed_tunnel_policy() {
        let app = TestApp::spawn().await;
        let k = every_kind(&app, "tpol-forget").await;
        let (named, catch_alls) = create_both(&app, &k).await;
        echo_policy(&app, &k, &named).await;
        echo_policy(&app, &k, &catch_alls).await;
        let device = Bson::ObjectId(ObjectId::parse_str(&k.device).unwrap());
        let changed = app
            .state
            .network()
            .tunnel_policies
            .forget_agent(k.tid(), ObjectId::parse_str(&k.device).unwrap())
            .await
            .unwrap();
        assert_eq!(changed, 1, "the one policy that names the device");
        let row = stored_policy(&app, &named).await.to_document().unwrap();
        for field in ["subjects", "targets"] {
            let naming = row
                .get_array(field)
                .unwrap()
                .iter()
                .filter(|e| e.as_document().and_then(|d| d.get("id")) == Some(&device))
                .count();
            assert_eq!(naming, 0, "{field} no longer name the device: {row}");
        }
        let kinds: Vec<&str> = row
            .get_array("subjects")
            .unwrap()
            .iter()
            .map(|e| e.as_document().unwrap().get_str("kind").unwrap())
            .collect();
        assert_eq!(
            kinds,
            ["user_id", "role_id", "tunnel_client_id"],
            "every other subject stays: {row}"
        );
        assert!(
            row.get_array("targets").unwrap().is_empty(),
            "the device was the policy's only target: {row}"
        );
        assert_eq!(
            stored_policy(&app, &catch_alls)
                .await
                .to_document()
                .unwrap()
                .get_array("subjects")
                .unwrap(),
            &[Bson::Document(doc! { "kind": "all_users" })],
            "a policy that never named the device is untouched"
        );
    }

    /// The forward gate's only input is the typed rows
    /// `list_active_for_tenant` reads. An echo leaves every field of them as
    /// it was, `updated_at` aside, so the gate decides as it did.
    #[tokio::test]
    async fn an_echoed_tunnel_policy_compiles_as_it_did() {
        let app = TestApp::spawn().await;
        let k = every_kind(&app, "tpol-gate").await;
        let (named, catch_alls) = create_both(&app, &k).await;
        let before = gate_input(&app, k.tid()).await;
        assert_eq!(before.len(), 2, "both policies compile: {before:?}");
        echo_policy(&app, &k, &named).await;
        echo_policy(&app, &k, &catch_alls).await;
        assert_eq!(
            gate_input(&app, k.tid()).await,
            before,
            "what the gate compiles"
        );
    }
}
