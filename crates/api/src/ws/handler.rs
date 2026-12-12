// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use axum::{
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    response::Response,
};
use bson::oid::ObjectId;
use futures::{Stream, StreamExt};
use roomler_core::ws::budget::{
    Admit, Ended, Permit, PersonPolicy, ReplacedLong, SEAT_ENDED_CODE, SEAT_ENDED_REASON,
    SEAT_ENDED_TYPE,
};
use roomler_core::ws::writer::{self, Queued, WriteEnd, WsSender};
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::state::AppState;

// FR-69 P7b — what every upgrade shares moved to core: the query shape, the affinity
// check and the "say why, then close" refusal, re-exported so paths here read as before.
pub use roomler_core::ws::upgrade::{WsParams, send_goodbye_and_close, tid_matches_claim};
use roomler_core::ws::upgrade::{native_credential, page_named, with_challenge};

pub async fn ws_upgrade(
    State(state): State<AppState>,
    Query(params): Query<WsParams>,
    // Wave 2 — the User-Agent and forwarded-for header are read HERE,
    // at the only point where they exist. The UA yields a browser
    // family; the IP resolves to a country and is then dropped (see
    // `user_analytics`) — neither the address nor the raw UA is stored.
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    match params.role.as_deref() {
        // Native clients. No cookie jar: the credential is `Authorization: Bearer` from
        // 0.4.210 or `?token=` from older ones, a Bearer header deciding (#3656) — and a
        // cookie accepted for these roles would let a logged-in browser open an AGENT socket.
        // FR-69 P7b — the upgrades are their owners': the agent socket is
        // fleet's, the tunnel-client socket is network's. The host keeps the
        // `/ws` route and this role gate; a role whose module is not mounted
        // is refused with 503 rather than silently dropped.
        Some("agent") => match native_credential(&headers, params.token) {
            Some(t) => with_challenge(state.modules.agent_upgrade(t, params.tid, ws).await, true),
            None => with_challenge(unauthorized("role=agent: no credential"), false),
        },
        Some("tunnel-client") => match native_credential(&headers, params.token) {
            Some(t) => with_challenge(state.modules.tunnel_client_upgrade(t, params.tid, ws), true),
            None => with_challenge(unauthorized("tunnel-client role: no credential"), false),
        },
        _ => {
            // Browser. Prefer the query token while older bundles are still
            // cached and still sending it; otherwise the session cookie.
            match params.token {
                Some(t) => ws_upgrade_user(state, t, params.tid, params.page, headers, ws).await,
                None => {
                    let Some(t) = session_cookie(&headers) else {
                        return unauthorized("no session");
                    };
                    // ⚠️ A cookie is AMBIENT: the browser attaches it to a
                    // handshake the page never had to prove it could obtain.
                    // A WebSocket upgrade is not subject to CORS, so any page
                    // on the internet may open a socket here — meaning that
                    // once a cookie is accepted, "who is asking" has to be
                    // answered by the request rather than by the credential.
                    //
                    // `SameSite=Lax` already keeps the cookie off a
                    // cross-site handshake, so this is the second lock, not
                    // the only one. It applies ONLY to the cookie path: a
                    // query token is a credential the caller had to get hold
                    // of first, and native clients send no Origin at all.
                    if !origin_is_ours(&state, &headers) {
                        return forbidden("origin not permitted for cookie auth");
                    }
                    ws_upgrade_user(state, t, params.tid, params.page, headers, ws).await
                }
            }
        }
    }
}

fn unauthorized(why: &str) -> Response {
    debug!(reason = %why, "ws upgrade refused");
    Response::builder()
        .status(401)
        .body("Unauthorized".into())
        .unwrap()
}

fn forbidden(why: &str) -> Response {
    // The reason stays server-side: it names our own configuration.
    debug!(reason = %why, "ws upgrade refused");
    Response::builder()
        .status(403)
        .body("Forbidden".into())
        .unwrap()
}

/// FR-162 P2 — the answer to a dial that names no page while its person is
/// at the ceiling of pages: no upgrade, and nothing held for it. A page that
/// names itself is never answered so.
fn at_the_ceiling() -> Response {
    debug!(
        "ws upgrade answered: its person is at the ceiling of pages, and the dial names no page"
    );
    Response::builder()
        .status(429)
        .body("Too many pages".into())
        .unwrap()
}

/// FR-162 P2 — the line a page reads when its seat is ended at the ceiling.
fn seat_ended_line() -> serde_json::Value {
    serde_json::json!({ "type": SEAT_ENDED_TYPE })
}

/// How long a page that is told has to answer the close frame with its own
/// ([`tell_page`]): what a goodbye's two frames have to go out, in core.
const TOLD_WITHIN: Duration = Duration::from_secs(5);

/// The `access_token` session cookie, if the browser sent one.
fn session_cookie(headers: &axum::http::HeaderMap) -> Option<String> {
    crate::cookies::get(headers, "access_token")
}

/// Is this handshake coming from a page we serve?
///
/// A browser ALWAYS sends `Origin` on a WebSocket handshake, so an absent one
/// means the caller is not a browser — and a non-browser presenting a browser
/// session cookie is not a case worth accommodating. Refuse.
fn origin_is_ours(state: &AppState, headers: &axum::http::HeaderMap) -> bool {
    let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let policy = crate::origin::policy_from_settings(&state.settings);
    crate::origin::is_trusted(&policy, origin)
}

async fn ws_upgrade_user(
    state: AppState,
    token: String,
    tid: Option<String>,
    page: Option<String>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let claims = match state.auth.verify_access_token(&token) {
        Ok(c) => c,
        Err(_) => {
            return Response::builder()
                .status(401)
                .body("Unauthorized".into())
                .unwrap();
        }
    };

    let user_id = match ObjectId::parse_str(&claims.sub) {
        Ok(id) => id,
        Err(_) => {
            return Response::builder()
                .status(400)
                .body("Invalid user ID".into())
                .unwrap();
        }
    };

    // S6 — user JWTs carry no tenant claim, so a present `tid` is
    // validated against `tenant_members`. Rejecting a non-member claim
    // matters: `tid` is attacker-choosable in the URL, and accepting an
    // arbitrary value would let a user steer their affinity onto any
    // tenant's pod (harmless for data access — every route re-checks
    // membership — but it would poison the co-location guarantee).
    if let Some(t) = &tid {
        let tenant_ok = match ObjectId::parse_str(t) {
            Ok(tenant_oid) => state
                .tenants
                .is_member(tenant_oid, user_id)
                .await
                .unwrap_or(false),
            Err(_) => false,
        };
        if !tenant_ok {
            return Response::builder()
                .status(403)
                .body("Not a member of the claimed tenant".into())
                .unwrap();
        }
    }

    let username = claims.username.clone();

    // Wave 2 — analytics identity, resolved before the upgrade consumes
    // the headers. `client_ip_from_headers` applies the same trusted-hop
    // rule the rate limiter uses, so a client-forged XFF can't move
    // itself to another country.
    let ua = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let ip = crate::middleware::client_ip::client_ip_from_headers(
        &headers,
        state.settings.app.rate_limit_trusted_hops,
    );
    let analytics_tenant = tid.as_deref().and_then(|t| ObjectId::parse_str(t).ok());
    // FR-162 — counted from here to the end of the socket's task. A person's
    // socket has no hello to wait for: it carries work from its first frame.
    // Taken after every refusal above, and dropped with the closure below by
    // an upgrade that never completes.
    // P2 — it is counted by its page's seat. A page's own next socket is let
    // in at any count, and at the ceiling only a dial that names no page is
    // answered here, with no upgrade.
    let policy = PersonPolicy {
        seats_at_most: state.settings.ws.person_seats_at_most(),
    };
    let permit =
        match state
            .socket_budget
            .admit_person(user_id, page_named(page.as_deref()), policy)
        {
            Admit::In(permit) => permit,
            Admit::Answered => return at_the_ceiling(),
        };

    ws.max_message_size(crate::ws::MAX_WS_MESSAGE_BYTES)
        .max_frame_size(crate::ws::MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            // Named, so the task owns it to its end: a capture the body never
            // names is not moved in at all.
            let permit = permit;
            // FR-162 P2 — a socket the budget ended ahead of its task. A page
            // that is told reads the line and the close code as its socket's
            // first frames, with no `connected` ahead of them, so the dial
            // sets nothing off on the page. Nothing is registered for either.
            match permit.as_ref().and_then(Permit::end) {
                Some(Ended::Told) => {
                    debug!(?user_id, "a page is told ahead of its connection: its person is at the ceiling of pages");
                    send_goodbye_and_close(
                        socket,
                        &seat_ended_line(),
                        SEAT_ENDED_CODE,
                        SEAT_ENDED_REASON,
                    )
                    .await;
                    return;
                }
                Some(Ended::Dropped) => return,
                None => {}
            }
            let session =
                crate::user_analytics::open_session(&state, user_id, analytics_tenant, &ua, ip)
                    .await;
            handle_socket(socket, state.clone(), user_id, username, tid, permit.as_ref()).await;
            if let Some(id) = session {
                crate::user_analytics::close_session(&state, id).await;
            }
        })
}

async fn handle_socket(
    socket: WebSocket,
    state: AppState,
    user_id: ObjectId,
    username: String,
    // PR-1 rehome — the (validated) affinity key this conn dialed with,
    // kept for the cross-pod direction rule. None = key-less dial that
    // hashed on client IP.
    dialed_tid: Option<String>,
    // FR-162 — the socket's place in the pod's table, which its task owns.
    permit: Option<&Permit>,
) {
    let connection_id = Uuid::new_v4().to_string();
    // FR-162 P2 — named in the table ahead of the `connected` frame that
    // tells the page its id, so a call or a session the page starts on this
    // connection finds it there.
    if let Some(permit) = permit {
        permit.connection(&connection_id);
    }
    let seat = seat_end(permit, state.socket_budget.replaced_for());
    let conn_established_ms = bson::DateTime::now().timestamp_millis();
    info!(?user_id, %connection_id, "WebSocket connected");

    // #4657 — the socket's one writer owns its sink, behind the connection's
    // bounded queue: a delivery puts its message on the queue through
    // `sender` and returns, and the writer sends it, each write within the
    // send deadline. #4600 — the writer pings the client every period, and
    // `serve` ends a connection that has delivered no frame for three.
    let (sink, frames) = socket.split();
    let (ping_every, rx_deadline) = writer::keepalive(&state.settings.rc);
    let send_deadline = writer::send_deadline(&state.settings.rc);
    let (sender, queue) = WsSender::new();

    {
        // `connection_id` lets the client scope its call sessions to this
        // exact WS connection (call/join + call/leave bodies) — the id is
        // minted per socket, so consumers must re-read it after any redial.
        // #4657 — queued before the connection joins `WsStorage`, so it is
        // the socket's first frame.
        let msg = serde_json::json!({
            "type": "connected",
            "user_id": user_id.to_hex(),
            "connection_id": connection_id,
        });
        let _ = sender.send(Message::text(serde_json::to_string(&msg).unwrap()));
    }
    let writer = tokio::spawn(writer::write_side(
        sink,
        queue,
        Some(ping_every),
        writer::SendDeadline::fixed(send_deadline),
    ));

    state
        .ws_storage
        .add(user_id, connection_id.clone(), sender.clone());

    // S6 — mirror into the cross-pod online registry (advisory; the 30 s
    // heartbeat in main.rs re-asserts it and the 90 s TTL self-heals).
    if let Some(pubsub) = &state.redis_pubsub
        && let Err(e) = pubsub.online_add(&user_id.to_hex()).await
    {
        tracing::debug!("online-registry add failed: {e}");
    }

    // Register this tab with the remote-control Hub so `rc:*` replies find us.
    // Each browser tab gets its own controller tx; the Hub routes by tx, not
    // by user id, so multiple tabs don't cross signals. FR-69 P7b — the Hub
    // is the fleet module's; a pod without it has no controller plane, and
    // the tab's `rc:*` frames fall through unhandled.
    let rc = state.modules.register_controller(user_id, sender.clone());

    // Resolve a human-friendly display name for this controller once per
    // connection. It's the identity shown to the viewee — the "Being
    // viewed by" overlay caption + its initials avatar — and in owner
    // approval notifications. The JWT only carries the login username, so
    // look up the profile's display_name here, falling back to the
    // username when it's unset.
    let controller_display = match state.users.base.find_by_id(user_id).await {
        Ok(u) if !u.display_name.trim().is_empty() => u.display_name,
        _ => username,
    };

    let conn = UserConn {
        state,
        user_id,
        connection_id,
        controller_display,
        rc,
        dialed_tid,
        conn_established_ms,
        sender: sender.clone(),
        send_deadline,
        rx_deadline,
    };
    serve(
        frames,
        writer,
        &sender,
        rx_deadline,
        seat,
        TOLD_WITHIN,
        conn,
    )
    .await;
}

/// FR-162 P2 — resolves when the socket budget ends this socket, with what
/// the end asks of its task. At the ceiling its seat ends and its page is
/// told ([`Ended::Told`]). As a socket its page replaced, it is left
/// `replaced_for` from then, and dropped with nothing written if the budget
/// ends it there ([`Ended::Dropped`]). A call or a session on it keeps it
/// past that time, and the budget is asked again once none runs on it.
/// Never, for a socket the budget does not end: with no permit, and wherever
/// a person's seats are only counted.
async fn seat_end(permit: Option<&Permit>, replaced_for: Duration) -> Ended {
    let Some(permit) = permit else {
        return std::future::pending().await;
    };
    let replaced_long = async {
        permit.replaced().await;
        tokio::time::sleep(replaced_for).await;
        loop {
            match permit.replaced_long() {
                ReplacedLong::Ends => break,
                // Counted, and it stays.
                ReplacedLong::Stays => std::future::pending::<()>().await,
                // A call or a session runs on it. Its time is up already, so
                // it is asked again as soon as none does.
                ReplacedLong::Carries => permit.unmarked().await,
            }
        }
    };
    tokio::select! {
        () = permit.ended() => {}
        () = replaced_long => {}
    }
    permit.end().unwrap_or(Ended::Dropped)
}

/// Why a user connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    /// The client closed the socket, or its stream ended.
    Closed,
    /// A read from the socket failed.
    Failed(String),
    /// #4600 — the client delivered no frame within the receive deadline: a
    /// lost link.
    Silent,
    /// #4657 — the connection's writer ended: a write failed or did not
    /// complete within the send deadline, or a delivery found the queue full
    /// (each a lost link), or the server ended it. `None` if it panicked.
    Writer(Option<WriteEnd>),
    /// FR-162 P2 — the socket budget ended it: its seat at the ceiling, with
    /// its page told, or a socket its page had replaced, with nothing
    /// written.
    Budget(Ended),
}

/// What [`serve`] drives: a connection's handling of the client's text
/// frames, and its cleanup.
trait Conn {
    /// Handle one text frame from the client.
    fn text(&self, text: &str) -> impl Future<Output = ()> + Send;
    /// The connection has ended, for `end`: release what it holds. [`serve`]
    /// runs it once, after the writer has ended and the read half has gone.
    fn close(self, end: End) -> impl Future<Output = ()> + Send;
}

/// #4657, #4600 — a user connection's read loop. It hands each of the
/// client's text frames to `conn`; the WebSocket library answers a Ping
/// (#4692). It ends at the client's Close or the stream's end, at a failed
/// read, at the writer's end, or once `rx_deadline` passes with no frame from
/// the client. Every end then ends the writer, unless the writer's end was
/// the end, drops the read half and runs `conn.close` once.
///
/// From an end to the cleanup: the loop sees the writer's end and the
/// receive deadline at once, or once the text frame in hand has been handled;
/// after any other end, the writer ends within `WRITER_ENDS_WITHIN` (1 s), and
/// is aborted past it. So a full queue reaches the cleanup within one frame's
/// handling; a write that does not complete, within the send deadline (30 s)
/// of its start and one frame's handling; a client that has gone, within the
/// receive deadline (90 s) of its last frame, one frame's handling and 1 s.
///
/// FR-162 P2 — it ends too when `seat` resolves: the socket budget ended
/// this socket ([`seat_end`]). A page that is told gets its line and its
/// close frame first, and `told_within` to answer ([`tell_page`]). A socket
/// its page replaced is dropped with nothing written.
async fn serve<F, S, C>(
    mut frames: F,
    mut writer: JoinHandle<WriteEnd>,
    sender: &WsSender,
    rx_deadline: Duration,
    seat: S,
    told_within: Duration,
    conn: C,
) where
    F: Stream<Item = Result<Message, axum::Error>> + Unpin,
    S: Future<Output = Ended>,
    C: Conn,
{
    let silence = tokio::time::sleep(rx_deadline);
    tokio::pin!(silence);
    tokio::pin!(seat);
    let end = loop {
        let frame = tokio::select! {
            // The writer's end first: a write that failed or did not complete
            // within the send deadline, a full queue, the server's end. Then
            // the budget's end, ahead of the frames: a socket it ended
            // handles nothing more. Then the frames; the receive deadline
            // last, as a frame that has arrived proves the client however
            // late the loop reads it.
            biased;
            ended = &mut writer => break End::Writer(ended.ok()),
            ended = &mut seat => break End::Budget(ended),
            frame = frames.next() => {
                // Every frame resets the deadline before it is matched: a
                // message, the client's own Ping, its Pong to the server's.
                silence
                    .as_mut()
                    .reset(tokio::time::Instant::now() + rx_deadline);
                frame
            }
            () = &mut silence => break End::Silent,
        };
        match frame {
            Some(Ok(Message::Text(text))) => conn.text(&text).await,
            // The WebSocket library's own Pong answers the Ping. A Pong that
            // the loop wrote would be a second one.
            Some(Ok(Message::Ping(_))) => {}
            Some(Ok(Message::Close(_))) | None => break End::Closed,
            Some(Err(e)) => break End::Failed(e.to_string()),
            Some(Ok(_)) => {}
        }
    };
    let mut writer_ended = matches!(end, End::Writer(_));
    if end == End::Budget(Ended::Told) {
        writer_ended = tell_page(&mut frames, &mut writer, sender, told_within).await;
    }
    if !writer_ended {
        writer::end_writer(sender, writer).await;
    }
    drop(frames);
    conn.close(end).await;
}

/// FR-162 P2 — tell a page that its seat is ended: the line, then the close
/// frame with the code of its own, on the connection's queue behind what it
/// holds. A page answers a close frame with its own, and that is this
/// socket's end. Until then its frames are read and dropped: the connection
/// handles nothing more. Past `within` the socket is dropped as any ended
/// one is. `true` if the writer ended on the way, so that nothing waits for
/// it again.
async fn tell_page<F>(
    frames: &mut F,
    writer: &mut JoinHandle<WriteEnd>,
    sender: &WsSender,
    within: Duration,
) -> bool
where
    F: Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    let line = Message::text(seat_ended_line().to_string());
    let close = Message::Close(Some(CloseFrame {
        code: SEAT_ENDED_CODE,
        reason: SEAT_ENDED_REASON.into(),
    }));
    for frame in [line, close] {
        if sender.send(frame) != Queued::Yes {
            return false;
        }
    }
    let answered = async {
        loop {
            tokio::select! {
                // The writer's end first, as in `serve`: a frame queued
                // behind the close frame fails its write.
                biased;
                _ = &mut *writer => return true,
                frame = frames.next() => match frame {
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return false,
                    Some(Ok(_)) => {}
                },
            }
        }
    };
    tokio::time::timeout(within, answered)
        .await
        .unwrap_or(false)
}

/// The user socket's side of [`serve`]: its text frames go to
/// [`handle_client_message`], and its cleanup is the connection's own.
struct UserConn {
    state: AppState,
    user_id: ObjectId,
    connection_id: String,
    /// The name the viewee's overlay and the owner's approval show for this
    /// controller.
    controller_display: String,
    /// The tab's Hub registration, when fleet is mounted.
    rc: Option<crate::compose::ControllerRegistration>,
    dialed_tid: Option<String>,
    conn_established_ms: i64,
    /// The connection's handle, as `WsStorage` holds it.
    sender: WsSender,
    /// Each write's deadline, for the log line of a write that misses it.
    send_deadline: Duration,
    /// The receive deadline, for the log line of a socket that reaches it.
    rx_deadline: Duration,
}

impl Conn for UserConn {
    async fn text(&self, text: &str) {
        handle_client_message(
            &self.state,
            &self.user_id,
            &self.connection_id,
            &self.controller_display,
            self.rc.as_ref().map(|(tx, _)| tx),
            text,
            self.dialed_tid.as_deref(),
            self.conn_established_ms,
        )
        .await;
    }

    async fn close(self, end: End) {
        let UserConn {
            state,
            user_id,
            connection_id,
            rc,
            dialed_tid,
            sender,
            send_deadline,
            rx_deadline,
            ..
        } = self;
        match &end {
            End::Closed => {}
            End::Failed(e) => warn!(?user_id, %connection_id, %e, "WebSocket error"),
            End::Silent => info!(
                ?user_id, %connection_id, silent_s = rx_deadline.as_secs(),
                "the user WS delivered no frame within its receive deadline; ending it as a lost link"
            ),
            End::Writer(Some(WriteEnd::Lost { timed_out })) => info!(
                ?user_id, %connection_id, timed_out, deadline_s = send_deadline.as_secs(),
                "a write to the user WS failed or missed its send deadline; ending it as a lost link"
            ),
            End::Writer(Some(WriteEnd::Full)) => info!(
                ?user_id, %connection_id,
                "the user WS's queue is full; ending it as a lost link"
            ),
            End::Writer(ended) => {
                debug!(?user_id, %connection_id, ?ended, "user WS write side ended")
            }
            // FR-162 P2 — at debug: the table has said and counted it, at
            // the 1st, 2nd, 4th... time in an hour for its person.
            End::Budget(ended) => {
                debug!(?user_id, %connection_id, ?ended, "the socket budget ended the user WS")
            }
        }

        // Cleanup
        state.modules.unregister_controller(user_id, rc.as_ref());
        // PR-2 — this conn may have rc sessions proxied on OTHER pods: tell
        // each owner (fire-and-forget; the relay's janitor sweep is the
        // belt), mirroring the C-4 media leave-forwarding below. The `remote`
        // module's (FR-69 P6); a no-op when it is not mounted.
        state.modules.remote_conn_closed(&connection_id);
        state.ws_storage.remove(&user_id, &connection_id, &sender);

        // S6 — drop this pod's online-registry claim once the user's LAST
        // local connection is gone (other pods' claims are theirs to clear).
        if !state.ws_storage.is_connected(&user_id)
            && let Some(pubsub) = &state.redis_pubsub
            && let Err(e) = pubsub.online_remove(&user_id.to_hex()).await
        {
            tracing::debug!("online-registry remove failed: {e}");
        }

        // FR-69 P4 — the modules' per-connection state: conference drops this
        // connection's transports (local, or at the owning pod) and closes its
        // call session — a leave the client never sent.
        let ctx = roomler_core::WsCtx {
            connection_id: connection_id.clone(),
            role: roomler_core::Role::User,
            principal: user_id,
            tenant_id: dialed_tid
                .as_deref()
                .and_then(|t| ObjectId::parse_str(t).ok()),
        };
        state.modules.ws_closed(&ctx).await;

        info!(?user_id, %connection_id, "WebSocket disconnected");
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_client_message(
    state: &AppState,
    user_id: &ObjectId,
    connection_id: &str,
    username: &str,
    rc_controller_tx: Option<&roomler_ai_remote_control::session::ClientTx>,
    text: &str,
    dialed_tid: Option<&str>,
    conn_established_ms: i64,
) {
    // Remote-control messages use a `t` discriminator prefixed with "rc:".
    // Peek at the raw JSON before full parse so we don't pay the cost on
    // every media/presence message. The frame is the `remote` module's
    // (FR-69 P6): its authz gate + dispatch run there, with this
    // connection's Hub-registered sender; `false` = not an rc:* frame, or
    // no `remote` module mounted — either way the arms below get it. No
    // sender (no fleet module) = no controller plane at all.
    if text.contains("\"rc:")
        && let Some(tx) = rc_controller_tx
        && state
            .modules
            .remote_controller_frame(
                *user_id,
                username,
                tx,
                text,
                dialed_tid,
                conn_established_ms,
                connection_id,
            )
            .await
    {
        return;
    }

    let parsed: serde_json::Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return,
    };

    let msg_type = parsed.get("type").and_then(|t| t.as_str()).unwrap_or("");

    // #4402 — TRACE, as its sibling "WS message queued": one line per message.
    tracing::trace!(?user_id, %connection_id, msg_type, "WS message received");

    match msg_type {
        "ping" => {
            let pong = serde_json::json!({ "type": "pong" });
            super::dispatcher::send_to_user(&state.ws_storage, user_id, &pong).await;
        }
        _ => {
            // FR-69 — a module's namespace (`typing:*` is chat's). The host
            // knows the socket; the module knows the message.
            if let Some(handler) = state.modules.ws_handler(roomler_core::Role::User, msg_type) {
                let ctx = roomler_core::WsCtx {
                    connection_id: connection_id.to_string(),
                    role: roomler_core::Role::User,
                    principal: *user_id,
                    tenant_id: dialed_tid.and_then(|t| ObjectId::parse_str(t).ok()),
                };
                if let Err(e) = handler.handle(&ctx, parsed.clone()).await {
                    debug!(?user_id, msg_type, %e, "module WS handler failed");
                }
            } else {
                debug!(?user_id, msg_type, "Unknown WS message type");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue, header::COOKIE};

    fn with_cookie(raw: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(COOKIE, HeaderValue::from_str(raw).unwrap());
        h
    }

    #[test]
    fn reads_the_session_cookie_among_others() {
        // Real browsers send several; the session must be found wherever it
        // sits, and a cookie whose name merely ENDS with ours must not match.
        assert_eq!(
            session_cookie(&with_cookie("access_token=abc.def.ghi")).as_deref(),
            Some("abc.def.ghi")
        );
        assert_eq!(
            session_cookie(&with_cookie("theme=dark; access_token=t0k; lang=en")).as_deref(),
            Some("t0k")
        );
        assert_eq!(
            session_cookie(&with_cookie("other_access_token=nope")),
            None,
            "a different cookie ending in our name must not be picked up"
        );
    }

    #[test]
    fn no_cookie_header_and_an_empty_value_both_yield_none() {
        assert_eq!(session_cookie(&HeaderMap::new()), None);
        assert_eq!(session_cookie(&with_cookie("access_token=")), None);
        assert_eq!(session_cookie(&with_cookie("theme=dark")), None);
    }

    /// FR-133 P2e: a native client that asks for `role=agent` with no
    /// credential reads why in the 401 body, which names the wire role as the
    /// caller spelled it (`role=agent`, an identity) rather than an "agent
    /// role". The daemon reads the status and the challenge, never the body.
    /// Read from the source: docs anchor this file's lines.
    #[test]
    fn the_device_role_refusal_names_the_wire_role() {
        let src = include_str!("handler.rs");
        let code = &src[..src.find("#[cfg(test)]").expect("the tests module")];
        assert!(code.contains("unauthorized(\"role=agent: no credential\")"));
        assert!(!code.contains("agent role: no credential"));
    }

    // ── #4657, #4600: the read loop ─────────────────────────────────────────

    use roomler_core::ws::writer::{
        Queued, USER_SOCKET_QUEUE_BYTES, USER_SOCKET_SILENT_PERIODS, WRITER_ENDS_WITHIN,
    };
    use std::sync::{Arc, Mutex};
    use tokio::time::{Instant, timeout};

    type Frames = futures::channel::mpsc::UnboundedReceiver<Result<Message, axum::Error>>;
    type Client = futures::channel::mpsc::UnboundedSender<Result<Message, axum::Error>>;

    /// The Ping period the cells below run; the receive deadline is three.
    const PERIOD: Duration = Duration::from_millis(100);
    /// The send deadline the cells below run.
    const BOUND: Duration = Duration::from_millis(200);
    /// What a cell allows the runtime on top of a bound.
    const SLACK: Duration = Duration::from_secs(1);
    /// A period or a deadline no cell reaches.
    const HOUR: Duration = Duration::from_secs(3600);

    /// The same send deadline for every frame, as the user socket runs.
    fn fixed(deadline: Duration) -> writer::SendDeadline {
        writer::SendDeadline::fixed(deadline)
    }

    /// A sink whose writes never complete.
    struct NeverWrites;

    impl futures::Sink<Message> for NeverWrites {
        type Error = std::convert::Infallible;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn start_send(self: std::pin::Pin<&mut Self>, _: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }
    }

    /// What a [`Recorded`] connection saw.
    #[derive(Default)]
    struct Log {
        /// The text frames it handled, in order.
        texts: Vec<String>,
        /// Each end it was closed with, and what a message handed to the
        /// connection then became.
        closes: Vec<(End, Queued)>,
    }

    /// A connection that records what it handles and how it ends.
    struct Recorded {
        sender: WsSender,
        log: Arc<Mutex<Log>>,
    }

    impl Conn for Recorded {
        async fn text(&self, text: &str) {
            self.log.lock().unwrap().texts.push(text.to_owned());
        }

        async fn close(self, end: End) {
            let after = self.sender.send(Message::text("after the end"));
            self.log.lock().unwrap().closes.push((end, after));
        }
    }

    /// [`serve`] over `frames` and `writer`, spawned, with a [`Recorded`]
    /// connection that writes to `log`.
    fn spawn_serve(
        frames: Frames,
        writer: JoinHandle<WriteEnd>,
        sender: &WsSender,
        rx_deadline: Duration,
        log: &Arc<Mutex<Log>>,
    ) -> JoinHandle<()> {
        let conn = Recorded {
            sender: sender.clone(),
            log: log.clone(),
        };
        let sender = sender.clone();
        tokio::spawn(async move {
            serve(
                frames,
                writer,
                &sender,
                rx_deadline,
                std::future::pending(),
                HOUR,
                conn,
            )
            .await
        })
    }

    /// One connection under [`serve`], spawned, whose writer's sink takes
    /// every write.
    struct Served {
        /// The client's side of the frames.
        client: Client,
        /// What the writer wrote.
        written: futures::channel::mpsc::UnboundedReceiver<Message>,
        sender: WsSender,
        log: Arc<Mutex<Log>>,
        task: JoinHandle<()>,
    }

    impl Served {
        /// A Ping every `period`, and a receive deadline of three.
        fn healthy(period: Duration) -> Self {
            let (sink, written) = futures::channel::mpsc::unbounded();
            let (sender, queue) = WsSender::new();
            let writer = tokio::spawn(writer::write_side(sink, queue, Some(period), fixed(HOUR)));
            let (client, frames) = futures::channel::mpsc::unbounded();
            let log = Arc::new(Mutex::new(Log::default()));
            let rx_deadline = period * USER_SOCKET_SILENT_PERIODS;
            let task = spawn_serve(frames, writer, &sender, rx_deadline, &log);
            Self {
                client,
                written,
                sender,
                log,
                task,
            }
        }

        fn closes(&self) -> Vec<(End, Queued)> {
            self.log.lock().unwrap().closes.clone()
        }
    }

    /// A client that sends nothing: its connection ends at the receive
    /// deadline, three periods in, with the server's Ping each period
    /// meanwhile.
    #[tokio::test]
    async fn the_receive_deadline_ends_a_silent_connection_within_three_periods() {
        let deadline = PERIOD * USER_SOCKET_SILENT_PERIODS;
        let started = Instant::now();
        let mut served = Served::healthy(PERIOD);

        timeout(deadline + SLACK, &mut served.task)
            .await
            .expect("the connection ends within the receive deadline")
            .unwrap();

        assert!(
            started.elapsed() >= deadline,
            "it ended {:?} in",
            started.elapsed()
        );
        assert_eq!(served.closes(), vec![(End::Silent, Queued::Ended)]);
        let written: Vec<Message> = timeout(SLACK, (&mut served.written).collect())
            .await
            .expect("the writer has ended");
        let pings = written
            .iter()
            .filter(|m| matches!(m, Message::Ping(_)))
            .count();
        assert!(pings >= 2, "a Ping each period: {written:?}");
    }

    /// Frames of every kind, each half a receive deadline after the last, for
    /// six deadlines: the connection stays, and handles each text frame. Once
    /// they stop, it ends at the deadline.
    #[tokio::test]
    async fn any_frame_resets_the_receive_deadline() {
        let deadline = PERIOD * USER_SOCKET_SILENT_PERIODS;
        let mut served = Served::healthy(PERIOD);
        let kinds = [
            Message::Pong(Vec::new().into()),
            Message::text("{}"),
            Message::Ping(b"p".to_vec().into()),
            Message::Binary(vec![1].into()),
        ];
        let started = Instant::now();
        let mut sent = 0;
        let mut last = Instant::now();
        while started.elapsed() < 6 * deadline {
            let frame = kinds[sent % kinds.len()].clone();
            served.client.unbounded_send(Ok(frame)).unwrap();
            last = Instant::now();
            sent += 1;
            tokio::time::sleep(deadline / 2).await;
        }
        assert!(
            !served.task.is_finished(),
            "a client that sends a frame every half deadline stays"
        );

        timeout(deadline + SLACK, &mut served.task)
            .await
            .expect("once the frames stop, the connection ends at the deadline")
            .unwrap();

        assert!(
            last.elapsed() >= deadline,
            "it ended {:?} after the last frame",
            last.elapsed()
        );
        assert_eq!(served.closes(), vec![(End::Silent, Queued::Ended)]);
        let texts = (0..sent).filter(|n| n % kinds.len() == 1).count();
        assert_eq!(served.log.lock().unwrap().texts.len(), texts);
    }

    /// A client's Ping puts nothing on the queue: the WebSocket library's own
    /// Pong answers it. Once the loop has handled the Ping and the text frame
    /// after it, the next message queued is the first one written.
    #[tokio::test]
    async fn a_clients_ping_puts_nothing_on_the_queue() {
        let mut served = Served::healthy(HOUR);

        let ping = Message::Ping(b"abc".to_vec().into());
        served.client.unbounded_send(Ok(ping)).unwrap();
        served
            .client
            .unbounded_send(Ok(Message::text("{}")))
            .unwrap();
        // The loop handles the frames in order: once it has the text, it has
        // handled the Ping.
        timeout(SLACK, async {
            while served.log.lock().unwrap().texts.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the loop handles the text frame");
        assert_eq!(served.sender.send(Message::text("next")), Queued::Yes);

        let frame = timeout(SLACK, served.written.next())
            .await
            .expect("a frame is written")
            .expect("the writer runs");
        assert_eq!(frame, Message::text("next"));
        served.task.abort();
    }

    /// A write that does not complete within the send deadline ends the
    /// connection through the cleanup, while the client is still there.
    #[tokio::test]
    async fn a_write_that_does_not_complete_ends_the_connection_through_the_cleanup() {
        let (sender, queue) = WsSender::new();
        let writer = tokio::spawn(writer::write_side(
            NeverWrites,
            queue,
            Some(HOUR),
            fixed(BOUND),
        ));
        let (_client, frames) = futures::channel::mpsc::unbounded();
        let log = Arc::new(Mutex::new(Log::default()));
        let started = Instant::now();
        let task = spawn_serve(frames, writer, &sender, HOUR, &log);
        assert_eq!(sender.send(Message::text("{}")), Queued::Yes);

        timeout(BOUND + SLACK, task)
            .await
            .expect("the connection ends at the writer's end")
            .unwrap();

        assert!(started.elapsed() >= BOUND, "the write had its deadline");
        let lost = End::Writer(Some(WriteEnd::Lost { timed_out: true }));
        assert_eq!(log.lock().unwrap().closes, vec![(lost, Queued::Ended)]);
    }

    /// A delivery that finds the queue full ends the connection through the
    /// cleanup, at once, while the client is still there.
    #[tokio::test]
    async fn a_full_queue_ends_the_connection_through_the_cleanup() {
        let (sender, queue) = WsSender::with_limits(2, USER_SOCKET_QUEUE_BYTES);
        let writer = tokio::spawn(writer::write_side(
            NeverWrites,
            queue,
            Some(HOUR),
            fixed(HOUR),
        ));
        let (_client, frames) = futures::channel::mpsc::unbounded();
        let log = Arc::new(Mutex::new(Log::default()));
        let task = spawn_serve(frames, writer, &sender, HOUR, &log);

        // The writer holds the first message it takes, and two more fill the
        // queue.
        let mut queued = Vec::new();
        for n in 0..4 {
            queued.push(sender.send(Message::text(format!("{n}"))));
            if queued.last() != Some(&Queued::Yes) {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(queued.last(), Some(&Queued::Full), "{queued:?}");

        timeout(SLACK, task)
            .await
            .expect("the connection ends at once")
            .unwrap();
        let full = End::Writer(Some(WriteEnd::Full));
        assert_eq!(log.lock().unwrap().closes, vec![(full, Queued::Ended)]);
    }

    /// The client's Close, a failed read, the stream's end and the server's
    /// end each run the cleanup once, with the writer ended: a message handed
    /// to the connection then is not queued.
    #[tokio::test]
    async fn every_end_runs_the_cleanup_once_with_the_writer_ended() {
        let ends = [
            End::Closed,
            End::Failed("reset".into()),
            End::Closed,
            End::Writer(Some(WriteEnd::Ended)),
        ];
        for (case, want) in ends.into_iter().enumerate() {
            let mut served = Served::healthy(HOUR);
            match case {
                0 => served
                    .client
                    .unbounded_send(Ok(Message::Close(None)))
                    .unwrap(),
                1 => {
                    let failed = axum::Error::new(std::io::Error::other("reset"));
                    served.client.unbounded_send(Err(failed)).unwrap();
                }
                2 => served.client.close_channel(),
                _ => served.sender.end(),
            }

            timeout(WRITER_ENDS_WITHIN + SLACK, &mut served.task)
                .await
                .unwrap_or_else(|_| panic!("case {case}: the connection ends"))
                .unwrap();

            assert_eq!(served.closes(), vec![(want, Queued::Ended)], "case {case}");
        }
    }

    // ── FR-162 P2: the socket budget's end of a person's socket ─────────

    use roomler_core::ws::budget::{Level, Marked, SocketBudget};

    impl Served {
        /// A healthy connection whose socket the budget ends when `seat`
        /// resolves, with `told_within` for a told page's answer.
        fn seated<S>(seat: S, told_within: Duration) -> Self
        where
            S: Future<Output = Ended> + Send + 'static,
        {
            let (sink, written) = futures::channel::mpsc::unbounded();
            let (sender, queue) = WsSender::new();
            let writer = tokio::spawn(writer::write_side(sink, queue, Some(HOUR), fixed(HOUR)));
            let (client, frames) = futures::channel::mpsc::unbounded();
            let log = Arc::new(Mutex::new(Log::default()));
            let conn = Recorded {
                sender: sender.clone(),
                log: log.clone(),
            };
            let task = {
                let sender = sender.clone();
                tokio::spawn(async move {
                    serve(frames, writer, &sender, HOUR, seat, told_within, conn).await
                })
            };
            Self {
                client,
                written,
                sender,
                log,
                task,
            }
        }

        /// The next frame the writer wrote, within the slack.
        async fn wrote(&mut self) -> Option<Message> {
            timeout(SLACK, self.written.next())
                .await
                .expect("the writer wrote nothing")
        }

        /// The line and the close frame of a seat's end are the next two
        /// frames the writer wrote.
        async fn wrote_the_seats_end(&mut self) {
            match self.wrote().await {
                Some(Message::Text(text)) => {
                    let line: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                    assert_eq!(line, serde_json::json!({ "type": "socket:seat_ended" }));
                }
                other => panic!("no line: {other:?}"),
            }
            match self.wrote().await {
                Some(Message::Close(Some(frame))) => {
                    assert_eq!((frame.code, frame.reason.as_str()), (4030, "seat-ended"));
                }
                other => panic!("no close frame after the line: {other:?}"),
            }
        }
    }

    /// A page whose seat ended at the ceiling reads what its connection had
    /// queued, then the line, then the close frame with the code of its own.
    /// From then its frames are read and dropped, and its own Close is the
    /// socket's end.
    #[tokio::test]
    async fn a_page_told_of_its_seats_end_reads_the_line_and_the_close_and_ends_at_its_answer() {
        let (tell, seat) = tokio::sync::oneshot::channel::<Ended>();
        let mut served = Served::seated(async move { seat.await.unwrap() }, HOUR);
        served
            .client
            .unbounded_send(Ok(Message::text("early")))
            .unwrap();
        assert_eq!(served.sender.send(Message::text("queued")), Queued::Yes);
        assert!(matches!(served.wrote().await, Some(Message::Text(t)) if t.as_str() == "queued"));

        tell.send(Ended::Told).unwrap();
        served.wrote_the_seats_end().await;
        assert!(!served.task.is_finished(), "it waits for the page's answer");

        served
            .client
            .unbounded_send(Ok(Message::text("late")))
            .unwrap();
        served
            .client
            .unbounded_send(Ok(Message::Close(None)))
            .unwrap();
        timeout(WRITER_ENDS_WITHIN + SLACK, &mut served.task)
            .await
            .expect("the page's Close ends the socket")
            .unwrap();

        assert_eq!(
            served.closes(),
            vec![(End::Budget(Ended::Told), Queued::Ended)]
        );
        assert_eq!(
            served.log.lock().unwrap().texts,
            vec!["early".to_string()],
            "a frame after the seat's end is handled by no one"
        );
    }

    /// A page that does not answer the close frame is dropped once the bound
    /// has passed, as any ended socket is.
    #[tokio::test]
    async fn a_told_page_that_does_not_answer_is_dropped_within_the_bound() {
        let started = Instant::now();
        let mut served = Served::seated(async { Ended::Told }, BOUND);
        served.wrote_the_seats_end().await;

        timeout(BOUND + WRITER_ENDS_WITHIN + SLACK, &mut served.task)
            .await
            .expect("the bound ends the wait")
            .unwrap();

        assert!(started.elapsed() >= BOUND, "the page had its time");
        assert_eq!(
            served.closes(),
            vec![(End::Budget(Ended::Told), Queued::Ended)]
        );
    }

    /// The writer's end during that wait ends the socket at once, and the
    /// writer is waited for no second time.
    #[tokio::test]
    async fn a_told_pages_socket_ends_at_once_when_its_writer_ends() {
        let mut served = Served::seated(async { Ended::Told }, HOUR);
        served.wrote_the_seats_end().await;
        served.sender.end();

        timeout(SLACK, &mut served.task)
            .await
            .expect("the writer's end ends the wait")
            .unwrap();

        assert_eq!(
            served.closes(),
            vec![(End::Budget(Ended::Told), Queued::Ended)]
        );
    }

    /// A socket the budget drops is written nothing: no line and no close
    /// frame. Its stream ends.
    #[tokio::test]
    async fn a_socket_the_budget_drops_is_written_nothing() {
        let mut served = Served::seated(async { Ended::Dropped }, HOUR);

        timeout(WRITER_ENDS_WITHIN + SLACK, &mut served.task)
            .await
            .expect("the socket ends")
            .unwrap();

        assert_eq!(served.wrote().await, None, "a frame was written to it");
        assert_eq!(
            served.closes(),
            vec![(End::Budget(Ended::Dropped), Queued::Ended)]
        );
    }

    /// A person's socket let in for `page`, against a ceiling of `at_most`.
    fn let_in(budget: &SocketBudget, who: ObjectId, page: &str, at_most: usize) -> Permit {
        match budget.admit_person(who, Some(page), PersonPolicy::seats_at_most(at_most)) {
            Admit::In(Some(permit)) => permit,
            other => panic!("the socket was not let in: {other:?}"),
        }
    }

    /// `socket` hears no end from the budget for 100 ms.
    async fn stays(socket: &Permit, replaced_for: Duration) -> bool {
        timeout(
            Duration::from_millis(100),
            seat_end(Some(socket), replaced_for),
        )
        .await
        .is_err()
    }

    /// A socket with no permit is never ended by the budget.
    #[tokio::test]
    async fn a_socket_with_no_permit_hears_no_end() {
        let never = timeout(Duration::from_millis(100), seat_end(None, Duration::ZERO)).await;
        assert!(never.is_err());
    }

    /// One page more than the ceiling: the seat open longest hears its end
    /// as one whose page is told, and the page let in hears none.
    #[tokio::test]
    async fn at_the_ceiling_the_seat_open_longest_hears_an_end_its_page_is_told_of() {
        let budget = SocketBudget::new(Level::Act);
        let who = ObjectId::new();
        let first = let_in(&budget, who, "first", 1);
        assert!(stays(&first, HOUR).await);
        let second = let_in(&budget, who, "second", 1);

        let ended = timeout(SLACK, seat_end(Some(&first), HOUR))
            .await
            .expect("the seat open longest ends");
        assert_eq!(ended, Ended::Told);
        assert!(stays(&second, HOUR).await, "the page let in stays");
    }

    /// A socket its page replaced is left its time, and then hears an end
    /// that writes nothing. The page's newest socket hears none.
    #[tokio::test]
    async fn a_replaced_socket_hears_an_end_that_writes_nothing_once_its_time_is_up() {
        let budget = SocketBudget::new(Level::Act);
        let who = ObjectId::new();
        let older = let_in(&budget, who, "page", 4);
        assert!(stays(&older, BOUND).await, "nothing replaced it yet");
        let newer = let_in(&budget, who, "page", 4);

        let started = Instant::now();
        let ended = timeout(BOUND + SLACK, seat_end(Some(&older), BOUND))
            .await
            .expect("its time is up");
        assert_eq!(ended, Ended::Dropped);
        assert!(started.elapsed() >= BOUND, "it had its time");
        assert!(stays(&newer, BOUND).await, "the page's newest socket stays");
    }

    /// A socket its page replaced, with a call or a session on it, hears no
    /// end at its time. Once nothing runs on it, it is asked again and hears
    /// an end that writes nothing.
    #[tokio::test]
    async fn a_replaced_socket_with_a_call_on_it_stays_past_its_time_and_ends_once_the_call_goes() {
        let budget = SocketBudget::new(Level::Act);
        let who = ObjectId::new();
        let older = let_in(&budget, who, "page", 4);
        older.connection("older");
        let Marked::Carries(call) = budget.mark(who, "older") else {
            panic!("the connection is held here");
        };
        let _newer = let_in(&budget, who, "page", 4);

        let end = seat_end(Some(&older), BOUND);
        tokio::pin!(end);
        assert!(
            timeout(BOUND * 3, &mut end).await.is_err(),
            "a replaced socket with a call on it stays past its time"
        );
        assert!(!older.is_ended());
        drop(call);
        let ended = timeout(SLACK, &mut end)
            .await
            .expect("asked again once the call is gone");
        assert_eq!(ended, Ended::Dropped);
        assert!(older.is_ended());
    }

    /// Where a person's seats are only counted, a replaced socket past its
    /// time hears no end, and the table counts it once.
    #[tokio::test]
    async fn where_seats_are_only_counted_a_replaced_socket_stays_and_is_counted() {
        let budget = SocketBudget::new(Level::Shadow);
        let who = ObjectId::new();
        let older = let_in(&budget, who, "page", 4);
        let _newer = let_in(&budget, who, "page", 4);

        assert!(stays(&older, Duration::from_millis(10)).await);
        assert!(stays(&older, Duration::from_millis(10)).await);
        assert_eq!(budget.seat_gauges().replaced_late_total, 1);
        assert!(!older.is_ended());
    }

    /// The page reads the line and the close code by their literals
    /// (`ui/src/stores/ws.ts`), so the two sides hold one spelling: a change
    /// to either constant fails here until the page's store names it too.
    #[test]
    fn the_pages_store_names_the_line_and_the_code_this_server_writes() {
        let page = include_str!("../../../../ui/src/stores/ws.ts");
        assert!(
            page.contains(&format!("SEAT_ENDED_LINE = '{SEAT_ENDED_TYPE}'")),
            "the page's store names the line `{SEAT_ENDED_TYPE}`"
        );
        let code = format!("SEAT_ENDED_CLOSE = {SEAT_ENDED_CODE}");
        let at = page
            .find(&code)
            .expect("the page's store names the close code");
        let next = page[at + code.len()..].chars().next();
        assert!(
            !next.is_some_and(|c| c.is_ascii_digit()),
            "the page's close code is {SEAT_ENDED_CODE}, with no digit after it"
        );
    }
}
