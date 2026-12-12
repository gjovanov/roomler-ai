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
//! the level it heard is what a field read looks for.
//!
//! Last, the hand-over itself (P5b). A network change is what opens the
//! second socket, and this crate builds the daemon without the network
//! monitor, so the change is a simulated one (`signaling::simulate`). The
//! path that goes away is a relay between the daemon and the server whose
//! way up is cut under the control socket: with both sides at `act` the
//! daemon's next connection starts on the replacement, with no dial, and at
//! `shadow` nothing is handed over.
//!
//! FR-162 AC5 — the same hand-over on a server whose socket budget runs at
//! `act`. Until its hello a replacement is one more waiting socket of its
//! device. Under the device's number no socket ends. One over it, the socket
//! that ends is the oldest that waits, which is never the replacement, and
//! the hand-over is taken as it is with nothing beside it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use roomler_core::ws::budget::{Level, Role};
use roomlerd::{config::AgentConfig, encode::EncoderPreference, signaling};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
    line_with(logged, HEARD, within).await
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
            roomlerd::tunnel::client_mgr::TunnelClientHub::new_with(
                "test".into(),
                Gather::LoopbackOnly,
            ),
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

/// A server set to `act`, and a device whose own key says nothing, which is
/// `shadow`: the daemon hears `act` and does `shadow`, the lower of the two.
/// A device hands over only where its own key says `act` as well.
#[tokio::test]
async fn a_real_agent_does_no_more_than_its_own_key_says() {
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

// ─── P5b: the hand-over itself, through a path that goes away ───────────────

/// A TCP relay between the daemon's control sockets and the server, for a
/// path whose way up goes away while both ends stay open. After
/// [`Relay::cut_the_way_up`], what the daemon sends on a connection that was
/// open then is read and dropped, so its writes never block and the server
/// hears nothing more. What the server sends still arrives. A connection
/// opened later passes whole. That is a default route that moved under a
/// socket: the device still receives on it and nothing it sends gets through.
struct Relay {
    addr: std::net::SocketAddr,
    open: Arc<std::sync::Mutex<Vec<Arc<AtomicBool>>>>,
}

impl Relay {
    async fn to(server: std::net::SocketAddr) -> Relay {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the relay binds");
        let addr = listener.local_addr().expect("the relay's address");
        let open: Arc<std::sync::Mutex<Vec<Arc<AtomicBool>>>> = Arc::default();
        let opened = open.clone();
        tokio::spawn(async move {
            while let Ok((daemon, _)) = listener.accept().await {
                let Ok(server) = tokio::net::TcpStream::connect(server).await else {
                    continue;
                };
                let cut = Arc::new(AtomicBool::new(false));
                opened.lock().unwrap().push(cut.clone());
                let (mut from_daemon, mut to_daemon) = daemon.into_split();
                let (mut from_server, mut to_server) = server.into_split();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16 * 1024];
                    loop {
                        match from_daemon.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) if cut.load(Ordering::Relaxed) => {}
                            Ok(n) => {
                                if to_server.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    let _ = to_server.shutdown().await;
                });
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut from_server, &mut to_daemon).await;
                    let _ = to_daemon.shutdown().await;
                });
            }
        });
        Relay { addr, open }
    }

    fn ws_url(&self) -> String {
        format!("ws://{}/ws", self.addr)
    }

    /// The way up goes away under every connection open now. Returns how
    /// many that is.
    fn cut_the_way_up(&self) -> usize {
        let open = self.open.lock().unwrap();
        for cut in open.iter() {
            cut.store(true, Ordering::Relaxed);
        }
        open.len()
    }
}

/// The daemon's first line of a connection it dialled.
const DIALLED: &str = "connecting to signaling server";
/// Its first line of a connection that starts on the socket a hand-over left.
const CONTINUED: &str = "continuing on the control socket the hand-over opened";
/// Its line at the take.
const HANDED_OVER: &str = "its replacement is ready, so the next connection starts on that one";
/// The start of a race's record.
const RECORD: &str = "control socket hand-over, shadow";
/// Its line when the server opens the window sessions are kept in (FR-138).
const WINDOW: &str = "the server announced a resume window";
/// How long after a hello's answers the server has nothing more to say to a
/// device nobody asks anything of. The answers themselves end within 700 ms
/// (`said_after_hello`), and the daemon's first keepalive is 25 s away.
const SETTLED_AFTER: Duration = Duration::from_secs(2);

/// The first line this thread logged that holds `needle`, waited for as long
/// as `within`.
async fn line_with(logged: &Logged, needle: &str, within: Duration) -> Option<String> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let line = logged
            .text()
            .lines()
            .find(|l| l.contains(needle))
            .map(str::to_string);
        if line.is_some() || tokio::time::Instant::now() >= deadline {
            return line;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn lines_with(logged: &Logged, needle: &str) -> usize {
    logged.text().lines().filter(|l| l.contains(needle)).count()
}

/// The real daemon behind a relay, on a server that says `act` and keeps
/// sessions for a minute, with the device's own key at `key`.
struct Raced {
    logged: Logged,
    _log: roomler_log_capture::Scope,
    app: TestApp,
    cfg: AgentConfig,
    relay: Relay,
    stop: tokio::sync::watch::Sender<bool>,
    sig: tokio::task::JoinHandle<()>,
}

impl Raced {
    /// Up, told the server's level, and with the window open: all a
    /// hand-over needs but the network change.
    async fn up(key: &str, tag: &str) -> Raced {
        Raced::up_under(key, tag, None).await
    }

    /// [`Raced::up`] on a server whose socket budget runs at `budget`, where
    /// one is given. With none the setting keeps its default.
    async fn up_under(key: &str, tag: &str, budget: Option<&str>) -> Raced {
        let logged = Logged::default();
        let _log = logged.install();
        let app = TestApp::spawn_with_settings(|s| {
            s.rc.control_ws_handover = "act".into();
            s.rc.session_resume_secs = 60;
            if let Some(level) = budget {
                s.ws.socket_budget = level.to_string();
            }
        })
        .await;
        crate::rc_resume_claim_tests::scope_all(&app).await;
        let seeded = app.seed_tenant(tag).await;
        let mut cfg = enrol_real(&app, &seeded, &format!("{tag}-host")).await;
        let relay = Relay::to(app.addr).await;
        cfg.ws_url = Some(relay.ws_url());
        cfg.control_ws_handover = Some(key.to_string());
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let sig = spawn_adopting(cfg.clone(), stop_rx);
        wait_online(&app, &seeded, &cfg).await;
        let heard = heard_line(&logged, Duration::from_secs(10))
            .await
            .expect("the daemon never wrote what its server said");
        assert!(says(&heard, "server", "act"), "{heard}");
        assert!(says(&heard, "does", key), "{heard}");
        line_with(&logged, WINDOW, Duration::from_secs(10))
            .await
            .expect("the server never opened the window sessions are kept in");
        // What the server says after a hello is all in before the network
        // moves: a frame of it inside the race would be the old socket
        // speaking, and a socket that speaks hands nothing over.
        tokio::time::sleep(SETTLED_AFTER).await;
        Raced {
            logged,
            _log,
            app,
            cfg,
            relay,
            stop,
            sig,
        }
    }

    /// The network moves: the way up goes away under the control socket, and
    /// the daemon is told of a MAJOR change.
    fn the_route_moves(&self) {
        assert!(
            self.relay.cut_the_way_up() >= 1,
            "no control socket is open"
        );
        let told = signaling::simulate::major_netchange(&self.cfg.tenant_id, "the route moved");
        assert!(
            told > 0,
            "this build has no control loop that hears a simulated change"
        );
    }

    async fn down(self) {
        let _ = self.stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), self.sig).await;
    }
}

/// Both sides say `act`, and the way up goes away under the control socket.
/// The daemon takes the replacement it dialled beside the old socket, about
/// two seconds after the change, and its next connection starts on that
/// socket with no dial. The server's goodbye to the replaced connection still
/// reaches the old socket, and the record tells it apart: the hand-over is
/// not wrong by it.
#[tokio::test]
async fn a_control_socket_whose_way_up_is_gone_hands_over() {
    let raced = Raced::up("act", "fr22p5bact").await;
    assert_eq!(lines_with(&raced.logged, DIALLED), 1);
    let moved = tokio::time::Instant::now();
    raced.the_route_moves();

    let continued = line_with(&raced.logged, CONTINUED, Duration::from_secs(8)).await;
    let took = moved.elapsed();
    assert!(
        continued.is_some(),
        "no hand-over:\n{}",
        raced.logged.text()
    );
    assert!(
        took >= Duration::from_secs(2),
        "before the rule's moment: {took:?}"
    );
    assert_eq!(lines_with(&raced.logged, HANDED_OVER), 1);
    // The second connection needed no dial of its own.
    assert_eq!(lines_with(&raced.logged, DIALLED), 1);
    // Its server said its level again: the hello on the replacement was heard.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while lines_with(&raced.logged, HEARD) < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        lines_with(&raced.logged, HEARD),
        2,
        "the replacement's hello was not answered"
    );

    // The race's record, once its look at the old socket is over.
    let record = line_with(&raced.logged, RECORD, Duration::from_secs(25))
        .await
        .expect("the race wrote no record");
    for (key, value) in [
        ("does", "act"),
        ("keeps", "true"),
        ("dial", "ready"),
        ("handover", "true"),
        ("acted", "true"),
        ("wrong", "false"),
        ("exit", "handover"),
    ] {
        assert!(says(&record, key, value), "{key}={value}: {record}");
    }
    // The server's goodbye to the replaced connection is not asked for here.
    // Whether it is written before that connection's teardown ends its writer
    // is the server's own race. Where it arrives the record carries it as
    // `bye_ms`, and `wrong=false` above holds either way.
    assert!(!record.contains("why="), "{record}");
    raced.down().await;
}

/// The same path with the device's key at `shadow`: the replacement is
/// dialled and closed unused, and the old socket keeps its place until
/// today's rule ends it, twenty seconds after the change. Nothing is handed
/// over inside the eight seconds the test above allows a hand-over.
#[tokio::test]
async fn at_shadow_the_same_path_hands_nothing_over() {
    let raced = Raced::up("shadow", "fr22p5bshadow").await;
    raced.the_route_moves();
    let continued = line_with(&raced.logged, CONTINUED, Duration::from_secs(8)).await;
    assert!(continued.is_none(), "{}", raced.logged.text());
    assert_eq!(lines_with(&raced.logged, HANDED_OVER), 0);
    assert_eq!(lines_with(&raced.logged, DIALLED), 1);
    raced.down().await;
}

/// A control socket of a device as a test opens one.
type Attempt =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// What `socket` reads next that is not a keepalive.
async fn next_answer(
    socket: &mut Attempt,
) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            other => return other,
        }
    }
}

/// The replacement's hello was answered: the daemon wrote its server's level
/// a second time.
async fn the_replacement_was_heard(raced: &Raced) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while lines_with(&raced.logged, HEARD) < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        lines_with(&raced.logged, HEARD),
        2,
        "the replacement's hello was not answered"
    );
}

/// FR-162 AC5 — the hand-over of the cell above with both sides at `act`, on
/// a server whose socket budget runs at `act` too. A hand-over is one waiting
/// socket of its device, the replacement, beside the one at work. That is
/// under a device's number, so the budget ends no socket, and the
/// hand-over's record reads as it does with the budget at its default.
#[tokio::test]
async fn under_the_socket_budget_at_act_a_hand_over_ends_no_socket() {
    let raced = Raced::up_under("act", "fr162hoact", Some("act")).await;
    let budget = &raced.app.state.socket_budget;
    assert_eq!(budget.level(), Level::Act);
    let before = budget.gauges(Role::Device);
    assert_eq!((before.sockets, before.waiting), (1, 0), "{before:?}");

    raced.the_route_moves();
    let continued = line_with(&raced.logged, CONTINUED, Duration::from_secs(8)).await;
    assert!(
        continued.is_some(),
        "no hand-over:\n{}",
        raced.logged.text()
    );
    assert_eq!(lines_with(&raced.logged, HANDED_OVER), 1);
    assert_eq!(lines_with(&raced.logged, DIALLED), 1);
    the_replacement_was_heard(&raced).await;

    let record = line_with(&raced.logged, RECORD, Duration::from_secs(25))
        .await
        .expect("the hand-over wrote no record");
    for (key, value) in [("acted", "true"), ("wrong", "false"), ("exit", "handover")] {
        assert!(says(&record, key, value), "{key}={value}: {record}");
    }
    let after = budget.gauges(Role::Device);
    assert_eq!(
        (
            after.waiting,
            after.ended_total,
            after.ended_then_worked_total
        ),
        (0, 0, 0),
        "{after:?}"
    );
    raced.down().await;
}

/// FR-162 AC5 — a hand-over with as many attempts as a device's number
/// already waiting on the server, whose socket budget runs at `act`. The
/// replacement is one waiting socket over the number, so the budget ends
/// one: the oldest that waits, an attempt, dropped with nothing written to
/// it. The replacement is the newest and stays, the socket at work is not a
/// waiting one, and the hand-over is taken as it is with nothing beside it.
#[tokio::test]
async fn under_the_socket_budget_at_act_a_hand_over_past_the_number_ends_the_oldest_attempt() {
    let raced = Raced::up_under("act", "fr162hoover", Some("act")).await;
    let budget = &raced.app.state.socket_budget;
    assert_eq!(budget.level(), Level::Act);
    let number = raced.app.state.settings.ws.device_waiting_at_most();

    // As many attempts as the number, straight to the server, with no hello.
    let mut attempts = Vec::new();
    for _ in 0..number {
        attempts.push(open_agent_socket(&raced.app, &raced.cfg.agent_token).await);
    }
    let before = budget.gauges(Role::Device);
    assert_eq!(
        (before.sockets, before.waiting, before.ended_total),
        (number + 1, number, 0),
        "{before:?}"
    );

    // The replacement's upgrade is one over the number. The oldest attempt's
    // stream ends with no close frame, which a client reads as an error.
    raced.the_route_moves();
    let mut oldest = attempts.remove(0);
    let ended = tokio::time::timeout(Duration::from_secs(10), next_answer(&mut oldest))
        .await
        .expect("the oldest attempt was not dropped within 10 s");
    assert!(
        matches!(ended, Some(Err(_))),
        "the server wrote to the oldest attempt: {ended:?}"
    );

    let continued = line_with(&raced.logged, CONTINUED, Duration::from_secs(8)).await;
    assert!(
        continued.is_some(),
        "no hand-over:\n{}",
        raced.logged.text()
    );
    assert_eq!(lines_with(&raced.logged, HANDED_OVER), 1);
    assert_eq!(lines_with(&raced.logged, DIALLED), 1);
    the_replacement_was_heard(&raced).await;

    // One socket was ended, and it carried no work. The attempts that are
    // left still wait, and the replacement's wait is over.
    let mut after = budget.gauges(Role::Device);
    for _ in 0..200 {
        if after.waiting == number - 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        after = budget.gauges(Role::Device);
    }
    assert_eq!(
        (
            after.waiting,
            after.ended_total,
            after.ended_then_worked_total
        ),
        (number - 1, 1, 0),
        "{after:?}"
    );
    for attempt in &mut attempts {
        let read = tokio::time::timeout(Duration::from_millis(200), next_answer(attempt)).await;
        assert!(read.is_err(), "only the oldest attempt is ended: {read:?}");
    }
    drop((attempts, oldest));
    raced.down().await;
}
