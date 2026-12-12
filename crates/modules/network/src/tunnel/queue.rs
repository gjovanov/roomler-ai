// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4662 — a tunnel client's queue, as the server's other parts reach it.
//!
//! A tunnel client's socket has one writer, its write side
//! ([`write_side`](super::write_side)), and a bounded queue in front of it. The
//! connection's own replies wait for room in the queue within the send deadline's
//! base ([`ReplyDeadline`](super::ReplyDeadline)). Every other producer (what a
//! session's exit relays, an overlay push, the terminate a session's client
//! gets when its exit's socket drops) puts its frame on the queue through an
//! [`OriginQueue`] and returns at once.
//! A full queue ends a tunnel client's socket as a lost link, once. For a
//! session a device originates, whose queue is the device's own agent socket's,
//! a full queue drops the frame, as the Hub's own sends to a device do.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::ws::Message;
use bson::oid::ObjectId;
use roomler_ai_remote_control::signaling::ServerMsg;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tracing::{info, warn};

/// How many frames a tunnel client's queue holds. A producer from outside the
/// connection puts its frame on the queue and returns ([`OriginQueue::send`]);
/// one that finds the queue full ends the socket as a lost link.
///
/// It holds the largest burst queued for one tunnel client at once:
/// - the flows the client opens at once: `roomler` queues at most 256 frames
///   for the server (`WS_OUT_CHANNEL_DEPTH`, `agents/roomler-cli/src/forward.rs`),
///   so at most 256 forward requests go out together, and the session's exit
///   relays at most three frames back for each flow (its accept or reject, a
///   half-close, its close): 768;
/// - the session's signalling, once a session: the SDP answer, the exit's ICE
///   candidates, the QUIC ready frame and a terminate, a few tens;
/// - an overlay fan-out pass, which sends a node one frame (its netmap to the
///   joiner, a delta to every other node) and at most one more (the reverse
///   verdict's delta): 2;
/// - the keepalive Ping, which takes no slot: the write side writes it between
///   the queue's frames.
///
/// That is under 900, and 4,096 holds it over four times. The queue's bytes
/// have a bound of their own, [`OUTBOUND_BYTES`]. tokio allocates a queue's
/// slots 32 at a time as it fills, so the bound costs a queue that stays short
/// nothing.
pub(super) const OUTBOUND_CAP: usize = 4096;

/// How many bytes a tunnel client's queue holds, so each socket's queue has a
/// memory bound whatever its frames' sizes. The largest frame here is an
/// overlay netmap, about 600 bytes for each peer: some 6 MB for a network of
/// 10,000 nodes, the largest plan's 5,000 devices and 5,000 tunnel clients.
/// Every other frame is a few KB at most (an overlay delta about 670 bytes, a
/// forward's accept about 100). 16 MiB holds that netmap with a full queue of
/// deltas (4,096 of them, under 3 MB) behind it. A frame that would take a
/// queue that holds anything past it ends the socket, as a full queue does; an
/// empty queue takes one frame of any size.
pub(super) const OUTBOUND_BYTES: usize = 16 << 20;

/// How often, at most, a session a device originates writes its line for the
/// frames its socket's full queue dropped: once a second, with the count since
/// the last ([`OriginQueue::send`]).
pub(super) const DROP_LINE_EVERY: Duration = Duration::from_secs(1);

/// A tunnel client's queue: [`OUTBOUND_CAP`] frames, and the count of its
/// bytes against [`OUTBOUND_BYTES`].
pub(super) fn channel() -> (
    mpsc::Sender<ServerMsg>,
    mpsc::Receiver<ServerMsg>,
    QueuedBytes,
) {
    let (tx, rx) = mpsc::channel(OUTBOUND_CAP);
    (tx, rx, QueuedBytes::new(OUTBOUND_BYTES))
}

/// A connection's queue, as the server's other parts reach it: the value of
/// `NetworkState::overlay_nodes_by_id` and
/// `NetworkState::tunnel_clients_by_session`. A producer from outside the
/// connection (what a session's exit relays, an overlay push, the terminate a
/// session's client gets when its exit's socket drops) puts its frame on the
/// queue with [`OriginQueue::send`], which returns at once. What a full queue
/// does is the connection's kind, set by the constructor that built the
/// handle:
/// - [`OriginQueue::tunnel_client`], a tunnel client's own socket: a full queue
///   ends the socket as a lost link, once, through the teardown the write
///   side's end takes. The client dials again, as after any lost link;
/// - [`OriginQueue::device_origin`], the agent socket of a device that
///   originates sessions: a full queue drops the frame, as the Hub's own sends
///   to a device do, and the device's socket stays.
///
/// The connection's own replies do not come through here: they keep their
/// bounded wait for room ([`ReplyDeadline`](super::ReplyDeadline)).
#[derive(Clone)]
pub struct OriginQueue {
    tx: mpsc::Sender<ServerMsg>,
    full: WhenFull,
    /// The session whose frames this handle carries, which its lines name;
    /// `None` for the connection's own handle, the overlay's.
    session: Option<ObjectId>,
}

/// What a full queue does ([`OriginQueue`]).
#[derive(Clone)]
enum WhenFull {
    /// A tunnel client's own socket ends.
    End(Arc<ClientEnd>),
    /// A device origin's frame is dropped.
    Drop {
        agent_id: ObjectId,
        line: Arc<DropLine>,
    },
}

/// What a tunnel client's handles share: the write side a full queue ends,
/// whether one has, and what the queue holds in bytes.
struct ClientEnd {
    tunnel_client_id: ObjectId,
    write_side: tokio::task::AbortHandle,
    ended: AtomicBool,
    bytes: QueuedBytes,
}

/// What became of a frame put on a connection's queue ([`OriginQueue::send`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pushed {
    /// It is on the queue, and the connection's writer sends it.
    Queued,
    /// The queue was full, and the frame was not queued: a tunnel client's
    /// socket ends for it, and a device origin's frame is dropped.
    Full,
    /// The connection has ended, or is ending: the frame was not queued.
    Closed,
}

/// What a tunnel client's queue holds in bytes, against its bound
/// ([`OUTBOUND_BYTES`]). The connection's handles add each frame's bytes as
/// they queue it ([`OriginQueue::send`]); the write side takes a frame's bytes
/// off as it takes the frame, never below zero ([`QueuedBytes::take`]). The
/// connection's own replies, which are small, are not added, so the count is
/// never more than the queue holds.
#[derive(Clone)]
pub(crate) struct QueuedBytes {
    held: Arc<AtomicUsize>,
    max: usize,
}

impl QueuedBytes {
    /// A count of nothing, bound at `max` bytes: [`OUTBOUND_BYTES`], or a
    /// test's.
    pub(crate) fn new(max: usize) -> Self {
        Self {
            held: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    /// `msg` as the text frame the socket carries
    /// ([`text_frame`](super::text_frame)), for a frame the write side takes
    /// off the queue: its bytes leave the count, as [`frame_len`] added them.
    pub(super) fn take(&self, msg: &ServerMsg) -> Option<Message> {
        let frame = super::text_frame(msg)?;
        if let Message::Text(text) = &frame {
            self.taken(text.len());
        }
        Some(frame)
    }

    /// A frame of `len` bytes has left the queue.
    fn taken(&self, len: usize) {
        let _ = self
            .held
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                Some(held.saturating_sub(len))
            });
    }
}

#[cfg(test)]
impl QueuedBytes {
    /// What the queue holds, in bytes.
    pub(super) fn held(&self) -> usize {
        self.held.load(Ordering::Acquire)
    }
}

/// The bytes `msg` takes as the text frame the socket carries
/// ([`text_frame`](super::text_frame)), counted without building it: 0 for a
/// frame that does not serialise, which the write side skips.
pub(super) fn frame_len(msg: &ServerMsg) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    match serde_json::to_writer(&mut count, msg) {
        Ok(()) => count.0,
        Err(_) => 0,
    }
}

/// A device origin's frames that its socket's full queue dropped, for one
/// session: one line at most every [`DROP_LINE_EVERY`], with the count since
/// the last.
#[derive(Default)]
struct DropLine(std::sync::Mutex<Dropped>);

#[derive(Default)]
struct Dropped {
    /// When the last line was written.
    written: Option<std::time::Instant>,
    /// The frames dropped since.
    since: u64,
}

impl OriginQueue {
    /// A tunnel client's own socket: `tx` is its queue, `bytes` what the queue
    /// holds, and `write_side` the socket's write side, which a full queue
    /// ends.
    pub(crate) fn tunnel_client(
        tunnel_client_id: ObjectId,
        tx: mpsc::Sender<ServerMsg>,
        bytes: QueuedBytes,
        write_side: tokio::task::AbortHandle,
    ) -> Self {
        Self {
            tx,
            full: WhenFull::End(Arc::new(ClientEnd {
                tunnel_client_id,
                write_side,
                ended: AtomicBool::new(false),
                bytes,
            })),
            session: None,
        }
    }

    /// The agent socket of a device that originates sessions: `tx` is that
    /// socket's queue, the Hub's, whose full queue drops the frame.
    pub(crate) fn device_origin(agent_id: ObjectId, tx: mpsc::Sender<ServerMsg>) -> Self {
        Self {
            tx,
            full: WhenFull::Drop {
                agent_id,
                line: Arc::default(),
            },
            session: None,
        }
    }

    /// The same queue, for `session`'s frames: its lines name the session, and
    /// a device origin's drops write their line for each session on its own.
    pub(crate) fn for_session(&self, session: ObjectId) -> Self {
        let full = match &self.full {
            WhenFull::End(end) => WhenFull::End(end.clone()),
            WhenFull::Drop { agent_id, .. } => WhenFull::Drop {
                agent_id: *agent_id,
                line: Arc::default(),
            },
        };
        Self {
            tx: self.tx.clone(),
            full,
            session: Some(session),
        }
    }

    /// Put `msg` on the connection's queue, and return at once. A queue that
    /// holds [`OUTBOUND_CAP`] frames, or for a tunnel client would hold more
    /// than [`OUTBOUND_BYTES`] with this one, is full: it ends a tunnel
    /// client's socket, once, and drops a device origin's frame.
    pub(crate) fn send(&self, msg: ServerMsg) -> Pushed {
        match &self.full {
            WhenFull::End(end) => end.send(&self.tx, msg, self.session),
            WhenFull::Drop { agent_id, line } => match self.tx.try_send(msg) {
                Ok(()) => Pushed::Queued,
                Err(TrySendError::Full(_)) => {
                    line.dropped(*agent_id, self.session);
                    Pushed::Full
                }
                Err(TrySendError::Closed(_)) => Pushed::Closed,
            },
        }
    }

    /// FR-158 P2b — whether this handle puts its frames on `tx`'s channel: a
    /// claim whose connection went before its session was adopted removes the
    /// session's reply path only while it is still that connection's.
    pub(crate) fn same_channel(&self, tx: &mpsc::Sender<ServerMsg>) -> bool {
        self.tx.same_channel(tx)
    }

    /// FR-162 P3 — the connection this queue feeds has ended. A tunnel
    /// client's own loop says so as it leaves, ahead of everything its end
    /// gives back. From here no frame is queued for it, and
    /// [`is_open`](Self::is_open) answers `false` whether or not its write
    /// side has let the receiver go yet. Nothing for a device origin's
    /// queue: that connection is the device's own.
    pub(crate) fn close(&self) {
        if let WhenFull::End(end) = &self.full {
            end.ended.store(true, Ordering::Release);
        }
    }

    /// FR-162 P3 — whether the connection this queue feeds still drains it.
    /// A tunnel client's loop says its end itself ([`close`](Self::close)),
    /// and the receiver goes with the connection's write side after it.
    pub(crate) fn is_open(&self) -> bool {
        let ended = match &self.full {
            WhenFull::End(end) => end.ended.load(Ordering::Acquire),
            WhenFull::Drop { .. } => false,
        };
        !ended && !self.tx.is_closed()
    }
}

impl ClientEnd {
    /// [`OriginQueue::send`] on a tunnel client's own socket.
    fn send(
        &self,
        tx: &mpsc::Sender<ServerMsg>,
        msg: ServerMsg,
        session: Option<ObjectId>,
    ) -> Pushed {
        if self.ended.load(Ordering::Acquire) {
            return Pushed::Closed;
        }
        let len = frame_len(&msg);
        let held = self.bytes.held.fetch_add(len, Ordering::AcqRel);
        if held > 0 && held.saturating_add(len) > self.bytes.max {
            self.bytes.taken(len);
            return self.end(session, "bytes");
        }
        match tx.try_send(msg) {
            Ok(()) => Pushed::Queued,
            Err(e) => {
                self.bytes.taken(len);
                match e {
                    TrySendError::Full(_) => self.end(session, "frames"),
                    // The write side has ended.
                    TrySendError::Closed(_) => Pushed::Closed,
                }
            }
        }
    }

    /// The first full queue ends the socket: one line, and the write side
    /// ends, so the connection loop leaves through its teardown. Every later
    /// frame finds the socket ended.
    fn end(&self, session: Option<ObjectId>, full: &'static str) -> Pushed {
        if self.ended.swap(true, Ordering::AcqRel) {
            return Pushed::Closed;
        }
        let tunnel_client_id = self.tunnel_client_id;
        match session {
            Some(session_id) => info!(
                %tunnel_client_id, %session_id, full,
                "a frame for the tunnel-client WS found its queue full; ending it as a lost link"
            ),
            None => info!(
                %tunnel_client_id, full,
                "a frame for the tunnel-client WS found its queue full; ending it as a lost link"
            ),
        }
        self.write_side.abort();
        Pushed::Full
    }
}

impl DropLine {
    /// One more frame dropped: the line, unless one was written within
    /// [`DROP_LINE_EVERY`].
    fn dropped(&self, agent_id: ObjectId, session: Option<ObjectId>) {
        let now = std::time::Instant::now();
        let dropped = {
            let mut d = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            d.since += 1;
            if d.written
                .is_some_and(|at| now.duration_since(at) < DROP_LINE_EVERY)
            {
                return;
            }
            d.written = Some(now);
            std::mem::take(&mut d.since)
        };
        match session {
            Some(session_id) => warn!(
                %agent_id, %session_id, dropped,
                "a frame for a session the device originates found its socket's queue full; dropped"
            ),
            None => warn!(
                %agent_id, dropped,
                "a frame for a session the device originates found its socket's queue full; dropped"
            ),
        }
    }
}
