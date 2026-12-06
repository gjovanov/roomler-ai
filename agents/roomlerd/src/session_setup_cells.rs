// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4690 — a remote-control session's setup in the real signalling loop, over
//! more than one control connection. A stand-in control plane takes each dial
//! the device makes as a connection of its own, which the test drives and
//! closes; the device's loop is `signaling::run`, in process, as `run_cmd`
//! starts it for an org.
//!
//! The probe offer, [`NO_CODEC_OFFER`], is one the device can never answer on
//! the RTP track: it reads the session's setup, then refuses the offer as
//! `no_common_codec`. An offer for a session the device holds no setup for is
//! refused as `no_request`, before any peer is built. Which of the two the
//! device says tells whether it held a setup for the session, and neither
//! builds a peer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bson::oid::ObjectId;
use futures::{SinkExt, StreamExt};
use roomler_ai_remote_control::permissions::Permissions;
use roomler_ai_remote_control::signaling::ServerMsg;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

use crate::rc_sessions::RcSessionRegistry;

const PATIENCE: Duration = Duration::from_secs(20);
/// Long enough for a loop that read a frame to have answered it.
const QUIET: Duration = Duration::from_secs(2);
/// Long enough for a loop to have read every frame the plane sent it.
#[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
const SETTLED: Duration = Duration::from_millis(500);
/// The device's line when its next connection starts on the replacement
/// socket it dialled.
#[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
const MOVED_TO_REPLACEMENT: &str =
    "its replacement is ready, so the next connection starts on that one";

/// The device's refusal of an offer for a session it holds no setup for.
const NO_REQUEST: &str = "no_request";
/// The device's refusal of an offer whose setup it read: no codec the RTP
/// track can send.
const NO_COMMON_CODEC: &str = "no_common_codec";

/// A video section with no codec the RTP track can send.
const NO_CODEC_OFFER: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
                              m=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\n\
                              a=rtpmap:96 X-NONE/90000\r\n";

/// The grant the cells' requests carry: VIEW, INPUT and CLIPBOARD, and
/// RECORD.
fn grant() -> Permissions {
    Permissions::VIEW | Permissions::INPUT | Permissions::CLIPBOARD | Permissions::RECORD
}

/// A request that sets every field a lib build can tell apart at the offer.
fn request_line(session: ObjectId) -> String {
    serde_json::json!({
        "t": "rc:request",
        "session_id": session.to_hex(),
        "controller_user_id": ObjectId::new().to_hex(),
        "controller_name": "Ada",
        "permissions": serde_json::to_value(grant()).unwrap(),
        "consent_timeout_secs": 30,
        "browser_caps": ["h264"],
        "chroma_pref": "444",
        "chunk_framing": true,
        "input_mode": "exclusive",
        "idle_secs": 600,
        "lock_on_end": "never",
    })
    .to_string()
}

fn offer_line(session: ObjectId, sdp: &str) -> String {
    serde_json::to_string(&ServerMsg::SdpOffer {
        session_id: session,
        sdp: sdp.to_string(),
        ice_servers: Vec::new(),
        extauth_mac: None,
        peer_auth: None,
    })
    .unwrap()
}

fn terminate_line(session: ObjectId) -> String {
    serde_json::to_string(&ServerMsg::Terminate {
        session_id: session,
        reason: roomler_ai_remote_control::models::EndReason::ControllerHangup,
        limit: None,
    })
    .unwrap()
}

/// An offer as a browser makes one, and the peer behind it. The caller closes
/// the peer: dropping one frees none of its sockets.
async fn browser_offer() -> (Arc<webrtc::peer_connection::RTCPeerConnection>, String) {
    let api = crate::test_net::api(); // #4500
    let pc = Arc::new(
        api.new_peer_connection(Default::default())
            .await
            .expect("a peer"),
    );
    pc.create_data_channel("control", None)
        .await
        .expect("a channel");
    let offer = pc.create_offer(None).await.expect("an offer");
    pc.set_local_description(offer.clone())
        .await
        .expect("the local description");
    (pc, offer.sdp)
}

/// One control connection the device dialled. Dropping it closes the socket.
struct Conn {
    to_device: mpsc::Sender<String>,
    said: mpsc::Receiver<String>,
    #[cfg_attr(
        any(feature = "overlay-l3", feature = "overlay-netstack"),
        expect(
            dead_code,
            reason = "only the replacement-socket cell mutes a connection, and it runs without the overlay"
        )
    )]
    mute: watch::Sender<bool>,
}

impl Conn {
    /// From now on the plane neither reads nor writes this socket, and keeps
    /// it open: no ping on it is answered, as on a path that went away.
    #[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
    fn mute(&self) {
        let _ = self.mute.send(true);
    }

    async fn send(&self, line: String) {
        self.to_device
            .send(line)
            .await
            .expect("the connection is up");
    }

    /// The first line the device says, within `patience`, that holds every one
    /// of `needles`.
    async fn says(&mut self, needles: &[&str], patience: Duration) -> Option<String> {
        tokio::time::timeout(patience, async {
            while let Some(line) = self.said.recv().await {
                if needles.iter().all(|n| line.contains(n)) {
                    return Some(line);
                }
            }
            None
        })
        .await
        .unwrap_or(None)
    }

    /// The device's refusal of an offer for `session`, if it says one within
    /// PATIENCE: the limit word it names. Any other end it says of the session
    /// (its own Disconnect's) is passed over.
    async fn refusal(&mut self, session: ObjectId) -> Option<&'static str> {
        let hex = session.to_hex();
        tokio::time::timeout(PATIENCE, async {
            while let Some(line) = self.said.recv().await {
                if !(line.contains("rc:terminate") && line.contains(hex.as_str())) {
                    continue;
                }
                if let Some(word) = [NO_REQUEST, NO_COMMON_CODEC]
                    .into_iter()
                    .find(|word| line.contains(word))
                {
                    return Some(word);
                }
            }
            None
        })
        .await
        .unwrap_or(None)
    }
}

/// The stand-in control plane: each dial is a new [`Conn`].
struct Plane {
    conns: mpsc::Receiver<Conn>,
    refuse: Arc<AtomicBool>,
}

impl Plane {
    async fn next(&mut self) -> Conn {
        tokio::time::timeout(PATIENCE, self.conns.recv())
            .await
            .expect("the device dials within PATIENCE")
            .expect("the plane is up")
    }

    /// The device's next dial is refused as a server refuses a token it no
    /// longer takes: a 401 on the upgrade.
    fn refuse_next_dial(&self) {
        self.refuse.store(true, Ordering::SeqCst);
    }
}

async fn plane() -> (String, String, Plane) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (conn_tx, conns) = mpsc::channel(8);
    let refuse = Arc::new(AtomicBool::new(false));
    let refusing = refuse.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            // Asked only of a WebSocket upgrade, so a refusal the test set up
            // is spent on the device's dial and on nothing else.
            let refusing = refusing.clone();
            // tungstenite's handshake `Callback` fixes the closure's error type.
            #[allow(clippy::result_large_err)]
            let answer = move |_: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                if !refusing.swap(false, Ordering::SeqCst) {
                    return Ok(resp);
                }
                // As the server refuses one: a 401 whose challenge says the
                // token arrived and was refused, so the device does not take
                // it for a header lost on the way (#3656).
                use tokio_tungstenite::tungstenite::http;
                let mut refused = ErrorResponse::new(None);
                *refused.status_mut() = http::StatusCode::UNAUTHORIZED;
                refused.headers_mut().insert(
                    http::header::WWW_AUTHENTICATE,
                    http::HeaderValue::from_static(
                        roomler_ai_remote_control::upgrade_auth::CHALLENGE_REFUSED,
                    ),
                );
                Err(refused)
            };
            let Ok(ws) = tokio_tungstenite::accept_hdr_async(stream, answer).await else {
                continue;
            };
            let (to_device, mut outgoing) = mpsc::channel::<String>(16);
            let (said_tx, said) = mpsc::channel(256);
            let (mute, mut muted) = watch::channel(false);
            if conn_tx
                .send(Conn {
                    to_device,
                    said,
                    mute,
                })
                .await
                .is_err()
            {
                return;
            }
            tokio::spawn(async move {
                let (mut sink, mut frames) = ws.split();
                loop {
                    tokio::select! {
                        gone = muted.changed() => {
                            if gone.is_err() {
                                // The connection was dropped: as a close.
                                let _ = sink.close().await;
                                return;
                            }
                            // Muted: held open, and never read or written again.
                            std::future::pending::<()>().await;
                            return;
                        }
                        line = outgoing.recv() => {
                            let Some(line) = line else {
                                let _ = sink.close().await;
                                return;
                            };
                            if sink.send(Message::Text(line.into())).await.is_err() {
                                return;
                            }
                        }
                        frame = frames.next() => {
                            let Some(Ok(frame)) = frame else { return };
                            if let Message::Text(text) = frame {
                                let _ = said_tx.send(text.to_string()).await;
                            }
                        }
                    }
                }
            });
        }
    });
    (
        format!("http://127.0.0.1:{port}"),
        format!("ws://127.0.0.1:{port}/ws"),
        Plane { conns, refuse },
    )
}

/// One org's real signalling loop, dialling the stand-in plane, with an
/// auto-granting consent broker.
struct Device {
    stopping: watch::Sender<bool>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    sessions: RcSessionRegistry,
    /// The config the loop started with.
    config: crate::config::AgentConfig,
    _view: watch::Receiver<tunnel_core::localapi::OverlayView>,
    dir: tempfile::TempDir,
}

impl Device {
    async fn start() -> (Self, Plane) {
        Self::start_with(None).await
    }

    /// The device, with its config's `control_ws_handover` key at `handover`
    /// when one is given.
    async fn start_with(handover: Option<&str>) -> (Self, Plane) {
        Self::start_on(handover, crate::credential_rotation::Rekey::inert()).await
    }

    /// The device, its loop carrying `rekey` (FR-155 P3-2's re-key).
    async fn start_rekeyed(rekey: crate::credential_rotation::Rekey) -> (Self, Plane) {
        Self::start_on(None, rekey).await
    }

    async fn start_on(
        handover: Option<&str>,
        rekey: crate::credential_rotation::Rekey,
    ) -> (Self, Plane) {
        let dir = tempfile::tempdir().unwrap();
        let (server, ws, plane) = plane().await;
        let mut cfg = crate::config::test_fixture();
        cfg.server_url = server;
        cfg.ws_url = Some(ws);
        cfg.agent_token = "tok".into();
        let (stopping, stop_rx) = watch::channel(false);
        let (view_tx, view) = watch::channel(tunnel_core::localapi::OverlayView::default());
        let broker = crate::consent::ConsentBroker::new(
            crate::consent::Mode::AutoGrant,
            dir.path().join("consent"),
        )
        .unwrap();
        let remote_cfg = crate::remote_config::RemoteConfigServices::new(
            dir.path().join("config.toml"),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            false,
        );
        if let Some(level) = handover {
            cfg.control_ws_handover = Some(level.to_string());
            remote_cfg.adopt_local(&cfg);
        }
        let config = cfg.clone();
        let sessions = RcSessionRegistry::new();
        let task = tokio::spawn(crate::signaling::run(
            crate::signaling::OrgCtx::secondary("acme", crate::token_slot::TokenSlot::new("tok"))
                .with_rekey(rekey),
            crate::delegate::Delegation::Off,
            cfg,
            crate::encode::EncoderPreference::Software,
            stop_rx,
            Arc::new(AtomicBool::new(false)),
            view_tx,
            Default::default(),
            broker,
            crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
            remote_cfg,
            sessions.clone(),
        ));
        let device = Self {
            stopping,
            task,
            sessions,
            config,
            _view: view,
            dir,
        };
        (device, plane)
    }

    /// A newer token for this enrollment in the device's config file, as a
    /// re-enrollment leaves one: a token the server refuses is then replaced
    /// with it, and the device dials again at once.
    fn newer_token_on_disk(&self, token: &str) {
        let mut cfg = self.config.clone();
        cfg.agent_token = token.into();
        crate::config::save(&self.dir.path().join("config.toml"), &cfg).expect("the config file");
    }

    /// The session's entry in the device's live sessions, once its peer is
    /// built: who it names, and what it was granted.
    fn session(&self, session: ObjectId) -> Option<(String, String)> {
        let hex = session.to_hex();
        self.sessions
            .list()
            .into_iter()
            .find(|s| s.session_id == hex)
            .map(|s| (s.controller_name, s.permissions))
    }

    /// Waits until the device no longer lists `session` as live.
    async fn ended(&self, session: ObjectId) {
        tokio::time::timeout(PATIENCE, async {
            while self.session(session).is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the session ends within PATIENCE");
    }

    async fn stop(self) {
        let _ = self.stopping.send(true);
        let _ = tokio::time::timeout(PATIENCE, self.task).await;
        assert_eq!(
            crate::encode::caps::caps_probe_spawns(),
            0,
            "a lib test started a caps-probe child (#3548)"
        );
    }
}

/// The request on `conn`, and the device's consent to it.
async fn asked(conn: &mut Conn, session: ObjectId) {
    conn.send(request_line(session)).await;
    let hex = session.to_hex();
    assert!(
        conn.says(&["rc:consent", hex.as_str()], PATIENCE)
            .await
            .is_some(),
        "the device answers the request"
    );
}

/// A real offer for `session` on `conn`, and the device's answer to it.
async fn offered(
    conn: &mut Conn,
    session: ObjectId,
) -> Arc<webrtc::peer_connection::RTCPeerConnection> {
    let (browser, sdp) = browser_offer().await;
    conn.send(offer_line(session, &sdp)).await;
    let hex = session.to_hex();
    assert!(
        conn.says(&["rc:sdp.answer", hex.as_str()], PATIENCE)
            .await
            .is_some(),
        "the device answers the offer"
    );
    browser
}

/// The lines logged on this thread while it lives. The loop fixture's runtime
/// polls every task it spawns on this thread, so the loop's lines land here
/// too. Through the one capture helper (#3403).
struct Logged {
    log: roomler_log_capture::Captured,
    _scope: roomler_log_capture::Scope,
}

impl Logged {
    fn start() -> Self {
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone())
            .with_target(false)
            .without_time()
            .finish();
        Self {
            log,
            _scope: roomler_log_capture::set_default(subscriber),
        }
    }

    fn lines_with(&self, needle: &str) -> Vec<String> {
        self.log
            .text()
            .lines()
            .filter(|l| l.contains(needle))
            .map(str::to_string)
            .collect()
    }
}

/// The line the offer logs for the peer it builds, with what it was built
/// from.
const BUILT_FROM_SETUP: &str = "rc:sdp.offer — the peer is built from the session's setup";

/// C1 — a request handled on one control connection and its offer on the
/// next: the peer is built from the request's setup, every field of it the
/// lib build can tell apart (the grant, the controller's name, chroma, chunk
/// framing, input mode, idle limit and lock ask).
#[test]
fn an_offer_on_the_next_connection_is_built_from_the_requests_setup() {
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let (device, mut plane) = Device::start().await;
        let session = ObjectId::new();
        let mut first = plane.next().await;
        asked(&mut first, session).await;
        drop(first);
        let mut next = plane.next().await;
        let browser = offered(&mut next, session).await;
        assert_eq!(
            device.session(session),
            Some(("Ada".to_string(), grant().wire_names())),
            "the session's own name and grant"
        );
        let built = logs.lines_with(BUILT_FROM_SETUP);
        assert_eq!(built.len(), 1, "{built:?}");
        for field in [
            r#"chroma=Some("444")"#,
            "chunk_framing=true",
            "input_mode=Some(Exclusive)",
            "idle_secs=Some(600)",
            "lock_on_end=Some(Never)",
        ] {
            assert!(built[0].contains(field), "{field}: {built:?}");
        }
        next.send(terminate_line(session)).await;
        let _ = browser.close().await;
        device.stop().await;
    });
}

/// C1, over a control connection the device replaced with a socket it dialled
/// itself: the offer comes on the replacement, and the peer is built from the
/// request's setup.
///
/// It runs only in a build without the overlay. The cell tells the loop that
/// the network moved through `signaling::simulate::major_netchange`, and a
/// loop listens there only when no network monitor is built in. A build with
/// the overlay listens to the real monitor, which a lib test cannot move.
#[cfg(not(any(feature = "overlay-l3", feature = "overlay-netstack")))]
#[test]
fn an_offer_on_a_replacement_control_socket_is_built_from_the_requests_setup() {
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let (device, mut plane) = Device::start_with(Some("act")).await;
        let session = ObjectId::new();
        let mut first = plane.next().await;
        assert!(
            first.says(&["rc:agent.hello"], PATIENCE).await.is_some(),
            "the hello"
        );
        for word in [
            ServerMsg::AgentResumeWindow { secs: 60 },
            ServerMsg::AgentHandover {
                level: "act".into(),
            },
        ] {
            first.send(serde_json::to_string(&word).unwrap()).await;
        }
        asked(&mut first, session).await;
        // Every frame the plane sent is read first.
        tokio::time::sleep(SETTLED).await;
        first.mute();
        assert!(
            crate::signaling::simulate::major_netchange(
                &device.config.tenant_id,
                "the route moved"
            ) > 0,
            "the loop is listening"
        );
        let mut next = plane.next().await;
        assert!(
            next.says(&["rc:agent.hello"], PATIENCE).await.is_some(),
            "the next connection's hello, on the replacement"
        );
        assert_eq!(
            logs.lines_with(MOVED_TO_REPLACEMENT).len(),
            1,
            "the next connection started on the socket the device dialled"
        );
        let browser = offered(&mut next, session).await;
        assert_eq!(
            device.session(session),
            Some(("Ada".to_string(), grant().wire_names())),
            "the session's own name and grant"
        );
        let built = logs.lines_with(BUILT_FROM_SETUP);
        assert_eq!(built.len(), 1, "{built:?}");
        for field in [
            r#"chroma=Some("444")"#,
            "chunk_framing=true",
            "input_mode=Some(Exclusive)",
            "idle_secs=Some(600)",
            "lock_on_end=Some(Never)",
        ] {
            assert!(built[0].contains(field), "{field}: {built:?}");
        }
        next.send(terminate_line(session)).await;
        let _ = browser.close().await;
        drop(first);
        device.stop().await;
    });
}

/// C2 — an offer for a session with no request is refused with the typed
/// reason, and builds no peer: the probe offer, then a real one.
#[test]
fn an_offer_with_no_request_is_refused_and_builds_no_peer() {
    let probe = crate::encode::caps::loop_fixture();
    probe.block_on(async {
        let (device, mut plane) = Device::start().await;
        let mut conn = plane.next().await;
        let probe_session = ObjectId::new();
        conn.send(offer_line(probe_session, NO_CODEC_OFFER)).await;
        assert_eq!(conn.refusal(probe_session).await, Some(NO_REQUEST));

        let session = ObjectId::new();
        let (browser, sdp) = browser_offer().await;
        conn.send(offer_line(session, &sdp)).await;
        assert_eq!(conn.refusal(session).await, Some(NO_REQUEST));
        let hex = session.to_hex();
        assert!(
            conn.says(&["rc:sdp.answer", hex.as_str()], QUIET)
                .await
                .is_none(),
            "no answer"
        );
        assert_eq!(device.session(session), None, "no peer");
        let _ = browser.close().await;
        device.stop().await;
    });
}

/// C3 — a second offer for the same session is built from the same setup as
/// the first.
#[test]
fn a_second_offer_is_built_from_the_same_setup() {
    let probe = crate::encode::caps::loop_fixture();
    probe.block_on(async {
        let (device, mut plane) = Device::start().await;
        let mut conn = plane.next().await;
        let session = ObjectId::new();
        asked(&mut conn, session).await;
        let first = offered(&mut conn, session).await;
        let as_built = device.session(session);
        assert_eq!(
            as_built,
            Some(("Ada".to_string(), grant().wire_names())),
            "the first offer"
        );
        let second = offered(&mut conn, session).await;
        assert_eq!(device.session(session), as_built, "the second offer");
        conn.send(terminate_line(session)).await;
        let _ = first.close().await;
        let _ = second.close().await;
        device.stop().await;
    });
}

/// C4 — the server's end of a session removes its setup: an offer after it
/// is refused as one with no request.
#[test]
fn the_servers_end_of_a_session_removes_its_setup() {
    let probe = crate::encode::caps::loop_fixture();
    probe.block_on(async {
        let (device, mut plane) = Device::start().await;
        let mut conn = plane.next().await;
        let session = ObjectId::new();
        asked(&mut conn, session).await;
        let browser = offered(&mut conn, session).await;
        conn.send(terminate_line(session)).await;
        device.ended(session).await;
        conn.send(offer_line(session, NO_CODEC_OFFER)).await;
        assert_eq!(conn.refusal(session).await, Some(NO_REQUEST));
        let _ = browser.close().await;
        device.stop().await;
    });
}

/// C4 — an offer the device refuses ends its session, and removes its setup.
#[test]
fn a_refused_offer_removes_its_sessions_setup() {
    let probe = crate::encode::caps::loop_fixture();
    probe.block_on(async {
        let (device, mut plane) = Device::start().await;
        let mut conn = plane.next().await;
        let session = ObjectId::new();
        asked(&mut conn, session).await;
        conn.send(offer_line(session, NO_CODEC_OFFER)).await;
        assert_eq!(
            conn.refusal(session).await,
            Some(NO_COMMON_CODEC),
            "the setup was read"
        );
        conn.send(offer_line(session, NO_CODEC_OFFER)).await;
        assert_eq!(conn.refusal(session).await, Some(NO_REQUEST));
        device.stop().await;
    });
}

/// C4 — the device's own end of a session (the person's Disconnect) removes
/// its setup.
#[test]
fn the_devices_end_of_a_session_removes_its_setup() {
    let probe = crate::encode::caps::loop_fixture();
    probe.block_on(async {
        let (device, mut plane) = Device::start().await;
        let mut conn = plane.next().await;
        let session = ObjectId::new();
        asked(&mut conn, session).await;
        let browser = offered(&mut conn, session).await;
        assert!(
            device
                .sessions
                .disconnect(&session, crate::rc_sessions::Via::LocalApi),
            "the Disconnect reaches the session"
        );
        device.ended(session).await;
        conn.send(offer_line(session, NO_CODEC_OFFER)).await;
        assert_eq!(conn.refusal(session).await, Some(NO_REQUEST));
        let _ = browser.close().await;
        device.stop().await;
    });
}

/// C4 — a connection's end that closes a session's peer (no resume window
/// was announced, so nothing is kept) removes its setup, while a session
/// still waiting for its offer keeps its own (C1).
#[test]
fn a_connection_end_that_closes_a_sessions_peer_removes_its_setup() {
    let probe = crate::encode::caps::loop_fixture();
    probe.block_on(async {
        let (device, mut plane) = Device::start().await;
        let mut first = plane.next().await;
        let closed = ObjectId::new();
        asked(&mut first, closed).await;
        let browser = offered(&mut first, closed).await;
        let waiting = ObjectId::new();
        asked(&mut first, waiting).await;
        drop(first);
        device.ended(closed).await;
        let mut next = plane.next().await;
        next.send(offer_line(closed, NO_CODEC_OFFER)).await;
        assert_eq!(next.refusal(closed).await, Some(NO_REQUEST), "closed");
        next.send(offer_line(waiting, NO_CODEC_OFFER)).await;
        assert_eq!(
            next.refusal(waiting).await,
            Some(NO_COMMON_CODEC),
            "still waiting: its setup was read"
        );
        let _ = browser.close().await;
        device.stop().await;
    });
}

/// C4 — a refused token closes every peer, kept ones included, and their
/// sessions' setups go with them, while a session still waiting for its offer
/// keeps its own: the offer on the connection after the refusal reads it.
/// The config file holds a newer token, so the device dials again at once.
#[test]
fn a_refused_token_keeps_the_setup_of_a_session_waiting_for_its_offer() {
    let probe = crate::encode::caps::loop_fixture();
    probe.block_on(async {
        let (device, mut plane) = Device::start().await;
        let mut first = plane.next().await;
        assert!(
            first.says(&["rc:agent.hello"], PATIENCE).await.is_some(),
            "the hello"
        );
        let window = ServerMsg::AgentResumeWindow { secs: 60 };
        first.send(serde_json::to_string(&window).unwrap()).await;
        let kept = ObjectId::new();
        asked(&mut first, kept).await;
        let browser = offered(&mut first, kept).await;
        let waiting = ObjectId::new();
        asked(&mut first, waiting).await;
        device.newer_token_on_disk("tok2");
        plane.refuse_next_dial();
        drop(first);
        let mut next = plane.next().await;
        device.ended(kept).await;
        next.send(offer_line(kept, NO_CODEC_OFFER)).await;
        assert_eq!(
            next.refusal(kept).await,
            Some(NO_REQUEST),
            "its peer closed at the refusal"
        );
        next.send(offer_line(waiting, NO_CODEC_OFFER)).await;
        assert_eq!(
            next.refusal(waiting).await,
            Some(NO_COMMON_CODEC),
            "still waiting: its setup was read"
        );
        let _ = browser.close().await;
        device.stop().await;
    });
}

/// How long the re-key's cell waits for the connection after the re-key's
/// exit. Step 2 of the re-key polls every 10 s while its entry is pending, and
/// ends a connection only while no live work is counted, which another test in
/// the process may hold for a moment.
const REKEY_PATIENCE: Duration = Duration::from_secs(60);

/// Root's `rekey.json` as the re-key's stand-in reads it: one `pending` entry,
/// for the device's loop (`acme`).
fn rekey_pending() -> Vec<u8> {
    use crate::one_row::{RECORD_FORMAT, RekeyEntry, RekeyRecord, RekeyState};
    serde_json::to_vec_pretty(&RekeyRecord {
        v: RECORD_FORMAT,
        entries: vec![RekeyEntry {
            label: "acme".into(),
            server_url: "https://roomler.test".into(),
            tenant_id: "t1".into(),
            agent_id: "agent-1".into(),
            from_gen: 0,
            state: RekeyState::Pending,
            rotation_key: None,
            release: "test".into(),
            at: "2026-11-29T00:00:00Z".into(),
        }],
    })
    .unwrap()
}

/// C4 — the re-key's exit (FR-155 P3-2) ends the connection as a lost path
/// does, and a session still waiting for its offer keeps its setup across it:
/// the offer on the next connection is built from the request's setup. The
/// test holds the one-row lock while the request is handled, so the look
/// before the first connection asks nothing. Once it lets go, step 2's next
/// poll ends that connection for the re-key, and the look before the next one
/// finds no enrollment in the device's config file to ask for.
#[test]
fn a_rekeys_exit_keeps_the_setup_of_a_session_waiting_for_its_offer() {
    use crate::credential_rotation::{Rekey, Settings, testing};
    let probe = crate::encode::caps::loop_fixture();
    let logs = Logged::start();
    probe.block_on(async {
        let records = testing::Records::new(rekey_pending(), testing::Log::default());
        let lock = records.lock.take().expect("the one-row lock is free");
        let reader = records.reader();
        let (device, mut plane) =
            Device::start_rekeyed(Rekey::new(Settings::default(), Box::new(records), reader)).await;
        let session = ObjectId::new();
        let mut first = plane.next().await;
        asked(&mut first, session).await;
        drop(lock);
        let mut next = tokio::time::timeout(REKEY_PATIENCE, plane.conns.recv())
            .await
            .expect("the device dials again after the re-key's exit")
            .expect("the plane is up");
        let rekeyed = logs.lines_with("re-key: ending this connection");
        assert_eq!(
            rekeyed.len(),
            1,
            "the connection ended for the re-key: {rekeyed:?}"
        );
        let browser = offered(&mut next, session).await;
        assert_eq!(
            device.session(session),
            Some(("Ada".to_string(), grant().wire_names())),
            "the session's own name and grant"
        );
        let built = logs.lines_with(BUILT_FROM_SETUP);
        assert_eq!(built.len(), 1, "{built:?}");
        next.send(terminate_line(session)).await;
        let _ = browser.close().await;
        device.stop().await;
    });
}
