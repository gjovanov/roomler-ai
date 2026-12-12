// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! End-to-end tests that drive the `roomlerd` library crate against a
//! live `TestApp`. Unlike the REST-only `remote_control_tests`, these
//! exercise the agent's HTTP enrollment + WSS signaling loop in-process,
//! so a regression in either side (server rename, protocol drift, WS auth)
//! fails here too.

use crate::fixtures::test_app::TestApp;
use roomlerd::{config::AgentConfig, encode::EncoderPreference, enrollment, signaling};
use serde_json::{Value, json};
use std::time::Duration;
use tunnel_core::transport::webrtc_dc::Gather;

/// Spawn the agent signaling loop with test-friendly defaults for the
/// LocalAPI / consent handles `signaling::run` gained in the Unification
/// P1 (`connected` flag + overlay-view watch channel) and P2b
/// (`ConsentBroker`) work. Centralises the 6-arg call so the tests below
/// don't each have to fabricate those handles. `AutoGrant` consent + a
/// per-agent temp sentinel dir keep it side-effect-light.
pub(crate) fn spawn_agent_signaling(
    cfg: AgentConfig,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    spawn_agent_signaling_as(
        signaling::OrgCtx::primary(roomlerd::token_slot::TokenSlot::new(
            cfg.agent_token.clone(),
        )),
        cfg,
        stop_rx,
    )
}

/// Multi-org P1 — like [`spawn_agent_signaling`] but with an explicit
/// [`signaling::OrgCtx`], so a test can drive a SECONDARY enrollment's loop
/// exactly the way `run_cmd`'s org supervisors do.
pub(crate) fn spawn_agent_signaling_as(
    ctx: signaling::OrgCtx,
    cfg: AgentConfig,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let _ = run_agent_signaling_as(ctx, cfg, stop_rx).await;
    })
}

/// The loop itself, returning how it ended — what `run_cmd`'s org
/// supervisors see (#1750 asserts on it).
async fn run_agent_signaling_as(
    ctx: signaling::OrgCtx,
    cfg: AgentConfig,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    run_agent_signaling_on(ctx, cfg, None, stop_rx).await
}

/// FR-103 — like [`spawn_agent_signaling_as`], with the loop's config file
/// at `config_path`, as `run_cmd` has it: a renewal saves there, and the 401
/// recovery reads a re-enrolled token from it.
pub(crate) fn spawn_agent_signaling_on(
    ctx: signaling::OrgCtx,
    cfg: AgentConfig,
    config_path: std::path::PathBuf,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let _ = run_agent_signaling_on(ctx, cfg, Some(config_path), stop_rx).await;
    })
}

async fn run_agent_signaling_on(
    ctx: signaling::OrgCtx,
    cfg: AgentConfig,
    config_path: Option<std::path::PathBuf>,
    stop_rx: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let connected = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Value type (OverlayView) is inferred from `run`'s Sender param. Keep
    // `_view_rx` alive for the lifetime of `run` so its sends don't fail.
    let (view_tx, _view_rx) = tokio::sync::watch::channel(Default::default());
    let broker = roomlerd::consent::ConsentBroker::new(
        roomlerd::consent::Mode::AutoGrant,
        std::env::temp_dir().join(format!("roomler-test-consent-{}", cfg.agent_id)),
    )
    .expect("consent broker init");
    // Remote config: built before `cfg` is moved into the call below. The live
    // `exec_enabled` must be SEEDED from the config this agent was handed, and
    // the keys it started on recorded (FR-132 P1c), which is exactly what
    // `main.rs` does. See agent_exec_tests for the failure hardcoding `false`
    // produced.
    let remote_cfg = roomlerd::remote_config::RemoteConfigServices::new(
        config_path.unwrap_or_else(|| std::path::PathBuf::from("unused-in-tests.toml")),
        std::sync::Arc::new(tokio::sync::Mutex::new(())),
        cfg.exec_enabled,
        cfg.remote_config_enabled,
    )
    .running_on(&cfg);
    signaling::run(
        // #4611 — every session peer this loop builds gathers on loopback.
        ctx.with_rc_gather(Gather::LoopbackOnly),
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
        roomlerd::tunnel::client_mgr::TunnelClientHub::new_with(
            "test".into(),
            Gather::LoopbackOnly,
        ),
        remote_cfg,
        // FR-27 — the live remote-control session registry. Tests never
        // read it back, but the signalling loop registers into it, so a
        // fresh one per harness is the honest value (not a shared global
        // that would leak sessions between tests).
        roomlerd::rc_sessions::RcSessionRegistry::new(),
    )
    .await
}

/// Helper: issue an enrollment token via the admin REST route, then run the
/// agent's own `enrollment::enroll()` to get back an `AgentConfig` pointed
/// at the test server.
pub(crate) async fn enrol_via_agent_lib(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    machine_id: &str,
    machine_name: &str,
) -> AgentConfig {
    // Issue enrollment token (admin path).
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

    // Agent library exchanges it for a real agent config.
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

#[tokio::test]
async fn agent_library_enrolls_successfully() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("agentlib1").await;

    let cfg = enrol_via_agent_lib(&app, &seeded, "mach-agentlib-1", "Test laptop").await;
    assert!(!cfg.agent_token.is_empty());
    assert_eq!(cfg.tenant_id, seeded.tenant_id);
    assert_eq!(cfg.machine_id, "mach-agentlib-1");
    assert_eq!(cfg.machine_name, "Test laptop");

    // Sanity-check the REST layer sees us.
    let list: Value = app
        .auth_get(
            &format!("/api/tenant/{}/agent", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"].as_str().unwrap(), cfg.agent_id);
}

#[tokio::test]
async fn agent_library_connects_and_goes_online() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("agentlib2").await;

    let cfg = enrol_via_agent_lib(&app, &seeded, "mach-agentlib-2", "Online test").await;

    // Start the signaling loop. `run()` loops until shutdown; we just need it
    // to get through one successful connect + hello, then we stop it.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig_task = spawn_agent_signaling(cfg.clone(), stop_rx);

    // Poll the admin API until the agent's DB row flips to online.
    let agent_id = cfg.agent_id.clone();
    let mut online = false;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(100)).await;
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
        if row["is_online"].as_bool() == Some(true) {
            assert_eq!(row["status"].as_str(), Some("online"));
            online = true;
            break;
        }
    }
    assert!(online, "agent never transitioned to is_online=true");

    // Shut the agent down. Drop time is fast because the WS select arm
    // watches the shutdown signal.
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), sig_task).await;
}

/// Poll one tenant's agent row for `is_online`.
pub(crate) async fn agent_is_online(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    agent_id: &str,
) -> bool {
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
    row["is_online"].as_bool() == Some(true)
}

#[tokio::test]
async fn same_machine_enrolls_into_two_tenants_and_both_connect() {
    // Multi-org P1 end-to-end: ONE machine fingerprint enrolled into TWO
    // tenants of one server — the second enrollment APPENDS a secondary
    // org (the pre-multi-org behavior rebound the whole config, dropping
    // tenant 1) — then BOTH enrollments run their signaling loops from one
    // process (exactly `run_cmd`'s primary + org-supervisor pattern) and
    // hold their per-tenant agent rows online CONCURRENTLY.
    let app = TestApp::spawn().await;
    let t1 = app.seed_tenant("morg1").await;
    let t2 = app.seed_tenant("morg2").await;

    // First enrollment = fresh primary.
    let fresh1 = enrol_via_agent_lib(&app, &t1, "mach-morg-1", "Multi-org box").await;
    let (cfg, outcome) = enrollment::apply_enrollment(None, fresh1, None, false).unwrap();
    assert_eq!(outcome, enrollment::EnrollOutcome::FreshPrimary);

    // Second enrollment: same machine_id, DIFFERENT tenant → append.
    let fresh2 = enrol_via_agent_lib(&app, &t2, "mach-morg-1", "Multi-org box").await;
    let (cfg, outcome) =
        enrollment::apply_enrollment(Some(cfg), fresh2, Some("acme"), false).unwrap();
    assert_eq!(
        outcome,
        enrollment::EnrollOutcome::AppendedOrg {
            label: "acme".into()
        }
    );
    assert_eq!(cfg.tenant_id, t1.tenant_id, "primary identity untouched");
    assert_eq!(cfg.orgs.len(), 1);
    assert_eq!(cfg.orgs[0].tenant_id, t2.tenant_id);
    assert_eq!(cfg.machine_id, cfg.for_org(&cfg.orgs[0]).machine_id);

    // Drive both enrollments concurrently.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let prim_task = spawn_agent_signaling(cfg.clone(), stop_rx.clone());
    let org_cfg = cfg.for_org(&cfg.orgs[0]);
    let org_task = spawn_agent_signaling_as(
        signaling::OrgCtx::secondary(
            &cfg.orgs[0].label,
            roomlerd::token_slot::TokenSlot::new(org_cfg.agent_token.clone()),
        ),
        org_cfg.clone(),
        stop_rx,
    );
    assert_ne!(
        cfg.agent_id, org_cfg.agent_id,
        "distinct per-tenant agent ids"
    );

    let mut both_online = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if agent_is_online(&app, &t1, &cfg.agent_id).await
            && agent_is_online(&app, &t2, &org_cfg.agent_id).await
        {
            both_online = true;
            break;
        }
    }
    assert!(
        both_online,
        "both org enrollments must be online at the same time"
    );

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), prim_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), org_task).await;
}

/// FR-67 P7 — the field case end to end (2026-10-19): one machine in two
/// orgs, and an admin of the SECONDARY org clicks "Update all". Only the
/// machine's primary enrollment drives its self-updater, so the secondary's
/// loop ignores the push. Its hello now says so (`update_mode: primary_org`),
/// and the server skips it with that code, where it used to count a frame the
/// device ignored as an update delivered.
#[tokio::test]
async fn update_all_from_a_secondary_org_is_refused_not_counted_delivered() {
    let app = TestApp::spawn().await;
    let t1 = app.seed_tenant("p7prim").await;
    let t2 = app.seed_tenant("p7sec").await;
    let fresh1 = enrol_via_agent_lib(&app, &t1, "mach-p7-1", "Two-org box").await;
    let (cfg, _) = enrollment::apply_enrollment(None, fresh1, None, false).unwrap();
    let fresh2 = enrol_via_agent_lib(&app, &t2, "mach-p7-1", "Two-org box").await;
    let (cfg, _) = enrollment::apply_enrollment(Some(cfg), fresh2, Some("second"), false).unwrap();
    let org_cfg = cfg.for_org(&cfg.orgs[0]);

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let prim_task = spawn_agent_signaling(cfg.clone(), stop_rx.clone());
    let org_task = spawn_agent_signaling_as(
        signaling::OrgCtx::secondary(
            "second",
            roomlerd::token_slot::TokenSlot::new(org_cfg.agent_token.clone()),
        ),
        org_cfg.clone(),
        stop_rx,
    );

    // Online = the hello was processed, so the caps it carried are stored.
    let mut both_online = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if agent_is_online(&app, &t1, &cfg.agent_id).await
            && agent_is_online(&app, &t2, &org_cfg.agent_id).await
        {
            both_online = true;
            break;
        }
    }
    assert!(both_online, "both enrollments must come online");

    let update_mode = |tenant: &crate::fixtures::seed::SeededTenant, agent_id: &str| {
        let app = &app;
        let path = format!("/api/tenant/{}/agent/{agent_id}", tenant.tenant_id);
        let token = tenant.admin.access_token.clone();
        async move {
            let row: Value = app
                .auth_get(&path, &token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            row["capabilities"]["update_mode"].clone()
        }
    };
    assert_eq!(update_mode(&t2, &org_cfg.agent_id).await, "primary_org");
    // The primary says what ITS updater does: no updater runs in this test
    // process, so `off` — the word the daemon's own hello computes.
    assert_eq!(
        update_mode(&t1, &cfg.agent_id).await,
        roomlerd::updater::update_mode(true)
    );

    // The click, in the secondary org.
    let resp: Value = app
        .auth_post(
            &format!("/api/tenant/{}/agent/update", t2.tenant_id),
            &t2.admin.access_token,
        )
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resp["requested"], 1, "{resp}");
    assert_eq!(resp["delivered"], 0, "not counted as delivered: {resp}");
    assert_eq!(resp["refused"], 1, "{resp}");
    assert_eq!(resp["results"][0]["refused_code"], "primary_org", "{resp}");
    assert!(
        resp["results"][0]["refused"]
            .as_str()
            .is_some_and(|r| r.contains("roomlerd org set-primary")),
        "the reason names the way out: {resp}"
    );

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), prim_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), org_task).await;
}

/// #1750 — a SECONDARY org whose admin removed the device: the server
/// refuses the org's WS with `rc:goodbye AgentDeleted`, and its loop must END
/// (not retry) on the TYPED error `run_cmd`'s supervisors log at DEBUG — the
/// loop's own WARN already said it, once — carrying text that names every way
/// out with this org's label, since that text is what `roomler status` shows.
/// Before, it was a plain `anyhow!` naming only re-enrollment, and every
/// daemon start logged two ERRORs and a WARN per dead org.
#[tokio::test]
async fn a_refused_secondary_org_ends_on_a_typed_goodbye_naming_the_ways_out() {
    let app = TestApp::spawn().await;
    let t1 = app.seed_tenant("gbye1").await;
    let t2 = app.seed_tenant("gbye2").await;
    let fresh1 = enrol_via_agent_lib(&app, &t1, "mach-gbye-1", "Goodbye box").await;
    let (cfg, _) = enrollment::apply_enrollment(None, fresh1, None, false).unwrap();
    let fresh2 = enrol_via_agent_lib(&app, &t2, "mach-gbye-1", "Goodbye box").await;
    let (cfg, _) = enrollment::apply_enrollment(Some(cfg), fresh2, Some("demo"), false).unwrap();
    let org_cfg = cfg.for_org(&cfg.orgs[0]);

    // The second org's admin removes the device (the admin removal tombstones).
    let resp = app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", t2.tenant_id, org_cfg.agent_id),
            &t2.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let ended = tokio::time::timeout(
        Duration::from_secs(30),
        run_agent_signaling_as(
            signaling::OrgCtx::secondary(
                "demo",
                roomlerd::token_slot::TokenSlot::new(org_cfg.agent_token.clone()),
            ),
            org_cfg,
            stop_rx,
        ),
    )
    .await
    .expect("a refused org's loop must end, not keep reconnecting");
    let err = ended.expect_err("a refused org's loop ends in an error");
    assert!(
        signaling::is_secondary_goodbye(&err),
        "typed, so the supervisor logs it once: {err:#}"
    );
    let text = format!("{err:#}");
    for want in [
        "server goodbye (AgentDeleted)",
        "roomlerd re-enroll --org demo --token",
        "roomlerd org disable demo",
        "roomlerd org rm demo",
    ] {
        assert!(text.contains(want), "{want:?} missing from: {text}");
    }
}

/// #2512 — a 401 on the control socket's upgrade (here the row is gone, as
/// FR-51's reaper leaves it) marks the enrollment's token refused on the ONE
/// slot the DERP dialer and the log uploader read. Before, those two reached
/// their own verdicts and kept dialling and posting every 5–10 s, forever.
#[tokio::test]
async fn a_refused_upgrade_marks_the_token_refused_for_every_loop() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("i2512").await;
    let cfg = enrol_via_agent_lib(&app, &t, "mach-2512", "Gone box").await;
    // The reaper's hard delete: no row at all, so the upgrade answers 401
    // (a tombstone would upgrade and say goodbye instead).
    let aid = bson::oid::ObjectId::parse_str(&cfg.agent_id).unwrap();
    let res = app
        .db
        .collection::<bson::Document>("agents")
        .delete_one(bson::doc! { "_id": aid })
        .await
        .unwrap();
    assert_eq!(res.deleted_count, 1);

    let slot = roomlerd::token_slot::TokenSlot::new(cfg.agent_token.clone());
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = spawn_agent_signaling_as(
        signaling::OrgCtx::primary(slot.clone()),
        cfg.clone(),
        stop_rx,
    );
    let mut refused = false;
    for _ in 0..100 {
        if slot.is_refused() {
            refused = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(refused, "a 401 on the upgrade marks the slot refused");
    assert_eq!(slot.get(), cfg.agent_token, "the token itself is kept");

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn agent_library_rejects_bogus_enrollment_token() {
    let app = TestApp::spawn().await;
    let err = enrollment::enroll(enrollment::EnrollInputs {
        server_url: &app.base_url,
        enrollment_token: "not-a-jwt",
        machine_id: "mach-bogus",
        machine_name: "bogus",
        install: None,
        program: enrollment::EnrollingProgram::new(
            enrollment::EnrollingProgramName::Roomlerd,
            env!("CARGO_PKG_VERSION"),
        ),
    })
    .await
    .expect_err("bogus token must fail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("401") || msg.contains("rejected"),
        "expected 401/rejected, got: {msg}"
    );
}

#[tokio::test]
async fn agent_answers_sdp_offer_with_real_webrtc_peer() {
    // Exercises the full rc:* handshake end-to-end with a real webrtc-rs
    // peer on each side:
    //   - agent sends rc:agent.hello
    //   - "browser" (a second webrtc-rs PC) is opened in this test,
    //     creates an offer with a data channel
    //   - controller sends rc:session.request
    //   - server routes rc:request to the agent
    //   - agent auto-grants consent
    //   - controller receives rc:ready and sends the real offer
    //   - agent creates its PC, replies with rc:sdp.answer carrying a
    //     valid answer SDP
    //   - both sides trickle ICE through the signalling relay
    //
    // Asserts the answer is a well-formed SDP (agent's PC accepted the
    // offer and produced an answer the browser side would apply).
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::{connect_async, tungstenite::Message};
    use tunnel_core::transport::webrtc_dc::confine_to_loopback;
    use webrtc::api::APIBuilder;
    use webrtc::api::media_engine::MediaEngine;
    use webrtc::api::setting_engine::SettingEngine;
    use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
    use webrtc::peer_connection::configuration::RTCConfiguration;
    use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("agentlib3").await;
    let cfg = enrol_via_agent_lib(&app, &seeded, "mach-agentlib-3", "Real peer").await;

    // Spin up the agent library.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig_task = spawn_agent_signaling(cfg.clone(), stop_rx);

    // Wait for the agent to go online.
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(100)).await;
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
        if row["is_online"].as_bool() == Some(true) {
            break;
        }
    }

    // Build a browser-side PC and a data channel (so the offer has media).
    let mut me = MediaEngine::default();
    me.register_default_codecs().unwrap();
    // #4500, #4611 — host candidates on loopback only, and no mDNS socket.
    let mut setting = SettingEngine::default();
    confine_to_loopback(&mut setting);
    let api = APIBuilder::new()
        .with_media_engine(me)
        .with_setting_engine(setting)
        .build();
    let browser_pc = api
        .new_peer_connection(RTCConfiguration::default())
        .await
        .unwrap();
    let _dc = browser_pc
        .create_data_channel("control", Some(RTCDataChannelInit::default()))
        .await
        .unwrap();
    let browser_offer = browser_pc.create_offer(None).await.unwrap();
    browser_pc
        .set_local_description(browser_offer.clone())
        .await
        .unwrap();

    // Controller WS.
    let ctrl_url = format!(
        "ws://{}/ws?token={}",
        app.addr,
        urlencode(&seeded.admin.access_token)
    );
    let (mut ctrl_ws, _) = connect_async(&ctrl_url).await.expect("controller ws");
    let _ = tokio::time::timeout(Duration::from_secs(2), ctrl_ws.next()).await;

    // Kick off the session.
    ctrl_ws
        .send(Message::Text(
            json!({
                "t": "rc:session.request",
                "agent_id": cfg.agent_id,
                "permissions": "VIEW | INPUT",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let mut saw_created = false;
    let mut saw_ready = false;
    let mut saw_answer = false;
    let mut saw_agent_ice = false;
    let mut answer_sdp: Option<String> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut session_id: Option<String> = None;

    while tokio::time::Instant::now() < deadline && !saw_answer {
        let msg = match tokio::time::timeout(Duration::from_millis(500), ctrl_ws.next()).await {
            Ok(Some(Ok(m))) => m,
            _ => continue,
        };
        let text = match msg {
            Message::Text(t) => t.to_string(),
            _ => continue,
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match v.get("t").and_then(|x| x.as_str()).unwrap_or("") {
            "rc:session.created" => {
                saw_created = true;
                session_id = extract_oid(&v["session_id"]);
            }
            "rc:ready" => {
                saw_ready = true;
                let sid = session_id.clone().expect("session_id from earlier");
                ctrl_ws
                    .send(Message::Text(
                        json!({
                            "t": "rc:sdp.offer",
                            "session_id": sid,
                            "sdp": browser_offer.sdp,
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
            }
            "rc:sdp.answer" => {
                saw_answer = true;
                answer_sdp = v["sdp"].as_str().map(|s| s.to_owned());
            }
            "rc:ice" => {
                // At least one ICE candidate trickled back from the agent's
                // gather phase means the PC is actually running.
                saw_agent_ice = true;
            }
            _ => {}
        }
    }

    assert!(saw_created, "rc:session.created missing");
    assert!(saw_ready, "rc:ready missing");
    assert!(
        saw_answer,
        "rc:sdp.answer missing — agent PC failed to build one"
    );

    // Apply the answer on the browser side — proves it's a valid SDP.
    let sdp = answer_sdp.expect("answer SDP");
    assert!(
        sdp.contains("v=0"),
        "answer SDP looks malformed: {sdp:.200}"
    );
    let answer = RTCSessionDescription::answer(sdp).expect("parse answer");
    browser_pc
        .set_remote_description(answer)
        .await
        .expect("browser accepts agent's answer");

    // ICE trickle is best-effort in this environment (localhost only, tight
    // ports); we log whether we saw any but don't fail on it.
    if !saw_agent_ice {
        eprintln!("note: no rc:ice from agent within window — acceptable for CI");
    }

    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), sig_task).await;
    let _ = browser_pc.close().await;
}

fn urlencode(s: &str) -> String {
    s.replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D")
}

/// Extract a hex ObjectId. The wire format is raw hex on both REST and WS
/// paths — see `signaling::tests::object_ids_serialise_as_raw_hex_on_wire`.
/// If a regression ever reverts to bson-extended JSON we want this helper
/// to fail loudly, not paper over it.
fn extract_oid(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

// ────────────────────────────────────────────────────────────────────────────
// Multi-org — cross-org device enrollment from the UI (`rc:agent.join_org`)
// + the single-use enrollment-token ledger
// ────────────────────────────────────────────────────────────────────────────

/// Create a SECOND org owned by the same user, so one caller legitimately
/// holds MANAGE_AGENTS in both — the only shape the join endpoint accepts,
/// and the real-world one (a person who administers two orgs).
async fn second_org_for(app: &TestApp, admin_token: &str, slug: &str) -> String {
    let resp = app
        .auth_post("/api/tenant", admin_token)
        .json(&json!({ "name": format!("{slug} Corp"), "slug": slug }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "create second tenant");
    let t: Value = resp.json().await.unwrap();
    t["id"].as_str().unwrap().to_string()
}

/// Enrollment tokens were single-use BY DESIGN and never enforced — a token
/// stayed replayable for its whole TTL, which the 2026-08-05 field test hit
/// by accident (a token rejected by the device cap was accepted on retry).
#[tokio::test]
async fn an_enrollment_token_cannot_be_used_twice() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("jtionce").await;

    let et: Value = app
        .auth_post(
            &format!("/api/tenant/{}/agent/enroll-token", t.tenant_id),
            &t.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = et["enrollment_token"].as_str().unwrap().to_string();

    let enroll = |machine: &'static str| {
        let app = &app;
        let token = token.clone();
        async move {
            app.client
                .post(app.url("/api/agent/enroll"))
                .json(&json!({
                    "enrollment_token": token,
                    "machine_id": machine,
                    "machine_name": "Replay box",
                    "os": "linux",
                    "agent_version": "0.3.0",
                }))
                .send()
                .await
                .unwrap()
        }
    };

    assert_eq!(enroll("mach-jti-1").await.status().as_u16(), 200);
    // Same token, DIFFERENT machine: the replay that used to mint a second
    // device (and a second agent JWT) off one authorization.
    let replay = enroll("mach-jti-2").await;
    assert_eq!(replay.status().as_u16(), 401, "replay must be refused");

    // …and a fresh token still works, so the ledger only spends what it must.
    let et2: Value = app
        .auth_post(
            &format!("/api/tenant/{}/agent/enroll-token", t.tenant_id),
            &t.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = app
        .client
        .post(app.url("/api/agent/enroll"))
        .json(&json!({
            "enrollment_token": et2["enrollment_token"].as_str().unwrap(),
            "machine_id": "mach-jti-2",
            "machine_name": "Replay box",
            "os": "linux",
            "agent_version": "0.3.0",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
}

/// The authorization contract: MANAGE_AGENTS in BOTH orgs. Target-only would
/// let anyone pull a stranger's device into their org; source-only would let
/// a device's admin push it into an org that never asked for it.
#[tokio::test]
async fn join_org_requires_manage_agents_in_both_organizations() {
    let app = TestApp::spawn().await;
    let src = app.seed_tenant("joinsrc").await;
    // A completely separate org the src admin has nothing to do with.
    let stranger = app.seed_tenant("joinstranger").await;

    let fresh = enrol_via_agent_lib(&app, &src, "mach-join-authz", "Join box").await;
    let agent_id = fresh.agent_id.clone();

    // Source admin, target they don't administer ⇒ refused.
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/{agent_id}/join-org", src.tenant_id),
            &src.admin.access_token,
        )
        .json(&json!({ "target_tenant_id": stranger.tenant_id }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        403,
        "no MANAGE_AGENTS in the target org"
    );

    // A plain member of the SOURCE org can't push their org's devices
    // anywhere either.
    let target = second_org_for(&app, &src.admin.access_token, "joindst-a").await;
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/{agent_id}/join-org", src.tenant_id),
            &src.member.access_token,
        )
        .json(&json!({ "target_tenant_id": target }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 403, "member lacks MANAGE_AGENTS");

    // Same org as target is a no-op, not a half-applied join.
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/{agent_id}/join-org", src.tenant_id),
            &src.admin.access_token,
        )
        .json(&json!({ "target_tenant_id": src.tenant_id }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400);
}

/// Two gates that exist so a click can't fail silently: an agent that
/// predates the feature (its decoder drops the unknown variant), and an
/// offline one (nothing to push down). Neither may mint a token.
#[tokio::test]
async fn join_org_refuses_incapable_or_offline_devices() {
    let app = TestApp::spawn().await;
    let src = app.seed_tenant("joincap").await;
    let target = second_org_for(&app, &src.admin.access_token, "joincap-dst").await;

    // Enrolled but never connected ⇒ no caps at all, and offline.
    let fresh = enrol_via_agent_lib(&app, &src, "mach-join-caps", "Old box").await;
    let resp = app
        .auth_post(
            &format!(
                "/api/tenant/{}/agent/{}/join-org",
                src.tenant_id, fresh.agent_id
            ),
            &src.admin.access_token,
        )
        .json(&json!({ "target_tenant_id": target }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400);
    let body: Value = resp.json().await.unwrap();
    let msg = body["message"].as_str().unwrap_or_default().to_string();
    assert!(
        msg.contains("predates remote org-join"),
        "capability gate should explain itself: {msg}"
    );

    // The picker endpoint tells the UI the same thing up front, so the
    // action can be greyed out instead of failing on click.
    let targets: Value = app
        .auth_get(
            &format!(
                "/api/tenant/{}/agent/{}/join-targets",
                src.tenant_id, fresh.agent_id
            ),
            &src.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(targets["supported"], false);
    assert_eq!(targets["online"], false);
    // It still lists the org the caller manages — the dialog explains why
    // it's unavailable rather than showing an empty list.
    let items = targets["items"].as_array().unwrap();
    assert!(
        items.iter().any(|i| i["tenant_id"] == target),
        "the manageable org should be listed: {items:?}"
    );
}

/// The whole point, end to end: a LIVE agent in org A is pushed into org B
/// from the API, enrolls itself, appends an `[[orgs]]` entry, and the new
/// org's supervised loop brings the device online there — no restart, no
/// shell on the device (the exact thing that blocked WINHOST-A in the field).
#[tokio::test]
async fn join_org_pushes_a_live_device_into_a_second_organization() {
    let app = TestApp::spawn().await;
    let src = app.seed_tenant("joinlive").await;
    let target = second_org_for(&app, &src.admin.access_token, "joinlive-dst").await;

    // A real enrollment + a real signaling loop, so the agent is ONLINE and
    // its hello advertises `multi_org: ["join"]`.
    let cfg = enrol_via_agent_lib(&app, &src, "mach-join-live", "Live box").await;
    let agent_id = cfg.agent_id.clone();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let primary = spawn_agent_signaling(cfg.clone(), stop_rx.clone());

    // Install the join runtime the way `run_cmd` does: a temp config file,
    // a fresh write lock, and a spawner that supervises the appended org
    // exactly like a boot-time one.
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    roomlerd::config::save(&cfg_path, &cfg).unwrap();
    let spawn_rx = stop_rx.clone();
    let spawn_path = cfg_path.clone();
    roomlerd::org_join::install(roomlerd::org_join::JoinRuntime {
        config_path: cfg_path.clone(),
        write_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
        gate: roomlerd::one_row::write::Gate::off(),
        spawn_org: Box::new(move |org| {
            let base = roomlerd::config::load(&spawn_path).expect("reload");
            spawn_agent_signaling_as(
                signaling::OrgCtx::secondary(
                    &org.label,
                    roomlerd::token_slot::TokenSlot::new(org.agent_token.clone()),
                ),
                base.for_org(&org),
                spawn_rx.clone(),
            );
        }),
    });

    // Wait for the device to be online in the source org — the push needs a
    // live socket by design.
    let mut online = false;
    for _ in 0..100 {
        if agent_is_online(&app, &src, &agent_id).await {
            online = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(online, "agent never came online in the source org");

    // The click.
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/{agent_id}/join-org", src.tenant_id),
            &src.admin.access_token,
        )
        .json(&json!({ "target_tenant_id": target, "label": "second" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "join push accepted");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["delivered"], true, "pushed down the live socket");
    assert_eq!(body["label"], "second");

    // The agent enrolls itself into the target org and its new supervisor
    // connects — so the device appears, and comes ONLINE, over there.
    let mut appeared = false;
    for _ in 0..150 {
        let list: Value = app
            .auth_get(
                &format!("/api/tenant/{target}/agent"),
                &src.admin.access_token,
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(items) = list["items"].as_array()
            && items.iter().any(|a| a["is_online"].as_bool() == Some(true))
        {
            appeared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        appeared,
        "the device should enroll into the target org and come online there"
    );

    // The config on disk grew a labelled secondary alongside an untouched
    // primary.
    let saved = roomlerd::config::load(&cfg_path).unwrap();
    assert_eq!(saved.tenant_id, src.tenant_id, "primary identity untouched");
    assert_eq!(saved.agent_id, cfg.agent_id, "primary agent id untouched");
    assert_eq!(saved.orgs.len(), 1);
    assert_eq!(saved.orgs[0].label, "second");
    assert_eq!(saved.orgs[0].tenant_id, target);
    assert!(saved.orgs[0].enabled);
    // The per-org WG mint is `cfg`-gated on an overlay surface and these
    // tests build the agent with default features, so assert the invariant
    // that holds either way — a secondary never carries the primary's key.
    // (The mint itself is pinned by the agent's overlay-feature unit test.)
    assert!(
        saved.orgs[0].overlay_wg_secret_key.is_none()
            || saved.orgs[0].overlay_wg_secret_key != saved.overlay_wg_secret_key,
        "a secondary must never borrow the primary's WG key"
    );

    let _ = stop_tx.send(true);
    let _ = primary.await;
}

/// End-to-end: a device that has NOT opted in refuses a pushed config and
/// SAYS SO, and the listing resolves that into `refused`.
///
/// This is the loop the whole remote-config feature turns on, exercised
/// through every real layer: the agent advertises `config-report`, the server
/// gates the push on `config` and sends it on connect, the agent takes gate
/// 4's refusal branch, reports over its own control WS, the server persists
/// the claim on the device row, and the view resolves desired-vs-reported
/// revision into one answer.
///
/// The refusal path is the one worth driving end-to-end rather than the happy
/// path: it needs no writable config file, and it is the state an operator
/// will actually meet, because `remote_config_enabled` is default-OFF on every
/// device that exists. Before the report existed, this looked identical to a
/// device that had never received the frame — and the two have completely
/// different fixes.
#[tokio::test]
async fn a_device_that_has_not_opted_in_reports_its_refusal() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcfgreport").await;
    let cfg = enrol_via_agent_lib(&app, &seeded, "mach-rcfgreport", "Opt-out box").await;
    assert!(
        !cfg.remote_config_enabled,
        "the opt-in must be default OFF — the rest of this test assumes the \
         device refuses"
    );

    // Requested BEFORE the agent connects: delivery is reconcile-on-connect,
    // so this also covers the offline-device case by construction.
    let resp = app
        .auth_put(
            &format!(
                "/api/tenant/{}/agent/{}/desired-config",
                seeded.tenant_id, cfg.agent_id
            ),
            &seeded.admin.access_token,
        )
        .json(&json!({ "exec_enabled": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "desired-config PUT");

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig_task = spawn_agent_signaling(cfg.clone(), stop_rx);

    let mut row = Value::Null;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        row = app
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
        if row["remote_config"]["report"].is_object() {
            break;
        }
    }
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), sig_task).await;

    let rc = &row["remote_config"];
    assert!(
        rc["report"].is_object(),
        "the device never reported on the push. If `state` is \
         `push_unsupported` or `reports_unsupported`, the capability list is \
         the thing that broke — the agent must advertise BOTH `config` and \
         `config-report`. Row: {row}"
    );
    assert_eq!(
        rc["report"]["outcome"].as_str(),
        Some("not_opted_in"),
        "gate 4 refused, and the device must name WHICH refusal — \
         \"it didn't work\" is not actionable: {rc}"
    );
    assert_eq!(
        rc["state"].as_str(),
        Some("refused"),
        "a named refusal must resolve to `refused`, never to `pending`: {rc}"
    );
    assert_eq!(
        rc["report"]["revision"].as_u64(),
        rc["desired"]["revision"].as_u64(),
        "the report must be about the revision that was pushed: {rc}"
    );
    // The intent is recorded and the device is still closed — which is the
    // whole shape of the design: the server may ASK, and gate 4 is the
    // device's to keep. `not_opted_in` is itself the proof nothing was
    // written; that branch returns before `apply` is ever called.
    assert_eq!(rc["desired"]["exec_enabled"].as_bool(), Some(true));
}

async fn put_json(app: &TestApp, path: &str, token: &str, body: Value) -> (u16, Value) {
    let resp = app.auth_put(path, token).json(&body).send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

async fn agent_row(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    aid: &str,
) -> Value {
    app.auth_get(
        &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, aid),
        &seeded.admin.access_token,
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap()
}

/// The owner makes the seeded member a device admin with the seeded `admin`
/// role: `MANAGE_AGENTS` and neither grant bit, which the exec refusal at the
/// end proves, so a 200 the member gets afterwards is `MANAGE_AGENTS` alone
/// and not a caller who holds everything. `desired` is the device's
/// desired-config route.
async fn make_member_a_device_admin(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    desired: &str,
) {
    let roles: Value = app
        .auth_get(
            &format!("/api/tenant/{}/role", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let admin_role = roles
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "admin")
        .expect("the seeded admin role")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let resp = app
        .auth_post(
            &format!(
                "/api/tenant/{}/role/{admin_role}/assign/{}",
                seeded.tenant_id, seeded.member.id
            ),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "the owner may assign a role");

    // Control: the role really lacks the grant bits.
    let (s, _) = put_json(
        app,
        desired,
        &seeded.member.access_token,
        json!({ "exec_enabled": true }),
    )
    .await;
    assert_eq!(
        s, 403,
        "a device admin without EXEC_DEVICE cannot open exec"
    );
}

/// FR-130 P1b — the colour-description switch, pushed end to end: the happy
/// path the refusal test above stops short of, on the terms the switch is
/// pushable under.
///
/// A device ADMIN (the seeded `admin` role: `MANAGE_AGENTS` and neither grant
/// bit, which the exec refusal below proves) pushes `off`. The server keeps
/// one spelling of it; a device that opted in writes `color_description =
/// false` to its config file and reports it as waiting for a restart, which
/// the listing resolves into `needs_restart`. A plain member cannot push it,
/// and a word no device could read is refused at the door with nothing
/// recorded.
#[tokio::test]
async fn a_device_admin_pushes_the_colour_description_off_and_the_device_awaits_a_restart() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcfgcolour").await;
    let mut cfg = enrol_via_agent_lib(&app, &seeded, "mach-rcfgcolour", "Colour box").await;
    assert_eq!(cfg.color_description, None, "a fresh device: the default");
    // The device's own opt-in, set where only someone at the machine can set
    // it: in its config file.
    cfg.remote_config_enabled = true;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    roomlerd::config::save(&path, &cfg).unwrap();
    let desired = format!(
        "/api/tenant/{}/agent/{}/desired-config",
        seeded.tenant_id, cfg.agent_id
    );
    let member = seeded.member.access_token.clone();

    // A plain member is not a device admin.
    let (s, _) = put_json(
        &app,
        &desired,
        &member,
        json!({ "color_description": "off" }),
    )
    .await;
    assert_eq!(s, 403, "MANAGE_AGENTS is still required");

    make_member_a_device_admin(&app, &seeded, &desired).await;

    // A word no device could read: refused, and nothing recorded.
    let (s, body) = put_json(
        &app,
        &desired,
        &member,
        json!({ "color_description": "maybe" }),
    )
    .await;
    assert_eq!(s, 400, "{body}");
    assert!(
        body.to_string().contains("color_description"),
        "the refusal names the key: {body}"
    );
    let row = agent_row(&app, &seeded, &cfg.agent_id).await;
    assert!(
        row["remote_config"].is_null(),
        "nothing requested yet: {row}"
    );

    // The push, in a word `roomler config set` takes; kept in one spelling.
    let (s, body) = put_json(
        &app,
        &desired,
        &member,
        json!({ "color_description": " OFF " }),
    )
    .await;
    assert_eq!(s, 200, "MANAGE_AGENTS alone may push it: {body}");
    assert_eq!(body["desired"]["color_description"], json!("off"), "{body}");
    let revision = body["revision"].as_u64().expect("a revision");

    // The device connects and reconciles (delivery is on connect).
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig_task = spawn_agent_signaling_on(
        signaling::OrgCtx::primary(roomlerd::token_slot::TokenSlot::new(
            cfg.agent_token.clone(),
        )),
        cfg.clone(),
        path.clone(),
        stop_rx,
    );
    let mut row = Value::Null;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        row = agent_row(&app, &seeded, &cfg.agent_id).await;
        if row["remote_config"]["report"]["revision"].as_u64() == Some(revision) {
            break;
        }
    }
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), sig_task).await;

    let rc = &row["remote_config"];
    assert_eq!(
        rc["report"]["revision"].as_u64(),
        Some(revision),
        "the device never reported on this revision: {row}"
    );
    assert_eq!(rc["report"]["outcome"].as_str(), Some("applied"), "{rc}");
    assert_eq!(
        rc["report"]["needs_restart"],
        json!(["color_description"]),
        "read once per process: written now, in force at the next start: {rc}"
    );
    assert!(
        rc["report"]["live"].as_array().is_none_or(|l| l.is_empty()),
        "nothing about it is live: {rc}"
    );
    assert_eq!(rc["state"].as_str(), Some("needs_restart"), "{rc}");
    assert_eq!(
        roomlerd::config::load(&path).unwrap().color_description,
        Some(false),
        "the device wrote the switch off in its own config file"
    );
}

/// FR-132 P1 (AC2, the integration half) — FR-118's kill switch, pushed end
/// to end. A device admin with `MANAGE_AGENTS` alone pushes `zero_copy_deny`;
/// the server passes the text on unread, as it does the two other denylists; a
/// device that opted in writes it to its config file and reports it as
/// waiting for a restart, which the listing resolves into `needs_restart`.
/// After that restart the gate refuses the cell (`input_reason=denied`),
/// which the agent's own tests chain through the config fallbacks
/// (`remote_config::tests`) and the field read shows. A plain member cannot
/// push it, and `zero_copy` itself is not a key the route knows.
#[tokio::test]
async fn a_device_admin_pushes_the_gpu_input_denylist_and_the_device_awaits_a_restart() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcfgzcdeny").await;
    let mut cfg = enrol_via_agent_lib(&app, &seeded, "mach-rcfgzcdeny", "GPU box").await;
    assert_eq!(cfg.zero_copy_deny, None, "a fresh device denies nothing");
    // The device's own opt-in, set where only someone at the machine can set
    // it: in its config file.
    cfg.remote_config_enabled = true;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    roomlerd::config::save(&path, &cfg).unwrap();
    let desired = format!(
        "/api/tenant/{}/agent/{}/desired-config",
        seeded.tenant_id, cfg.agent_id
    );
    let member = seeded.member.access_token.clone();
    let push = json!({ "zero_copy_deny": "hevc_qsv:gpu,av1_nvenc:gpu" });

    // A plain member is not a device admin.
    let (s, _) = put_json(&app, &desired, &member, push.clone()).await;
    assert_eq!(s, 403, "MANAGE_AGENTS is still required");

    make_member_a_device_admin(&app, &seeded, &desired).await;

    // The push, with the switch's own name beside it: `zero_copy` is no key
    // the route knows (FR-132 decision 1), so it is not stored.
    let mut body = push.clone();
    body["zero_copy"] = json!("on");
    let (s, body) = put_json(&app, &desired, &member, body).await;
    assert_eq!(s, 200, "MANAGE_AGENTS alone may push the denylist: {body}");
    assert_eq!(
        body["desired"]["zero_copy_deny"],
        json!("hevc_qsv:gpu,av1_nvenc:gpu"),
        "passed on as given: {body}"
    );
    assert!(
        body["desired"].get("zero_copy").is_none(),
        "the GPU path's ON switch is never pushable: {body}"
    );
    let revision = body["revision"].as_u64().expect("a revision");

    // The device connects and reconciles (delivery is on connect).
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig_task = spawn_agent_signaling_on(
        signaling::OrgCtx::primary(roomlerd::token_slot::TokenSlot::new(
            cfg.agent_token.clone(),
        )),
        cfg.clone(),
        path.clone(),
        stop_rx,
    );
    let mut row = Value::Null;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        row = agent_row(&app, &seeded, &cfg.agent_id).await;
        if row["remote_config"]["report"]["revision"].as_u64() == Some(revision) {
            break;
        }
    }
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), sig_task).await;

    let rc = &row["remote_config"];
    assert_eq!(
        rc["report"]["revision"].as_u64(),
        Some(revision),
        "the device never reported on this revision: {row}"
    );
    assert_eq!(rc["report"]["outcome"].as_str(), Some("applied"), "{rc}");
    assert_eq!(
        rc["report"]["needs_restart"],
        json!(["zero_copy_deny"]),
        "read once per process: written now, in force at the next start: {rc}"
    );
    assert_eq!(rc["state"].as_str(), Some("needs_restart"), "{rc}");
    let written = roomlerd::config::load(&path).unwrap();
    assert_eq!(
        written.zero_copy_deny.as_deref(),
        Some("hevc_qsv:gpu,av1_nvenc:gpu"),
        "the device wrote the denylist in its own config file"
    );
    assert_eq!(
        written.zero_copy, cfg.zero_copy,
        "and nothing pushed touched the switch itself"
    );
}

/// A device that is ALREADY connected, for FR-132 P1b's tests: everything a
/// save has to reach, with nothing sent to it yet. `opted_in` is the device's
/// own gate 4, set where only someone at the machine can set it.
struct ConnectedDevice {
    cfg: AgentConfig,
    path: std::path::PathBuf,
    desired: String,
    stop_tx: tokio::sync::watch::Sender<bool>,
    sig_task: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl ConnectedDevice {
    async fn on(
        app: &TestApp,
        seeded: &crate::fixtures::seed::SeededTenant,
        name: &str,
        opted_in: bool,
    ) -> Self {
        let mut cfg = enrol_via_agent_lib(app, seeded, &format!("mach-{name}"), name).await;
        cfg.remote_config_enabled = opted_in;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        roomlerd::config::save(&path, &cfg).unwrap();
        let desired = format!(
            "/api/tenant/{}/agent/{}/desired-config",
            seeded.tenant_id, cfg.agent_id
        );
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let sig_task = spawn_agent_signaling_on(
            signaling::OrgCtx::primary(roomlerd::token_slot::TokenSlot::new(
                cfg.agent_token.clone(),
            )),
            cfg.clone(),
            path.clone(),
            stop_rx,
        );
        let aid = bson::oid::ObjectId::parse_str(&cfg.agent_id).unwrap();
        for _ in 0..100 {
            if app.state.fleet().rc_hub.is_agent_online(aid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            app.state.fleet().rc_hub.is_agent_online(aid),
            "the device never connected"
        );
        Self {
            cfg,
            path,
            desired,
            stop_tx,
            sig_task,
            _dir: dir,
        }
    }

    /// Save through `app` and return the row once the device has answered
    /// about this revision. The agent stays connected throughout, so an
    /// answer here can only have come over the standing socket.
    async fn save(
        &self,
        app: &TestApp,
        seeded: &crate::fixtures::seed::SeededTenant,
        body: Value,
    ) -> Value {
        let (s, resp) = put_json(app, &self.desired, &seeded.admin.access_token, body).await;
        assert_eq!(s, 200, "{resp}");
        let revision = resp["revision"].as_u64().expect("a revision");
        let mut row = Value::Null;
        for _ in 0..50 {
            row = agent_row(app, seeded, &self.cfg.agent_id).await;
            if row["remote_config"]["report"]["revision"].as_u64() == Some(revision) {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "revision {revision} never reached the connected device: a save reaches it only at \
             its next reconnect again? Row: {row}"
        );
    }

    async fn stop(self) {
        let _ = self.stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.sig_task).await;
    }
}

/// FR-132 P1c — a reconnect does not make a waiting device read as converged.
/// The save reaches the connected device, which writes the key and waits on a
/// restart. Then the socket drops, as in a pod roll, and the connect path
/// delivers the same document to the same process. The file already matches,
/// and that used to answer `noop`, so the row read `applied` while the daemon
/// still ran the old value. Nothing here restarts the daemon, so the row must
/// stay on `needs_restart`, until a save puts the file back on what it runs.
#[tokio::test]
async fn a_reconnect_leaves_a_waiting_device_on_needs_restart() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcfgwait").await;
    let device = ConnectedDevice::on(&app, &seeded, "rcfgwait", true).await;

    let row = device
        .save(&app, &seeded, json!({ "zero_copy_deny": "hevc_qsv:gpu" }))
        .await;
    assert_eq!(
        row["remote_config"]["state"].as_str(),
        Some("needs_restart"),
        "{row}"
    );
    let delivered = row["remote_config"]["report"]["reported_at"].clone();
    let written = std::fs::read(&device.path).unwrap();

    app.state.fleet().rc_hub.cancel_all_agents();
    let mut row = Value::Null;
    for _ in 0..200 {
        row = agent_row(&app, &seeded, &device.cfg.agent_id).await;
        if row["remote_config"]["report"]["reported_at"] != delivered {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let rc = &row["remote_config"];
    assert_ne!(
        rc["report"]["reported_at"], delivered,
        "the device never reported again: did it reconnect? {rc}"
    );
    assert_eq!(rc["report"]["needs_restart"], json!(["zero_copy_deny"]));
    assert_eq!(rc["state"].as_str(), Some("needs_restart"), "{rc}");
    assert_eq!(
        std::fs::read(&device.path).unwrap(),
        written,
        "and a reconnect writes nothing"
    );

    // A blank clears the key, which is the value this process started on, so
    // the file changes and nothing is left to restart for.
    let row = device
        .save(&app, &seeded, json!({ "zero_copy_deny": "" }))
        .await;
    let rc = &row["remote_config"];
    assert_eq!(rc["report"]["outcome"].as_str(), Some("applied"), "{rc}");
    assert_eq!(rc["report"]["needs_restart"], json!([]), "{rc}");
    assert_eq!(rc["state"].as_str(), Some("applied"), "{rc}");
    assert_eq!(
        roomlerd::config::load(&device.path).unwrap().zero_copy_deny,
        None,
        "the file is back on what the daemon runs"
    );

    device.stop().await;
}

/// FR-132 P1b — a saved config reaches a device that is already connected.
/// On 2026-10-31 a deny pushed to an online laptop sat undelivered for 71
/// minutes, because the connect path was the only one that sent it, and a kill
/// switch that waits for a socket to drop is not much of a switch.
///
/// The second save is the proof. By then the connect path has long finished,
/// so nothing but the nudge can carry it. The device still only writes the key
/// and asks for a restart: nothing about a save makes it restart.
#[tokio::test]
async fn a_saved_config_reaches_a_connected_device_without_a_reconnect() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcfglive").await;
    let device = ConnectedDevice::on(&app, &seeded, "rcfglive", true).await;

    let row = device
        .save(&app, &seeded, json!({ "zero_copy_deny": "hevc_qsv:gpu" }))
        .await;
    let rc = &row["remote_config"];
    assert_eq!(rc["report"]["outcome"].as_str(), Some("applied"), "{rc}");
    assert_eq!(rc["report"]["needs_restart"], json!(["zero_copy_deny"]));
    assert_eq!(rc["state"].as_str(), Some("needs_restart"), "{rc}");
    assert_eq!(
        roomlerd::config::load(&device.path)
            .unwrap()
            .zero_copy_deny
            .as_deref(),
        Some("hevc_qsv:gpu"),
        "the device wrote it while connected"
    );

    let row = device
        .save(&app, &seeded, json!({ "zero_copy_deny": "none" }))
        .await;
    let rc = &row["remote_config"];
    assert_eq!(rc["report"]["outcome"].as_str(), Some("applied"), "{rc}");
    assert_eq!(rc["state"].as_str(), Some("needs_restart"), "{rc}");
    assert_eq!(
        roomlerd::config::load(&device.path)
            .unwrap()
            .zero_copy_deny
            .as_deref(),
        Some("none"),
        "and the save after it, on the same connection"
    );

    device.stop().await;
}

/// The PUT can land on either pod, and a tenant's sockets live on one: on a
/// two-replica deployment this is every other save. The pod that took the PUT
/// does not hold the socket, so the save crosses the ctrl lane, and the pod
/// that does sends it.
#[tokio::test]
async fn a_saved_config_reaches_a_device_connected_to_another_pod() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    if app1.state.redis_pubsub.is_none() {
        eprintln!("skipping: no Redis available");
        return;
    }
    let seeded = app1.seed_tenant("rcfgpods").await;
    let device = ConnectedDevice::on(&app1, &seeded, "rcfgpods", true).await;
    let aid = bson::oid::ObjectId::parse_str(&device.cfg.agent_id).unwrap();
    assert!(
        !app2.state.fleet().rc_hub.is_agent_online(aid),
        "the socket is on pod 1 only"
    );

    let row = device
        .save(&app2, &seeded, json!({ "zero_copy_deny": "hevc_qsv:gpu" }))
        .await;
    assert_eq!(
        row["remote_config"]["state"].as_str(),
        Some("needs_restart"),
        "saved through pod 2: {row}"
    );
    assert_eq!(
        roomlerd::config::load(&device.path)
            .unwrap()
            .zero_copy_deny
            .as_deref(),
        Some("hevc_qsv:gpu")
    );

    device.stop().await;
}

/// A nudge changes when a device hears, and nothing about whether it agrees:
/// the opt-in is the device's, and a connected device that has not taken it
/// refuses a save at once, in the words it refuses one in on connect, with
/// nothing written.
#[tokio::test]
async fn a_connected_device_that_has_not_opted_in_refuses_a_save() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcfgliveno").await;
    let device = ConnectedDevice::on(&app, &seeded, "rcfgliveno", false).await;

    let row = device
        .save(&app, &seeded, json!({ "zero_copy_deny": "hevc_qsv:gpu" }))
        .await;
    let rc = &row["remote_config"];
    assert_eq!(
        rc["report"]["outcome"].as_str(),
        Some("not_opted_in"),
        "{rc}"
    );
    assert_eq!(rc["state"].as_str(), Some("refused"), "{rc}");
    assert_eq!(
        roomlerd::config::load(&device.path).unwrap().zero_copy_deny,
        None,
        "gate 4 is the device's to keep: nothing was written"
    );

    device.stop().await;
}

/// A server whose per-address rate limit is out of the way: the #4254 tests
/// below send more requests than the default burst, and a 429 would read as
/// an answer.
async fn spawn_unlimited() -> TestApp {
    TestApp::spawn_with_settings(|s| {
        s.app.rate_limit_per_sec = 1_000;
        s.app.rate_limit_burst = 10_000;
    })
    .await
}

/// #4254 — the device writes decide `MANAGE_AGENTS` before they read their
/// body at all: the update of a device, the update pushes to one device and
/// to the org's devices, and the join of a device to a second org, whose
/// first gate is the path's org. A member without the bit gets the one 403
/// `forbidden` for a body that does not even parse, the answer a body the
/// route reads gets, and someone outside the org the one `not_a_member`,
/// whatever the device id is. While they took `Json<T>` as an extractor,
/// axum answered such a body before the handler ran, with a 400, 415 or 422
/// decided by the body alone, and an id that is not one was a 400 before the
/// gate.
#[tokio::test]
async fn the_device_writes_decide_manage_agents_before_a_body_that_does_not_parse() {
    use crate::tunnel_policy_permission_tests::{
        Gate, GatedWrite, assert_no_problems, gate_problems,
    };

    let app = spawn_unlimited().await;
    let seeded = app.seed_tenant("dev-unparsed").await;
    let other = app.seed_tenant("dev-unparsed-b").await;
    let org = format!("/api/tenant/{}/agent", seeded.tenant_id);
    let fresh = bson::oid::ObjectId::new().to_hex();
    let mut writes = Vec::new();
    for device in [fresh.as_str(), "not-an-id"] {
        writes.push(GatedWrite {
            method: "PUT",
            path: format!("{org}/{device}"),
            reads: json!({ "name": "renamed" }),
            refused_field: r#"{"name": 7}"#,
        });
        writes.push(GatedWrite {
            method: "POST",
            path: format!("{org}/{device}/update"),
            reads: json!({}),
            refused_field: r#"{"force": "x"}"#,
        });
        writes.push(GatedWrite {
            method: "POST",
            path: format!("{org}/{device}/join-org"),
            reads: json!({ "target_tenant_id": other.tenant_id }),
            refused_field: r#"{"target_tenant_id": 7}"#,
        });
    }
    writes.push(GatedWrite {
        method: "POST",
        path: format!("{org}/update"),
        reads: json!({}),
        refused_field: r#"{"agent_ids": 7}"#,
    });

    let mut wrong = Vec::new();
    for (who, token, gate) in [
        (
            "a member without the bit",
            &seeded.member.access_token,
            Gate::Bit("MANAGE_AGENTS"),
        ),
        (
            "another org's owner",
            &other.admin.access_token,
            Gate::NotAMember,
        ),
    ] {
        for write in &writes {
            wrong.extend(gate_problems(&app, who, token, gate, write).await);
        }
    }
    assert_no_problems("answered before the bit", &wrong);
}

/// #4254's control. The org's owner is answered a device write that does not
/// parse exactly as axum's `Json` extractor answers it, the status and the
/// plain-text words, whatever the device id is: the body is read before the
/// id, as the extractor read it before the handler ran. On the join the
/// path's org lets the owner through, and the body is read before the org it
/// names is asked about.
#[tokio::test]
async fn a_holder_is_answered_a_device_write_that_does_not_parse_as_the_json_extractor_answers_it()
{
    use crate::tunnel_policy_permission_tests::{assert_no_problems, holder_problems};
    use roomler_ai_mod_fleet::agent::{
        BulkTriggerUpdateRequest, TriggerUpdateRequest, UpdateAgentRequest,
    };
    use roomler_ai_mod_fleet::agent_org::JoinOrgRequest;

    let app = spawn_unlimited().await;
    let seeded = app.seed_tenant("dev-unparsed-holder").await;
    let owner = &seeded.admin.access_token;
    let org = format!("/api/tenant/{}/agent", seeded.tenant_id);
    let fresh = bson::oid::ObjectId::new().to_hex();

    let mut wrong = Vec::new();
    for device in [fresh.as_str(), "not-an-id"] {
        wrong.extend(
            holder_problems::<UpdateAgentRequest>(
                &app,
                owner,
                "PUT",
                &format!("{org}/{device}"),
                r#"{"name": 7}"#,
            )
            .await,
        );
        wrong.extend(
            holder_problems::<TriggerUpdateRequest>(
                &app,
                owner,
                "POST",
                &format!("{org}/{device}/update"),
                r#"{"force": "x"}"#,
            )
            .await,
        );
        wrong.extend(
            holder_problems::<JoinOrgRequest>(
                &app,
                owner,
                "POST",
                &format!("{org}/{device}/join-org"),
                r#"{"target_tenant_id": 7}"#,
            )
            .await,
        );
    }
    wrong.extend(
        holder_problems::<BulkTriggerUpdateRequest>(
            &app,
            owner,
            "POST",
            &format!("{org}/update"),
            r#"{"agent_ids": 7}"#,
        )
        .await,
    );
    assert_no_problems("the org's owner", &wrong);
}
