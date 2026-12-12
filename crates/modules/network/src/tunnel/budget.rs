// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-162 P3 — a tunnel client's socket under the socket budget: the steps
//! that turn it to carrying work, and the overlay entry that is one socket's
//! own.
//!
//! A tunnel client's socket carries work from the moment its session is in
//! the pod's table ([`enter_session`]), or from the moment the overlay
//! admits its client's join over it ([`after_join`]). Each is the step that
//! decides ([`SocketWait::working`]): a socket the budget ended first enters
//! no session, and its loop drops it with nothing of the budget's written,
//! so its client is never sent an answer that ends it for good. A join the
//! overlay admits on a socket the budget ended while the join ran is not
//! work either: the loop drops the socket, and its end leaves the node. A
//! join the overlay refuses is no work, and the socket stays as it was.
//! Until then the socket waits, for [`TUNNEL_CLIENT_WAIT`] or the time its
//! setting gives.
//!
//! The client's overlay entry (`NetworkState::overlay_nodes_by_id`) is the
//! entry of the socket that joined. A join takes it ([`overlay_step`]), since
//! the join's answers reach the socket through it, and a join the overlay
//! refuses gives it back ([`after_join`]). A socket's end gives it back and
//! leaves the node only while the entry is still its own
//! ([`release_entry`]). Another socket of the same client, one that never
//! joined or whose join a newer one replaced, takes nothing of it.

use std::time::Duration;

use bson::oid::ObjectId;
use dashmap::mapref::entry::Entry;
use roomler_ai_remote_control::signaling::{ClientMsg, ServerMsg};
use tokio::sync::mpsc;
use tracing::info;

use super::OriginQueue;
use crate::TunnelClientOutbound;
use crate::socket_wait::SocketWait;

/// How long a tunnel client's socket waits for its session or its overlay
/// join when `ws.socket_budget_tunnel_client_wait_secs` is unset. Then its
/// wait counts and ends nothing.
///
/// A released client asks for its session as soon as its socket is up and
/// gives the attempt up after 15 s with no answer (`TUNNEL_OPEN_TIMEOUT`,
/// `crates/tunnel-core/src/driver.rs`). At twice that, a socket with no
/// session is one its client has given up.
pub(crate) const TUNNEL_CLIENT_WAIT: Duration = Duration::from_secs(30);

/// A tunnel client's wait from its settings: the seconds they give, which
/// end a socket at `act`, or [`TUNNEL_CLIENT_WAIT`], which only counts.
pub(crate) fn wait_of(ws: &roomler_ai_config::WsSettings) -> (Duration, bool) {
    match ws.tunnel_client_wait_secs() {
        Some(secs) => (Duration::from_secs(secs), true),
        None => (TUNNEL_CLIENT_WAIT, false),
    }
}

/// The frames that are a tunnel client's work: an open and an overlay join.
fn carries_work(msg: &ClientMsg) -> bool {
    matches!(
        msg,
        ClientMsg::TunnelOpen { .. } | ClientMsg::OverlayJoin { .. }
    )
}

/// A frame read off a socket the budget has ended: `true`, and the loop
/// drops the socket with nothing written, a reply to the frame included. A
/// frame that is work is counted as work that reached an ended socket
/// ([`SocketWait::working`]).
pub(crate) fn ended_at_read(waits: &mut SocketWait, read: Option<&ClientMsg>) -> bool {
    if !waits.is_ended() {
        return false;
    }
    if read.is_some_and(carries_work) {
        let _ = waits.working();
    }
    true
}

/// What a tunnel client's loop does with a frame after [`overlay_step`].
pub(crate) enum Step {
    /// A leave from a socket that does not hold the overlay entry: the node
    /// is another socket's, and nothing is done.
    Skip,
    /// The loop handles the frame.
    Go,
    /// A join: the loop hands it to the overlay, and the overlay's verdict
    /// to [`after_join`]. It holds what the client's overlay entry held
    /// before this socket took it.
    Join(Option<OriginQueue>),
}

/// The overlay entry's part of a frame, ahead of the overlay's own handling.
/// A join takes `client`'s overlay entry for this socket (`own`), since the
/// join's answers reach it through that entry; whether the join turns the
/// socket to carrying work is the overlay's verdict ([`after_join`]). A
/// leave is handled only from the socket that holds the entry.
pub(crate) fn overlay_step(
    nodes: &TunnelClientOutbound,
    client: ObjectId,
    own: (&OriginQueue, &mpsc::Sender<ServerMsg>),
    msg: &ClientMsg,
) -> Step {
    match msg {
        ClientMsg::OverlayJoin { .. } => Step::Join(nodes.insert(client, own.0.clone())),
        ClientMsg::OverlayLeave {} if !holds_entry(nodes, client, own.1) => Step::Skip,
        _ => Step::Go,
    }
}

/// Whether `client`'s overlay entry is the socket whose queue `own_tx`
/// feeds. The map's guard is held for the comparison alone.
fn holds_entry(
    nodes: &TunnelClientOutbound,
    client: ObjectId,
    own_tx: &mpsc::Sender<ServerMsg>,
) -> bool {
    nodes
        .get(&client)
        .is_some_and(|entry| entry.value().same_channel(own_tx))
}

/// A socket's end gives `client`'s overlay entry back only while the entry
/// is its own. `true` then: this socket joined, and its node is left
/// (`handle_overlay_leave`).
pub(crate) fn release_entry(
    nodes: &TunnelClientOutbound,
    client: ObjectId,
    own_tx: &mpsc::Sender<ServerMsg>,
) -> bool {
    nodes
        .remove_if(&client, |_, entry| entry.same_channel(own_tx))
        .is_some()
}

/// The step that turns a tunnel client's socket to carrying work as its
/// session goes into the pod's table. `false`: the budget ended the socket
/// first, no session is entered, and its loop drops it. `None` for an agent
/// origin, whose socket carries work from its hello. One step with no await
/// before the table's write, so a socket the budget ends either holds its
/// session or has none.
pub(crate) fn enter_session(
    sessions: &TunnelClientOutbound,
    waits: Option<&mut SocketWait>,
    session: ObjectId,
    queue: OriginQueue,
) -> bool {
    if let Some(waits) = waits
        && !waits.working()
    {
        return false;
    }
    sessions.insert(session, queue);
    true
}

/// What a tunnel client's loop does after [`after_join`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Joined {
    /// The socket goes on: turned to carrying work by its admitted join, or
    /// as it was after a refused one.
    Go,
    /// The overlay admitted the join, and the budget had ended the socket
    /// while the join ran: the loop drops it, and its end leaves the node
    /// (the entry is its own).
    Ended,
    /// The overlay refused the join, and the socket whose entry the join
    /// took has ended meanwhile. Its end found the entry this socket's and
    /// left the node as it was, so the entry is removed and the loop leaves
    /// the node in its place (`handle_overlay_leave`).
    LeaveNode,
}

/// The overlay's verdict on a join whose [`Step::Join`] took `client`'s
/// entry for this socket (`own_tx`), `held` being what the entry held
/// before. Admitted: the step that decides ([`SocketWait::working`]).
/// Refused: the socket stays as it was, and the entry goes back
/// ([`give_back_entry`]).
pub(crate) fn after_join(
    nodes: &TunnelClientOutbound,
    waits: &mut SocketWait,
    client: ObjectId,
    own_tx: &mpsc::Sender<ServerMsg>,
    held: Option<OriginQueue>,
    admitted: bool,
) -> Joined {
    if !admitted {
        return give_back_entry(nodes, client, own_tx, held);
    }
    if waits.working() {
        Joined::Go
    } else {
        Joined::Ended
    }
}

/// A refused join gives back the entry its [`Step::Join`] took. An entry
/// this socket held before its join stays as it is, and so does one another
/// socket took while the join ran. An entry still this socket's is removed,
/// and `held` is put back in its place when it is another socket's queue
/// that is still open; when that socket has ended, the node is left for it
/// ([`Joined::LeaveNode`]). The check and the change are one step under the
/// entry's guard, and every value that leaves the map is dropped after it.
fn give_back_entry(
    nodes: &TunnelClientOutbound,
    client: ObjectId,
    own_tx: &mpsc::Sender<ServerMsg>,
    mut held: Option<OriginQueue>,
) -> Joined {
    if held
        .as_ref()
        .is_some_and(|queue| queue.same_channel(own_tx))
    {
        return Joined::Go;
    }
    let mut gone = None;
    let joined = match nodes.entry(client) {
        Entry::Occupied(mut entry) if entry.get().same_channel(own_tx) => match held.take() {
            Some(theirs) if theirs.is_open() => {
                gone = Some(entry.insert(theirs));
                Joined::Go
            }
            Some(theirs) => {
                gone = Some(entry.remove());
                held = Some(theirs);
                Joined::LeaveNode
            }
            None => {
                gone = Some(entry.remove());
                Joined::Go
            }
        },
        _ => Joined::Go,
    };
    drop((gone, held));
    joined
}

/// The line for a tunnel client's socket the budget ended, at `at`.
pub(crate) fn say_ended(client: ObjectId, at: &'static str) {
    info!(
        tunnel_client_id = %client, at,
        "the socket budget ended a tunnel-client WS before it carried work; dropping it with nothing written"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use futures::{SinkExt, StreamExt};
    use roomler_core::ws::budget::{Level, Policy, Role, SocketBudget};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::Semaphore;

    /// What a socket's task says, in its order.
    #[derive(Debug, Clone, PartialEq)]
    enum Heard {
        /// An open was read, and the task waits for a turn of the gate.
        AtGate,
        Session(ObjectId),
        /// A join was read and took the entry, and the task waits for a turn
        /// of the gate: the join runs.
        JoinAtGate,
        /// The overlay admitted the join.
        Joined,
        /// The overlay refused the join.
        Refused,
        /// A refused join left the node for the socket whose entry it took,
        /// which ended while the join ran.
        LeftForIt,
        /// The budget ended the socket: it was dropped with nothing written.
        Dropped,
        /// Its end gave the overlay entry back, and left the node.
        Left,
        /// Its end gave nothing of the overlay back.
        Kept,
    }

    struct Rig {
        addr: SocketAddr,
        heard: mpsc::UnboundedReceiver<Heard>,
        sessions: TunnelClientOutbound,
        nodes: TunnelClientOutbound,
    }

    struct Socket {
        waits: SocketWait,
        client: ObjectId,
        go: Arc<Semaphore>,
        sessions: TunnelClientOutbound,
        nodes: TunnelClientOutbound,
        heard: mpsc::UnboundedSender<Heard>,
    }

    /// Serve axum WebSockets on loopback, each one a socket of `client`
    /// under `budget`, going the way `handle_tunnel_client_socket` goes
    /// with the steps of this module: the permit is taken before the upgrade
    /// answers; the task reads frames and hears the budget's end and its
    /// wait; each frame read is asked [`ended_at_read`] and then
    /// [`overlay_step`]; an open waits for a turn of `go` between its read
    /// and [`enter_session`], and a join between its read and its verdict,
    /// which [`after_join`] then takes. The rig's overlay refuses a join
    /// whose key begins with `R` and admits every other. At its end a socket
    /// gives the overlay entry back by [`release_entry`].
    async fn tunnel_sockets_on_loopback(
        budget: SocketBudget,
        client: ObjectId,
        at_most: Option<usize>,
        (wait, ends): (Duration, bool),
        go: Arc<Semaphore>,
    ) -> Rig {
        let (tx, heard) = mpsc::unbounded_channel();
        let (sessions, nodes) = (
            TunnelClientOutbound::default(),
            TunnelClientOutbound::default(),
        );
        let (s, n) = (sessions.clone(), nodes.clone());
        let app = axum::Router::new().route(
            "/ws",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let policy = at_most.map_or(Policy::COUNTED, Policy::waiting_at_most);
                let socket = Socket {
                    waits: SocketWait::new(
                        budget.admit(Role::TunnelClient, client, policy),
                        wait,
                        ends,
                    ),
                    client,
                    go: go.clone(),
                    sessions: s.clone(),
                    nodes: n.clone(),
                    heard: tx.clone(),
                };
                async move { ws.on_upgrade(move |ws| run(ws, socket)) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Rig {
            addr,
            heard,
            sessions,
            nodes,
        }
    }

    async fn run(ws: WebSocket, mut s: Socket) {
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx, queued) = super::super::queue::channel();
        let writer = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let text = serde_json::to_string(&msg).unwrap();
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        });
        let own = OriginQueue::tunnel_client(s.client, tx.clone(), queued, writer.abort_handle());
        let ended = loop {
            let frame = tokio::select! {
                biased;
                frame = stream.next() => frame,
                () = s.waits.ended() => break true,
            };
            let Some(Ok(Message::Text(text))) = frame else {
                break false;
            };
            let read = serde_json::from_str::<ClientMsg>(&text);
            if ended_at_read(&mut s.waits, read.as_ref().ok()) {
                break true;
            }
            let Ok(msg) = read else { continue };
            let held = match overlay_step(&s.nodes, s.client, (&own, &tx), &msg) {
                Step::Skip => continue,
                Step::Go => None,
                Step::Join(held) => held,
            };
            match msg {
                ClientMsg::OverlayJoin { wg_public_key, .. } => {
                    let _ = s.heard.send(Heard::JoinAtGate);
                    s.go.acquire().await.expect("the gate is open").forget();
                    let admitted = !wg_public_key.starts_with('R');
                    match after_join(&s.nodes, &mut s.waits, s.client, &tx, held, admitted) {
                        Joined::Go => {}
                        Joined::Ended => break true,
                        Joined::LeaveNode => {
                            let _ = s.heard.send(Heard::LeftForIt);
                        }
                    }
                    let _ = s.heard.send(if admitted {
                        Heard::Joined
                    } else {
                        Heard::Refused
                    });
                }
                ClientMsg::TunnelOpen { .. } => {
                    let _ = s.heard.send(Heard::AtGate);
                    s.go.acquire().await.expect("the gate is open").forget();
                    let session = ObjectId::new();
                    let queue = own.for_session(session);
                    if !enter_session(&s.sessions, Some(&mut s.waits), session, queue) {
                        break true;
                    }
                    let _ = s.heard.send(Heard::Session(session));
                }
                _ => {}
            }
        };
        writer.abort();
        if ended {
            let _ = s.heard.send(Heard::Dropped);
        }
        let left = release_entry(&s.nodes, s.client, &tx);
        let _ = s.heard.send(if left { Heard::Left } else { Heard::Kept });
    }

    const WAIT: (Duration, bool) = (Duration::from_secs(30), false);

    async fn next_heard(rig: &mut Rig) -> Heard {
        tokio::time::timeout(Duration::from_secs(5), rig.heard.recv())
            .await
            .expect("a socket's task said something within 5 s")
            .expect("the rig's channel is open")
    }

    /// An upgrade over plain TCP, so the test sees every byte the server
    /// writes.
    async fn raw_upgrade(addr: SocketAddr) -> TcpStream {
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"GET /ws HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n\
              Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
              Sec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            tcp.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        assert!(
            head.starts_with(b"HTTP/1.1 101"),
            "{}",
            String::from_utf8_lossy(&head)
        );
        tcp
    }

    /// A client's text frame, masked with an all-zero key.
    fn text_frame(payload: &str) -> Vec<u8> {
        let mut frame = vec![
            0x81,
            0x80 | u8::try_from(payload.len()).expect("under 126 bytes"),
        ];
        frame.extend_from_slice(&[0, 0, 0, 0]);
        frame.extend_from_slice(payload.as_bytes());
        frame
    }

    fn open() -> Vec<u8> {
        let agent = ObjectId::new().to_hex();
        text_frame(&format!(
            r#"{{"t":"rc:tunnel.open","agent_id":"{agent}","transport":"webrtc-dc-v1"}}"#
        ))
    }

    /// A join under a key made of `first`, then `A`s.
    fn join_under(first: char) -> Vec<u8> {
        let key = format!("{first}{}=", "A".repeat(42));
        text_frame(&format!(
            r#"{{"t":"rc:overlay.join","wg_public_key":"{key}","mtu":1280}}"#
        ))
    }

    /// A join the rig's overlay admits.
    fn join() -> Vec<u8> {
        join_under('A')
    }

    /// A join the rig's overlay refuses.
    fn join_refused() -> Vec<u8> {
        join_under('R')
    }

    /// A push through `client`'s overlay entry, as the overlay's fan sends
    /// one. The map's guard is gone before the push.
    fn push_through_entry(nodes: &TunnelClientOutbound, client: ObjectId) {
        let entry = nodes
            .get(&client)
            .map(|e| e.value().clone())
            .expect("the client's entry");
        let push = ServerMsg::Error {
            session_id: None,
            code: "overlay_push".into(),
            message: String::new(),
            open_nonce: None,
        };
        assert_eq!(entry.send(push), crate::tunnel::Pushed::Queued);
    }

    /// A socket's queue for `client`, its sender, and its receiver: the
    /// socket is open while the receiver is held.
    fn queue_of(
        client: ObjectId,
    ) -> (
        OriginQueue,
        mpsc::Sender<ServerMsg>,
        mpsc::Receiver<ServerMsg>,
    ) {
        let (tx, rx, queued) = super::super::queue::channel();
        let writer = tokio::spawn(std::future::pending::<()>());
        let queue = OriginQueue::tunnel_client(client, tx.clone(), queued, writer.abort_handle());
        (queue, tx, rx)
    }

    fn leave() -> Vec<u8> {
        text_frame(r#"{"t":"rc:overlay.leave"}"#)
    }

    /// The socket a budget ended, read off the wire: it ends or is reset,
    /// and no byte comes before that.
    async fn read_budget_drop(tcp: &mut TcpStream) {
        use std::io::ErrorKind::{ConnectionAborted, ConnectionReset};
        let mut all = Vec::new();
        let end = tokio::time::timeout(Duration::from_secs(5), tcp.read_to_end(&mut all))
            .await
            .expect("the server did not drop the socket within 5 s");
        assert!(all.is_empty(), "the server wrote to the socket: {all:?}");
        if let Err(e) = end {
            assert!(
                matches!(e.kind(), ConnectionReset | ConnectionAborted),
                "the socket ended with {e}"
            );
        }
    }

    /// Nothing reaches `tcp` for 200 ms: no frame, and no end of the stream.
    async fn stays_open_and_quiet(tcp: &mut TcpStream) -> bool {
        let mut byte = [0u8; 1];
        tokio::time::timeout(Duration::from_millis(200), tcp.read(&mut byte))
            .await
            .is_err()
    }

    /// The next text frame the server writes to `tcp`, within 5 s.
    async fn next_text(tcp: &mut TcpStream) -> String {
        let read = async {
            let mut head = [0u8; 2];
            tcp.read_exact(&mut head).await.unwrap();
            assert_eq!(head[0], 0x81, "one whole text frame");
            let len = match head[1] {
                126 => {
                    let mut len = [0u8; 2];
                    tcp.read_exact(&mut len).await.unwrap();
                    usize::from(u16::from_be_bytes(len))
                }
                n => usize::from(n),
            };
            let mut body = vec![0u8; len];
            tcp.read_exact(&mut body).await.unwrap();
            String::from_utf8(body).unwrap()
        };
        tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("a text frame within 5 s")
    }

    /// A socket's task held between the read of its open and the step that
    /// decides: a newer socket over the number ends it there, and the step
    /// enters no session. It is dropped with nothing written, and its open is
    /// counted as work that reached an ended socket. The newer socket opens.
    #[tokio::test]
    async fn a_socket_the_budget_ended_between_its_opens_read_and_its_deciding_step_opens_no_session()
     {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(0));
        let mut rig =
            tunnel_sockets_on_loopback(budget.clone(), ObjectId::new(), Some(1), WAIT, go.clone())
                .await;
        let mut first = raw_upgrade(rig.addr).await;
        first.write_all(&open()).await.unwrap();
        assert_eq!(
            next_heard(&mut rig).await,
            Heard::AtGate,
            "its open is read"
        );
        let mut second = raw_upgrade(rig.addr).await;
        assert_eq!(
            budget.gauges(Role::TunnelClient).ended_total,
            1,
            "the newer upgrade ended it"
        );
        go.add_permits(1);
        assert_eq!(next_heard(&mut rig).await, Heard::Dropped);
        assert_eq!(next_heard(&mut rig).await, Heard::Kept);
        read_budget_drop(&mut first).await;
        assert!(rig.sessions.is_empty(), "no session was entered");
        let now = budget.gauges(Role::TunnelClient);
        assert_eq!(
            (now.ended_total, now.ended_then_worked_total),
            (1, 1),
            "{now:?}"
        );

        second.write_all(&open()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::AtGate);
        go.add_permits(1);
        let Heard::Session(session) = next_heard(&mut rig).await else {
            panic!("the newer socket opens its session");
        };
        assert!(rig.sessions.contains_key(&session));
        assert!(stays_open_and_quiet(&mut second).await);
    }

    /// Over its number, a tunnel client's oldest socket with no work is
    /// dropped with nothing written, and the newest gets its session.
    #[tokio::test]
    async fn over_its_number_a_clients_oldest_socket_with_no_work_is_dropped_and_the_newest_opens()
    {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(64));
        let mut rig =
            tunnel_sockets_on_loopback(budget.clone(), ObjectId::new(), Some(1), WAIT, go).await;
        let mut oldest = raw_upgrade(rig.addr).await;
        let mut newest = raw_upgrade(rig.addr).await;
        assert_eq!(next_heard(&mut rig).await, Heard::Dropped);
        assert_eq!(next_heard(&mut rig).await, Heard::Kept);
        read_budget_drop(&mut oldest).await;
        newest.write_all(&open()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::AtGate);
        assert!(matches!(next_heard(&mut rig).await, Heard::Session(_)));
        assert!(stays_open_and_quiet(&mut newest).await);
        let now = budget.gauges(Role::TunnelClient);
        assert_eq!(
            (
                now.sockets,
                now.waiting,
                now.ended_total,
                now.ended_then_worked_total
            ),
            (1, 0, 1, 0),
            "{now:?}"
        );
    }

    /// A socket that holds a session carries work: however many newer
    /// sockets its client opens, the budget ends a waiting one and never it.
    #[tokio::test]
    async fn a_socket_that_holds_a_session_stays_however_many_newer_sockets_its_client_opens() {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(64));
        let mut rig =
            tunnel_sockets_on_loopback(budget.clone(), ObjectId::new(), Some(1), WAIT, go).await;
        let mut working = raw_upgrade(rig.addr).await;
        working.write_all(&open()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::AtGate);
        let Heard::Session(session) = next_heard(&mut rig).await else {
            panic!("the first socket opens its session");
        };
        let mut newer = Vec::new();
        for _ in 0..4 {
            newer.push(raw_upgrade(rig.addr).await);
        }
        for _ in 0..3 {
            assert_eq!(next_heard(&mut rig).await, Heard::Dropped);
            assert_eq!(next_heard(&mut rig).await, Heard::Kept);
        }
        for tcp in &mut newer[..3] {
            read_budget_drop(tcp).await;
        }
        assert!(stays_open_and_quiet(&mut newer[3]).await);
        assert!(stays_open_and_quiet(&mut working).await);
        assert!(rig.sessions.contains_key(&session));
        assert_eq!(budget.gauges(Role::TunnelClient).ended_total, 3);
    }

    /// The overlay entry is the socket's that joined. Another socket of the
    /// client sends a leave, opens its session and ends: the leave is not
    /// its own and does nothing, and its end leaves the node alone, so a push
    /// through the entry still reaches the socket that joined. That socket's
    /// own end gives the entry back and leaves the node.
    #[tokio::test]
    async fn the_socket_that_joined_keeps_its_overlay_entry_when_another_socket_of_its_client_ends()
    {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(64));
        let client = ObjectId::new();
        let mut rig = tunnel_sockets_on_loopback(budget.clone(), client, None, WAIT, go).await;
        let mut joined = raw_upgrade(rig.addr).await;
        joined.write_all(&join()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::JoinAtGate);
        assert_eq!(next_heard(&mut rig).await, Heard::Joined);

        let mut forward = raw_upgrade(rig.addr).await;
        forward.write_all(&leave()).await.unwrap();
        forward.write_all(&open()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::AtGate);
        assert!(matches!(next_heard(&mut rig).await, Heard::Session(_)));
        drop(forward);
        assert_eq!(
            next_heard(&mut rig).await,
            Heard::Kept,
            "its end leaves the node alone"
        );

        let entry = rig
            .nodes
            .get(&client)
            .map(|e| e.value().clone())
            .expect("the entry stays");
        let push = ServerMsg::Error {
            session_id: None,
            code: "overlay_push".into(),
            message: String::new(),
            open_nonce: None,
        };
        assert_eq!(entry.send(push), crate::tunnel::Pushed::Queued);
        assert!(next_text(&mut joined).await.contains("overlay_push"));

        drop(joined);
        assert_eq!(next_heard(&mut rig).await, Heard::Left);
        assert!(rig.nodes.is_empty(), "its end gave the entry back");
    }

    /// The wait for work: at `act` with its setting set, a socket that holds
    /// no session and no admitted join is dropped once its wait runs out.
    /// With the setting unset it stays and is counted. A socket whose join
    /// the overlay admitted is never ended by it.
    #[tokio::test]
    async fn at_its_wait_a_socket_with_no_work_is_dropped_at_act_when_its_wait_is_set_and_counted_otherwise()
     {
        for ends in [true, false] {
            let budget = SocketBudget::new(Level::Act);
            let go = Arc::new(Semaphore::new(64));
            let wait = (Duration::from_millis(300), ends);
            let mut rig =
                tunnel_sockets_on_loopback(budget.clone(), ObjectId::new(), None, wait, go).await;
            let mut idle = raw_upgrade(rig.addr).await;
            let mut joined = raw_upgrade(rig.addr).await;
            joined.write_all(&join()).await.unwrap();
            assert_eq!(next_heard(&mut rig).await, Heard::JoinAtGate);
            assert_eq!(next_heard(&mut rig).await, Heard::Joined);
            tokio::time::sleep(Duration::from_millis(800)).await;
            if ends {
                assert_eq!(next_heard(&mut rig).await, Heard::Dropped);
                assert_eq!(next_heard(&mut rig).await, Heard::Kept);
                read_budget_drop(&mut idle).await;
            } else {
                assert!(stays_open_and_quiet(&mut idle).await);
            }
            assert!(stays_open_and_quiet(&mut joined).await, "ends {ends}");
            let now = budget.gauges(Role::TunnelClient);
            assert_eq!(
                (
                    now.waited_out_total,
                    now.waited_out_ended_total,
                    now.ended_total,
                    now.would_end_total
                ),
                (1, u64::from(ends), 0, 0),
                "ends {ends}: {now:?}"
            );
        }
    }

    /// The kill switches: at `shadow`, at `off`, and at `act` with the role's
    /// settings unset, no socket of a tunnel client is ended.
    #[tokio::test]
    async fn at_shadow_at_off_and_with_its_settings_unset_no_tunnel_client_socket_is_ended() {
        for (level, at_most, ends) in [
            (Level::Shadow, Some(1), true),
            (Level::Off, Some(1), true),
            (Level::Act, None, false),
        ] {
            let budget = SocketBudget::new(level);
            let go = Arc::new(Semaphore::new(64));
            let wait = (Duration::from_millis(100), ends);
            let rig =
                tunnel_sockets_on_loopback(budget.clone(), ObjectId::new(), at_most, wait, go)
                    .await;
            let mut sockets = Vec::new();
            for _ in 0..3 {
                sockets.push(raw_upgrade(rig.addr).await);
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            for tcp in &mut sockets {
                assert!(stays_open_and_quiet(tcp).await, "{level:?}");
            }
            let now = budget.gauges(Role::TunnelClient);
            assert_eq!(
                (now.ended_total, now.waited_out_ended_total),
                (0, 0),
                "{level:?}"
            );
            let held = if level == Level::Off { 0 } else { 3 };
            assert_eq!(now.sockets, held, "{level:?}: {now:?}");
        }
    }

    /// A join the overlay refuses is no work. The socket still waits and is
    /// held against its client's number, the entry its join took goes back,
    /// and it is the oldest that waits when a newer socket comes over the
    /// number: that one ends it, and its end leaves no node.
    #[tokio::test]
    async fn a_socket_whose_join_was_refused_still_waits_and_is_the_one_its_number_ends() {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(64));
        let client = ObjectId::new();
        let mut rig = tunnel_sockets_on_loopback(budget.clone(), client, Some(1), WAIT, go).await;
        let mut refused = raw_upgrade(rig.addr).await;
        refused.write_all(&join_refused()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::JoinAtGate);
        assert_eq!(next_heard(&mut rig).await, Heard::Refused);
        assert!(rig.nodes.is_empty(), "the entry its join took went back");
        let now = budget.gauges(Role::TunnelClient);
        assert_eq!(
            (now.sockets, now.waiting),
            (1, 1),
            "it still waits: {now:?}"
        );

        let mut newest = raw_upgrade(rig.addr).await;
        assert_eq!(next_heard(&mut rig).await, Heard::Dropped);
        assert_eq!(next_heard(&mut rig).await, Heard::Kept, "it leaves no node");
        read_budget_drop(&mut refused).await;
        assert!(stays_open_and_quiet(&mut newest).await);
        let now = budget.gauges(Role::TunnelClient);
        assert_eq!(
            (now.ended_total, now.ended_then_worked_total),
            (1, 0),
            "{now:?}"
        );
    }

    /// A refused join of one socket gives the client's overlay entry back to
    /// the socket that joined: a push through the entry reaches that one, and
    /// the refused socket still waits. Its end leaves the node alone, and the
    /// joined socket's own end leaves it.
    #[tokio::test]
    async fn a_refused_join_gives_the_overlay_entry_back_to_the_socket_that_joined() {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(64));
        let client = ObjectId::new();
        let mut rig = tunnel_sockets_on_loopback(budget.clone(), client, None, WAIT, go).await;
        let mut joined = raw_upgrade(rig.addr).await;
        joined.write_all(&join()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::JoinAtGate);
        assert_eq!(next_heard(&mut rig).await, Heard::Joined);

        let mut refused = raw_upgrade(rig.addr).await;
        refused.write_all(&join_refused()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::JoinAtGate);
        assert_eq!(next_heard(&mut rig).await, Heard::Refused);
        let now = budget.gauges(Role::TunnelClient);
        assert_eq!(
            (now.sockets, now.waiting),
            (2, 1),
            "the refused socket still waits: {now:?}"
        );
        push_through_entry(&rig.nodes, client);
        assert!(next_text(&mut joined).await.contains("overlay_push"));
        assert!(stays_open_and_quiet(&mut refused).await);

        drop(refused);
        assert_eq!(next_heard(&mut rig).await, Heard::Kept);
        drop(joined);
        assert_eq!(next_heard(&mut rig).await, Heard::Left);
        assert!(rig.nodes.is_empty(), "its end gave the entry back");
    }

    /// A join is no work until the overlay admits it. While it runs the
    /// socket still waits, and the join's answers reach it through the entry
    /// the join took. Admitted, it carries work: a newer socket over the
    /// number ends another, never it.
    #[tokio::test]
    async fn a_socket_carries_work_once_its_join_is_admitted() {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(0));
        let client = ObjectId::new();
        let mut rig =
            tunnel_sockets_on_loopback(budget.clone(), client, Some(1), WAIT, go.clone()).await;
        let mut joining = raw_upgrade(rig.addr).await;
        joining.write_all(&join()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::JoinAtGate);
        assert_eq!(
            budget.gauges(Role::TunnelClient).waiting,
            1,
            "while its join runs it waits"
        );
        assert!(rig.nodes.contains_key(&client), "the join took the entry");
        go.add_permits(1);
        assert_eq!(next_heard(&mut rig).await, Heard::Joined);
        let now = budget.gauges(Role::TunnelClient);
        assert_eq!((now.sockets, now.waiting), (1, 0), "{now:?}");

        let mut newer = raw_upgrade(rig.addr).await;
        let mut newest = raw_upgrade(rig.addr).await;
        assert_eq!(next_heard(&mut rig).await, Heard::Dropped);
        assert_eq!(next_heard(&mut rig).await, Heard::Kept);
        read_budget_drop(&mut newer).await;
        assert!(stays_open_and_quiet(&mut joining).await);
        assert!(stays_open_and_quiet(&mut newest).await);
    }

    /// The budget ends a socket while its join runs. The admitted join finds
    /// it ended, and its task drops it with nothing written: its join is
    /// counted as work that reached an ended socket, and its end gives back
    /// the entry the join took and leaves the node.
    #[tokio::test]
    async fn a_socket_the_budget_ended_while_its_join_ran_is_dropped_and_its_node_left() {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(0));
        let client = ObjectId::new();
        let mut rig =
            tunnel_sockets_on_loopback(budget.clone(), client, Some(1), WAIT, go.clone()).await;
        let mut joining = raw_upgrade(rig.addr).await;
        joining.write_all(&join()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::JoinAtGate);
        let mut newer = raw_upgrade(rig.addr).await;
        assert_eq!(
            budget.gauges(Role::TunnelClient).ended_total,
            1,
            "the newer upgrade ended it"
        );
        go.add_permits(1);
        assert_eq!(next_heard(&mut rig).await, Heard::Dropped);
        assert_eq!(
            next_heard(&mut rig).await,
            Heard::Left,
            "its end leaves the node"
        );
        read_budget_drop(&mut joining).await;
        assert!(rig.nodes.is_empty(), "its end gave the entry back");
        let now = budget.gauges(Role::TunnelClient);
        assert_eq!(
            (now.ended_total, now.ended_then_worked_total),
            (1, 1),
            "{now:?}"
        );
        assert!(stays_open_and_quiet(&mut newer).await);
    }

    /// A socket that holds the entry joins again and is refused: the entry
    /// stays its own, and it still carries work.
    #[tokio::test]
    async fn a_refused_join_on_the_socket_that_holds_the_entry_leaves_the_entry_as_it_is() {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(64));
        let client = ObjectId::new();
        let mut rig = tunnel_sockets_on_loopback(budget.clone(), client, None, WAIT, go).await;
        let mut joined = raw_upgrade(rig.addr).await;
        joined.write_all(&join()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::JoinAtGate);
        assert_eq!(next_heard(&mut rig).await, Heard::Joined);
        joined.write_all(&join_refused()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::JoinAtGate);
        assert_eq!(next_heard(&mut rig).await, Heard::Refused);
        push_through_entry(&rig.nodes, client);
        assert!(next_text(&mut joined).await.contains("overlay_push"));
        assert_eq!(budget.gauges(Role::TunnelClient).waiting, 0);
    }

    /// The entry after a join, on a map of its own. A refused join leaves the
    /// socket as it was and gives the entry back: it removes the entry while
    /// it is this socket's, and puts back what it held when that is another
    /// socket's that is still open. An entry another socket took meanwhile,
    /// or one this socket held before its join, stays as it is. An admitted
    /// join turns the socket to work, or finds it ended and leaves the entry
    /// to its end.
    #[tokio::test]
    async fn after_a_join_the_overlay_entry_goes_back_by_its_rules() {
        let client = ObjectId::new();
        let budget = SocketBudget::new(Level::Act);
        let (mine, mine_tx, _mine_rx) = queue_of(client);
        let (theirs, theirs_tx, theirs_rx) = queue_of(client);
        let (other, other_tx, _other_rx) = queue_of(client);
        let nodes = TunnelClientOutbound::default();
        let holds = |tx: &mpsc::Sender<ServerMsg>| holds_entry(&nodes, client, tx);
        let mut waits = SocketWait::new(
            budget.admit(Role::TunnelClient, client, Policy::COUNTED),
            WAIT.0,
            WAIT.1,
        );
        let waiting = || budget.gauges(Role::TunnelClient).waiting;

        nodes.insert(client, mine.clone());
        assert_eq!(
            after_join(&nodes, &mut waits, client, &mine_tx, None, false),
            Joined::Go
        );
        assert!(
            nodes.is_empty(),
            "refused, with no entry before: none after"
        );
        assert_eq!(waiting(), 1, "a refused join is no work");

        nodes.insert(client, mine.clone());
        assert_eq!(
            after_join(
                &nodes,
                &mut waits,
                client,
                &mine_tx,
                Some(theirs.clone()),
                false
            ),
            Joined::Go
        );
        assert!(holds(&theirs_tx), "another socket's open entry is put back");

        nodes.insert(client, other.clone());
        assert_eq!(
            after_join(
                &nodes,
                &mut waits,
                client,
                &mine_tx,
                Some(theirs.clone()),
                false
            ),
            Joined::Go
        );
        assert!(holds(&other_tx), "an entry another socket took stays its");

        nodes.insert(client, mine.clone());
        assert_eq!(
            after_join(
                &nodes,
                &mut waits,
                client,
                &mine_tx,
                Some(mine.clone()),
                false
            ),
            Joined::Go
        );
        assert!(
            holds(&mine_tx),
            "an entry this socket held before stays its own"
        );

        // A socket that has said its end, its write side still holding the
        // receiver: its entry is not put back either.
        let (said, _said_tx, _said_rx) = queue_of(client);
        assert!(said.is_open());
        said.close();
        assert!(!said.is_open(), "from its own word, with its receiver held");
        nodes.insert(client, mine.clone());
        assert_eq!(
            after_join(
                &nodes,
                &mut waits,
                client,
                &mine_tx,
                Some(said.clone()),
                false
            ),
            Joined::LeaveNode,
            "a socket that said its end is one that ended"
        );
        assert!(nodes.is_empty());

        drop(theirs_rx);
        nodes.insert(client, mine.clone());
        assert_eq!(
            after_join(
                &nodes,
                &mut waits,
                client,
                &mine_tx,
                Some(theirs.clone()),
                false
            ),
            Joined::LeaveNode,
            "the node of a socket that ended is left for it"
        );
        assert!(
            nodes.is_empty(),
            "the entry of a socket that ended is not put back"
        );
        assert_eq!(waiting(), 1);

        nodes.insert(client, mine.clone());
        assert_eq!(
            after_join(
                &nodes,
                &mut waits,
                client,
                &mine_tx,
                Some(other.clone()),
                true
            ),
            Joined::Go
        );
        assert!(
            holds(&mine_tx),
            "admitted: the entry is the joined socket's"
        );
        assert_eq!(waiting(), 0, "admitted: the socket carries work");

        let act = SocketBudget::new(Level::Act);
        let policy = Policy::waiting_at_most(1);
        let mut ended = SocketWait::new(
            act.admit(Role::TunnelClient, client, policy),
            WAIT.0,
            WAIT.1,
        );
        let _newer = act.admit(Role::TunnelClient, client, policy);
        assert!(ended.is_ended());
        assert_eq!(
            after_join(&nodes, &mut ended, client, &mine_tx, None, true),
            Joined::Ended,
            "admitted on a socket the budget ended meanwhile"
        );
        assert!(
            holds(&mine_tx),
            "the entry stays its own, for its end to give back"
        );
    }
}
