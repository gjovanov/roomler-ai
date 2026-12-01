// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-162 P3 — a device's relay socket under the socket budget.
//!
//! The upgrade lets the socket in waiting (`crate::derp`). It waits for its
//! registration frame, the 32-byte key a daemon sends the moment its upgrade
//! is done, and turns to carrying work at the step ahead of the write of its
//! registration ([`SocketWait::working`]), once the frame is read and
//! admitted. That step is no await: nothing stands between the read of a
//! device's generation and the write of its registration (FR-155). A socket
//! the budget ended first writes no registration, replaces none, and is
//! dropped with nothing written. The registration in place, and a socket
//! whose registration a newer one replaced, carry work, and the budget never
//! ends either: the relay's own ends (a move to another pod, a credential's
//! rotation) end them through the relay's own record.

use std::time::Duration;

use futures::{Stream, StreamExt};

use crate::socket_wait::SocketWait;

/// How long a relay socket waits for its registration frame before the
/// table is asked about it. A daemon sends the frame the moment its upgrade
/// is done, and gives a dial up after 30 s with no upgrade
/// (`DERP_CONNECT_TIMEOUT`, `agents/roomlerd/src/derp.rs`). A socket that has
/// sent no frame 30 s after its upgrade is one no daemon is about to
/// register.
pub(crate) const RELAY_WAIT: Duration = Duration::from_secs(30);

/// A relay socket's wait from its settings: the seconds they give, which end
/// a socket at `act`, or [`RELAY_WAIT`], which only counts.
pub(crate) fn wait_of(ws: &roomler_ai_config::WsSettings) -> (Duration, bool) {
    match ws.relay_wait_secs() {
        Some(secs) => (Duration::from_secs(secs), true),
        None => (RELAY_WAIT, false),
    }
}

/// The socket's first frame, or `None` when the budget ended the socket
/// while it waited for one. A frame already read comes first, so that a
/// registration that reached an ended socket is counted
/// ([`ended_at_frame`]).
pub(crate) async fn first_frame<S: Stream + Unpin>(
    rx: &mut S,
    waits: &mut SocketWait,
) -> Option<Option<S::Item>> {
    tokio::select! {
        biased;
        first = rx.next() => Some(first),
        () = waits.ended() => None,
    }
}

/// Whether the budget has ended the socket, asked once its first frame is
/// read and again ahead of the read of the device's generation. A
/// registration frame that reached it is counted as work that came to an
/// ended socket, and the socket is dropped then, ahead of the reads of the
/// registration's checks.
pub(crate) fn ended_at_frame(waits: &mut SocketWait, registration: bool) -> bool {
    if !waits.is_ended() {
        return false;
    }
    if registration {
        let _ = waits.working();
    }
    true
}

/// The one line of a relay socket the budget ended. Nothing is written to
/// the socket: the daemon reads a lost connection and dials again by its own
/// wait.
pub(crate) fn say_ended(agent_id: bson::oid::ObjectId, at: &'static str) {
    tracing::info!(
        %agent_id, at,
        "derp: the socket budget ended a relay socket before its registration; dropping it with nothing written"
    );
}

/// The deciding step of a relay socket: whether it turns to carrying work
/// here, or the budget ended it first. It is one step under the table's lock,
/// and its caller awaits nothing between it and the write of the
/// registration.
#[must_use = "a socket the budget ended writes no registration"]
pub(crate) fn registers(waits: &mut SocketWait) -> bool {
    waits.working()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use bson::oid::ObjectId;
    use dashmap::DashMap;
    use roomler_core::ws::budget::{Level, Policy, Role, SocketBudget};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::{Semaphore, mpsc};

    /// What a relay socket's task did, by the number of its upgrade.
    #[derive(Debug, PartialEq)]
    enum Heard {
        AtGate(usize),
        Registered(usize),
        Dropped(usize),
    }

    struct Rig {
        addr: SocketAddr,
        heard: mpsc::UnboundedReceiver<Heard>,
        registry: Arc<DashMap<ObjectId, usize>>,
    }

    const WAIT: (Duration, bool) = (Duration::from_secs(30), false);

    /// A device's relay sockets on loopback, through the steps of
    /// `handle_derp_socket`: the upgrade admits a waiting permit under
    /// `device` with `at_most`, the task reads the first frame, waits for a
    /// turn of `go`, takes the deciding step and writes its registration into
    /// `registry`, where the newest replaces, and reads on until its end.
    async fn relay_sockets_on_loopback(
        budget: SocketBudget,
        device: ObjectId,
        at_most: Option<usize>,
        wait: (Duration, bool),
        go: Arc<Semaphore>,
    ) -> Rig {
        let (tx, heard) = mpsc::unbounded_channel();
        let registry = Arc::new(DashMap::new());
        let (reg, count) = (registry.clone(), Arc::new(AtomicUsize::new(0)));
        let app = axum::Router::new().route(
            "/derp",
            axum::routing::get(move |ws: WebSocketUpgrade| {
                let (budget, tx, go, reg) = (budget.clone(), tx.clone(), go.clone(), reg.clone());
                let conn = count.fetch_add(1, Ordering::SeqCst);
                async move {
                    let policy = at_most.map_or(Policy::COUNTED, Policy::waiting_at_most);
                    let permit = budget.admit(Role::Relay, device, policy);
                    let waits = SocketWait::new(permit, wait.0, wait.1);
                    ws.on_upgrade(move |socket| relay(socket, waits, conn, (device, reg), tx, go))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Rig {
            addr,
            heard,
            registry,
        }
    }

    async fn relay(
        mut socket: WebSocket,
        mut waits: SocketWait,
        conn: usize,
        (device, registry): (ObjectId, Arc<DashMap<ObjectId, usize>>),
        heard: mpsc::UnboundedSender<Heard>,
        go: Arc<Semaphore>,
    ) {
        let Some(first) = first_frame(&mut socket, &mut waits).await else {
            let _ = heard.send(Heard::Dropped(conn));
            return;
        };
        let registration = matches!(&first, Some(Ok(Message::Binary(b))) if b.len() == 32);
        if ended_at_frame(&mut waits, registration) {
            let _ = heard.send(Heard::Dropped(conn));
            return;
        }
        if !registration {
            return;
        }
        let _ = heard.send(Heard::AtGate(conn));
        go.acquire().await.unwrap().forget();
        if !registers(&mut waits) {
            let _ = heard.send(Heard::Dropped(conn));
            return;
        }
        registry.insert(device, conn);
        let _ = heard.send(Heard::Registered(conn));
        while let Some(Ok(_)) = socket.next().await {}
    }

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
            b"GET /derp HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n\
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

    /// A daemon's registration frame: 32 bytes, binary, masked with an
    /// all-zero key.
    fn registration() -> Vec<u8> {
        let mut frame = vec![0x82, 0x80 | 32, 0, 0, 0, 0];
        frame.extend_from_slice(&[7u8; 32]);
        frame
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

    /// The relay role's sockets once they are `sockets`, within 2 s.
    async fn settled(budget: &SocketBudget, sockets: usize) -> roomler_core::ws::budget::Gauges {
        for _ in 0..100 {
            let now = budget.gauges(Role::Relay);
            if now.sockets == sockets {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        budget.gauges(Role::Relay)
    }

    /// A socket's task held between the read of its registration frame and
    /// the deciding step: a newer socket over the number ends it there, and
    /// it writes no registration. It is dropped with nothing written, and its
    /// frame is counted as work that reached an ended socket. The newer
    /// socket registers.
    #[tokio::test]
    async fn a_relay_socket_the_budget_ended_between_its_frames_read_and_its_deciding_step_writes_no_registration()
     {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(0));
        let mut rig =
            relay_sockets_on_loopback(budget.clone(), ObjectId::new(), Some(1), WAIT, go.clone())
                .await;
        let mut first = raw_upgrade(rig.addr).await;
        first.write_all(&registration()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::AtGate(0));
        let mut second = raw_upgrade(rig.addr).await;
        go.add_permits(1);
        assert_eq!(next_heard(&mut rig).await, Heard::Dropped(0));
        read_budget_drop(&mut first).await;
        assert!(rig.registry.is_empty(), "no registration was written");
        let now = budget.gauges(Role::Relay);
        assert_eq!(
            (now.ended_total, now.ended_then_worked_total),
            (1, 1),
            "{now:?}"
        );

        second.write_all(&registration()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::AtGate(1));
        go.add_permits(1);
        assert_eq!(next_heard(&mut rig).await, Heard::Registered(1));
        assert!(stays_open_and_quiet(&mut second).await);
    }

    /// The registration in place carries work. Second sockets of the same
    /// device that send no registration frame come and go, one over the
    /// number and one at its wait, and the registration stays the first's.
    #[tokio::test]
    async fn the_registration_in_place_stays_while_a_second_relay_socket_that_sends_no_frame_comes_and_goes()
     {
        let budget = SocketBudget::new(Level::Act);
        let go = Arc::new(Semaphore::new(64));
        let device = ObjectId::new();
        let wait = (Duration::from_millis(300), true);
        let mut rig = relay_sockets_on_loopback(budget.clone(), device, Some(1), wait, go).await;
        let mut registered = raw_upgrade(rig.addr).await;
        registered.write_all(&registration()).await.unwrap();
        assert_eq!(next_heard(&mut rig).await, Heard::AtGate(0));
        assert_eq!(next_heard(&mut rig).await, Heard::Registered(0));

        let mut silent = raw_upgrade(rig.addr).await;
        let mut newer = raw_upgrade(rig.addr).await;
        assert_eq!(
            next_heard(&mut rig).await,
            Heard::Dropped(1),
            "the older over the number"
        );
        read_budget_drop(&mut silent).await;
        assert_eq!(
            next_heard(&mut rig).await,
            Heard::Dropped(2),
            "the newer at its wait"
        );
        read_budget_drop(&mut newer).await;

        assert!(stays_open_and_quiet(&mut registered).await);
        assert_eq!(
            rig.registry.get(&device).map(|r| *r),
            Some(0),
            "the registration in place stays"
        );
        let now = settled(&budget, 1).await;
        assert_eq!(
            (
                now.sockets,
                now.waiting,
                now.ended_total,
                now.waited_out_ended_total
            ),
            (1, 0, 1, 1),
            "one by the number, one by its wait: {now:?}"
        );
    }

    /// The kill switches: at `shadow`, at `off`, and at `act` with the role's
    /// settings unset, no relay socket is ended.
    #[tokio::test]
    async fn at_shadow_at_off_and_with_its_settings_unset_no_relay_socket_is_ended() {
        for (level, at_most, ends) in [
            (Level::Shadow, Some(1), true),
            (Level::Off, Some(1), true),
            (Level::Act, None, false),
        ] {
            let budget = SocketBudget::new(level);
            let go = Arc::new(Semaphore::new(64));
            let wait = (Duration::from_millis(100), ends);
            let rig =
                relay_sockets_on_loopback(budget.clone(), ObjectId::new(), at_most, wait, go).await;
            let mut sockets = Vec::new();
            for _ in 0..3 {
                sockets.push(raw_upgrade(rig.addr).await);
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
            for tcp in &mut sockets {
                assert!(stays_open_and_quiet(tcp).await, "{level:?}");
            }
            let now = budget.gauges(Role::Relay);
            assert_eq!(
                (now.ended_total, now.waited_out_ended_total),
                (0, 0),
                "{level:?}"
            );
            let held = if level == Level::Off { 0 } else { 3 };
            assert_eq!(now.sockets, held, "{level:?}: {now:?}");
        }
    }
}
