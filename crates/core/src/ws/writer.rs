// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4657 — a user connection's one writer, its queue and its send deadline.
//!
//! Each user socket (`/ws` with no `role`, the browser's) has a task of its
//! own, [`write_side`], that alone writes to it, and a bounded queue in front
//! of that task. A delivery hands its message to the connection's
//! [`WsSender`], which puts it on the queue and returns; the writer sends it.
//! A full queue, or a write that has not completed within the send deadline,
//! ends the connection as a lost link. The writer also sends the server's Ping
//! every [`USER_SOCKET_PING_EVERY`] (#4600), and the read loop
//! (`crates/api/src/ws/handler.rs`) ends a connection that has delivered no
//! frame for [`USER_SOCKET_SILENT_PERIODS`] of them.
//!
//! #4675 — an agent socket (`crates/modules/fleet/src/socket.rs`) runs the same
//! writer with no Ping period, a queue that drops a message that does not fit
//! ([`WsSender::dropping`]) and a send deadline that grows with the frame
//! ([`SendDeadline::scaled`]).
//!
//! FR-158 P2b — a message that must not be dropped waits for room instead
//! ([`WsSender::send_when_room`]), through a handle that does not hold the
//! queue open ([`WeakWsSender`]).

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::ws::Message;
use futures::{Sink, SinkExt};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

/// #4600 — the server's Ping on a user socket, which its writer sends every
/// period. 30 s, as on a tunnel client's socket (`TUNNEL_PING_EVERY`) and the
/// DERP socket (`DERP_KEEPALIVE`, whose note records the 300 s idle timeout of
/// the proxy in front of the pods): ten periods inside it. A browser answers
/// each Ping in its network stack, whatever the page's own timers do, in a
/// tab in the background too.
pub const USER_SOCKET_PING_EVERY: Duration = Duration::from_secs(30);

/// #4600 — how many Ping periods with no frame from the client end a user
/// socket, as a lost link: 90 s. A tab delivers a frame every period (its
/// browser answers each Ping, and the page sends its own `ping` every 30 s,
/// `ui/src/stores/ws.ts`), so a late or lost frame never ends it, and a
/// connection whose client went without closing (a laptop that slept, a NAT
/// that dropped its mapping) ends 90 s after its last frame. The page dials
/// again 3 s after any close.
pub const USER_SOCKET_SILENT_PERIODS: u32 = 3;

/// #4657 — how long one write to a user socket may take. A write that has not
/// completed by then ends the connection as a lost link ([`write_side`]).
///
/// A write completes once the socket has taken its frame: for a tab that
/// reads, within the time its link takes to carry that frame. The largest
/// frame here is a chat message near the request body limit (axum's default,
/// 2 MiB), which a link of about 0.56 Mbit/s carries in 30 s. Every other
/// frame the server sends on this socket is far smaller: the call's signalling
/// and the remote-control replies are tens of KB at most, and a
/// `device:presence` batch holds about 100 bytes for each device that changed
/// in its window. And with the Ping's own 30 s, the longest gap between two
/// Pings, a period and then a write, stays inside the receive deadline
/// (30 + 30 < 90 s) for a client that only answers them.
pub const USER_SOCKET_SEND_DEADLINE: Duration = Duration::from_secs(30);

/// #4657 — how many messages a user connection's queue holds. A delivery that
/// finds it full ends the connection as a lost link ([`WsSender::send`]).
///
/// It holds the largest burst a tab gets while its writer sends the first of
/// it on a slow link:
/// - a pod restart, when every tab dials again within seconds: sized for one
///   event for each user who reconnects, to every connection on the pod, 4,000
///   slots on a pod of 4,000 users. Today's are fewer: fleet's `device:presence`
///   comes once a tenant per batch window (`rc.presence_batch_ms`), however
///   many devices reconnect;
/// - a conference join, which queues `media:transport_created` and one
///   `media:new_producer` for each producer already in the room in one go:
///   about 300 for a meeting of 100 (the largest plan's
///   `video_max_participants`) with a microphone, a camera and a shared screen
///   each;
/// - a remote-control session's signalling: at most the 64 the Hub's own queue
///   to a tab holds (`SERVER_TX_CAPACITY`, `crates/modules/fleet/src/hub.rs`).
///
/// 4,096 = 4,000 + 96 holds the first, over 13 times the second (4,096 / 300)
/// and 64 times the third (4,096 / 64). Their bytes have a bound of their own,
/// [`USER_SOCKET_QUEUE_BYTES`]. A queue costs nothing until it fills: tokio
/// allocates its slots 32 at a time.
pub const USER_SOCKET_QUEUE: usize = 4096;

/// #4657 — how many bytes a user connection's queue holds, so each
/// connection's queue has a memory bound whatever its messages' sizes. The
/// largest message a tab gets is a chat message near the request body limit
/// (axum's default, 2 MiB): 16 MiB = 8 × 2 MiB holds eight of them behind the
/// one the writer is sending. A message that would take a queue that holds
/// anything past it ends the connection, as a full queue does; an empty queue
/// takes one message of any size.
pub const USER_SOCKET_QUEUE_BYTES: usize = 16 << 20;

/// How long [`end_writer`] gives a connection's writer to end once asked. The
/// writer ends at once, giving up a write in progress; the bound is for one
/// that does not, which is then aborted.
pub const WRITER_ENDS_WITHIN: Duration = Duration::from_secs(1);

/// The Ping period and the receive deadline a user socket runs:
/// [`USER_SOCKET_PING_EVERY`] and [`USER_SOCKET_SILENT_PERIODS`] of it, or a
/// test's period (`rc.user_socket_ping_every`, which no deployment can set).
pub fn keepalive(rc: &roomler_ai_config::RcSettings) -> (Duration, Duration) {
    let every = rc.user_socket_ping_every.unwrap_or(USER_SOCKET_PING_EVERY);
    (every, every * USER_SOCKET_SILENT_PERIODS)
}

/// The send deadline a user socket runs: [`USER_SOCKET_SEND_DEADLINE`], or a
/// test's (`rc.user_socket_send_deadline`, which no deployment can set).
pub fn send_deadline(rc: &roomler_ai_config::RcSettings) -> Duration {
    rc.user_socket_send_deadline
        .unwrap_or(USER_SOCKET_SEND_DEADLINE)
}

/// #4675 — how long one write may take ([`write_side`]). A fixed deadline
/// gives every frame its base, as a user socket's does. A scaled one adds the
/// time the frame's bytes take at its floor rate, so a large frame gets the
/// time a slow link needs to carry it, and a small one gets the base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendDeadline {
    base: Duration,
    floor_bytes_per_sec: Option<NonZeroU32>,
}

impl SendDeadline {
    /// `base` for every frame.
    pub const fn fixed(base: Duration) -> Self {
        Self {
            base,
            floor_bytes_per_sec: None,
        }
    }

    /// `base`, plus a frame's bytes at `floor_bytes_per_sec`.
    pub const fn scaled(base: Duration, floor_bytes_per_sec: NonZeroU32) -> Self {
        Self {
            base,
            floor_bytes_per_sec: Some(floor_bytes_per_sec),
        }
    }

    /// The deadline for one write of a frame of `len` bytes.
    pub fn for_len(&self, len: usize) -> Duration {
        let Some(floor) = self.floor_bytes_per_sec else {
            return self.base;
        };
        let millis =
            u64::try_from(len).unwrap_or(u64::MAX).saturating_mul(1000) / u64::from(floor.get());
        self.base.saturating_add(Duration::from_millis(millis))
    }
}

/// The connection is live.
const LIVE: u8 = 0;
/// A delivery found the queue full: the connection ends.
const FULL: u8 = 1;
/// The server ended the connection.
const ENDED: u8 = 2;

/// What a connection's handles and its writer share.
struct Shared {
    /// What the queue holds, in bytes.
    bytes: AtomicUsize,
    /// [`USER_SOCKET_QUEUE_BYTES`], or a test's.
    max_bytes: usize,
    /// A message that does not fit is dropped and the connection stays
    /// ([`WsSender::dropping`]); otherwise it ends the connection.
    drops: bool,
    /// [`LIVE`], then [`FULL`] or [`ENDED`]: set once, by the first end.
    state: AtomicU8,
    /// Wakes the writer for that end.
    end: Notify,
    /// Wakes every send that waits for the queue's bytes
    /// ([`WsSender::send_when_room`]) each time the writer takes a message.
    taken: Notify,
}

/// A user connection's handle, as `WsStorage` keeps it: cheap to clone, and
/// every clone names the same connection ([`WsSender::same`]). A delivery
/// puts its message on the connection's queue with [`WsSender::send`].
#[derive(Clone)]
pub struct WsSender {
    queue: mpsc::Sender<Message>,
    shared: Arc<Shared>,
}

/// FR-158 P2b — a connection's handle that does not hold its queue open
/// ([`WsSender::downgrade`]): once every [`WsSender`] has gone the queue
/// closes as it would without this handle, and [`WeakWsSender::upgrade`]
/// answers `None`.
#[derive(Clone)]
pub struct WeakWsSender {
    queue: mpsc::WeakSender<Message>,
    shared: Arc<Shared>,
}

impl WeakWsSender {
    /// The connection's handle, while any [`WsSender`] of it is left. Held,
    /// it holds the queue open as every [`WsSender`] does.
    pub fn upgrade(&self) -> Option<WsSender> {
        Some(WsSender {
            queue: self.queue.upgrade()?,
            shared: self.shared.clone(),
        })
    }
}

/// The other end of a connection's queue, which its writer reads.
pub struct Queue {
    queue: mpsc::Receiver<Message>,
    shared: Arc<Shared>,
}

/// What became of a message handed to a connection ([`WsSender::send`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queued {
    /// It is on the queue, and the writer sends it.
    Yes,
    /// The queue was full: this message ended the connection, and was not
    /// queued.
    Full,
    /// #4675 — the queue was full, on a queue that drops
    /// ([`WsSender::dropping`]): this message was not queued, and the
    /// connection stays.
    Dropped,
    /// The connection has ended, or is ending: the message was not queued.
    Ended,
}

/// Why a connection's writer ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteEnd {
    /// A write failed, or did not complete within the send deadline
    /// (`timed_out`): a lost link.
    Lost { timed_out: bool },
    /// A delivery found the queue full: a lost link.
    Full,
    /// The server ended the connection ([`WsSender::end`]).
    Ended,
    /// Every handle has gone, so nothing can be queued any more.
    QueueClosed,
}

impl WsSender {
    /// A connection's handle, and the queue its writer reads:
    /// [`USER_SOCKET_QUEUE`] messages and [`USER_SOCKET_QUEUE_BYTES`].
    pub fn new() -> (Self, Queue) {
        Self::with_limits(USER_SOCKET_QUEUE, USER_SOCKET_QUEUE_BYTES)
    }

    /// [`WsSender::new`], with a queue of `messages` and `bytes`: the tests'
    /// small ones.
    pub fn with_limits(messages: usize, bytes: usize) -> (Self, Queue) {
        Self::make(messages, bytes, false)
    }

    /// #4675 — a connection's handle, and a queue of `messages` and `bytes`
    /// that drops a message that does not fit ([`Queued::Dropped`]) and keeps
    /// the connection, as a bounded channel's `try_send` does. An empty queue
    /// still takes one message of any size. The agent socket's.
    pub fn dropping(messages: usize, bytes: usize) -> (Self, Queue) {
        Self::make(messages, bytes, true)
    }

    fn make(messages: usize, bytes: usize, drops: bool) -> (Self, Queue) {
        let (tx, rx) = mpsc::channel(messages);
        let shared = Arc::new(Shared {
            bytes: AtomicUsize::new(0),
            max_bytes: bytes,
            drops,
            state: AtomicU8::new(LIVE),
            end: Notify::new(),
            taken: Notify::new(),
        });
        (
            Self {
                queue: tx,
                shared: shared.clone(),
            },
            Queue { queue: rx, shared },
        )
    }

    /// Put `msg` on the connection's queue, and return. A queue that holds
    /// [`USER_SOCKET_QUEUE`] messages, or would hold more than its bytes with
    /// this one, ends the connection: the message is not queued, and the
    /// writer ends at once, with [`WriteEnd::Full`]. On a queue that drops
    /// ([`WsSender::dropping`]) the message is not queued either, and the
    /// connection stays ([`Queued::Dropped`]).
    pub fn send(&self, msg: Message) -> Queued {
        if self.shared.state.load(Ordering::Acquire) != LIVE {
            return Queued::Ended;
        }
        let len = weight(&msg);
        let held = self.shared.bytes.fetch_add(len, Ordering::AcqRel);
        if held > 0 && held + len > self.shared.max_bytes {
            self.shared.bytes.fetch_sub(len, Ordering::AcqRel);
            return self.full();
        }
        match self.queue.try_send(msg) {
            Ok(()) => Queued::Yes,
            Err(e) => {
                self.shared.bytes.fetch_sub(len, Ordering::AcqRel);
                match e {
                    TrySendError::Full(_) => self.full(),
                    // The writer has ended.
                    TrySendError::Closed(_) => Queued::Ended,
                }
            }
        }
    }

    /// FR-158 P2b — put `msg` on the connection's queue once the queue has
    /// room for it, on a queue that drops or not: a queue that holds its
    /// messages, or would hold more than its bytes with this one, is waited
    /// on until its writer takes a message. The waits take their slots in
    /// the order they began. [`Queued::Yes`] once queued, behind what the
    /// queue held; [`Queued::Ended`] when the connection has ended, or ends
    /// while this waits. It never ends the connection and never drops the
    /// message: its caller bounds the wait, and a wait cut short queues
    /// nothing.
    pub async fn send_when_room(&self, msg: Message) -> Queued {
        if self.shared.state.load(Ordering::Acquire) != LIVE {
            return Queued::Ended;
        }
        let len = weight(&msg);
        // A slot. The writer's end closes the queue, which ends the wait.
        let Ok(permit) = self.queue.reserve().await else {
            return Queued::Ended;
        };
        loop {
            if self.shared.state.load(Ordering::Acquire) != LIVE {
                return Queued::Ended;
            }
            // Listening before the bytes are read, so a take between the
            // two still wakes this wait.
            let taken = self.shared.taken.notified();
            tokio::pin!(taken);
            taken.as_mut().enable();
            let held = self.shared.bytes.fetch_add(len, Ordering::AcqRel);
            if held == 0 || held + len <= self.shared.max_bytes {
                permit.send(msg);
                return Queued::Yes;
            }
            self.shared.bytes.fetch_sub(len, Ordering::AcqRel);
            tokio::select! {
                () = taken => {}
                () = self.queue.closed() => return Queued::Ended,
            }
        }
    }

    /// FR-158 P2b — a handle on this connection that does not hold its
    /// queue open ([`WeakWsSender`]).
    pub fn downgrade(&self) -> WeakWsSender {
        WeakWsSender {
            queue: self.queue.downgrade(),
            shared: self.shared.clone(),
        }
    }

    /// A message that found the queue full: dropped on a queue that drops,
    /// the connection's end on any other.
    fn full(&self) -> Queued {
        if self.shared.drops {
            Queued::Dropped
        } else {
            self.end_with(FULL)
        }
    }

    /// End the connection: its writer gives up a write in progress and ends
    /// at once, with [`WriteEnd::Ended`].
    pub fn end(&self) {
        self.end_with(ENDED);
    }

    /// The connection's first end sets `why` ([`FULL`] or [`ENDED`]), once,
    /// and wakes the writer. [`Queued::Full`] to the delivery that found the
    /// queue full; [`Queued::Ended`] to every other.
    fn end_with(&self, why: u8) -> Queued {
        let first = self
            .shared
            .state
            .compare_exchange(LIVE, why, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if !first {
            return Queued::Ended;
        }
        self.shared.end.notify_one();
        if why == FULL {
            Queued::Full
        } else {
            Queued::Ended
        }
    }

    /// Do `self` and `other` name the same connection?
    pub fn same(&self, other: &WsSender) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }
}

impl Queue {
    /// The writer's end once the connection has ended: [`WriteEnd::Full`] or
    /// [`WriteEnd::Ended`], as its first end was.
    fn end(&self) -> WriteEnd {
        match self.shared.state.load(Ordering::Acquire) {
            FULL => WriteEnd::Full,
            _ => WriteEnd::Ended,
        }
    }

    /// The writer took `msg` off the queue: its bytes leave the queue's
    /// count, and every send waiting for them is woken.
    fn took(&self, msg: &Message) {
        self.shared.bytes.fetch_sub(weight(msg), Ordering::AcqRel);
        self.shared.taken.notify_waiters();
    }
}

#[cfg(test)]
impl Queue {
    /// The next message on the queue, if any: the one its writer would send
    /// next.
    pub(crate) fn try_recv(&mut self) -> Option<Message> {
        self.queue.try_recv().ok()
    }

    /// What the writer does with the next message: takes it off the queue.
    pub(crate) fn take(&mut self) -> Option<Message> {
        let msg = self.queue.try_recv().ok()?;
        self.took(&msg);
        Some(msg)
    }
}

/// What a message counts against its queue's bytes: its payload.
fn weight(msg: &Message) -> usize {
    match msg {
        Message::Text(text) => text.len(),
        Message::Binary(data) | Message::Ping(data) | Message::Pong(data) => data.len(),
        Message::Close(_) => 0,
    }
}

/// #4657 — the one writer of a socket, which owns its sink. It writes the
/// queue's messages in order, and with a period, the server's Ping every
/// `ping_every` (#4600); with none, no Ping (#4675). Each write completes
/// within `deadline`'s time for its frame ([`SendDeadline::for_len`]), or the
/// writer ends with [`WriteEnd::Lost`]; an end ([`WsSender::send`] on a full
/// queue that does not drop, [`WsSender::end`]) ends it at once, a write in
/// progress given up. The read loop selects on this task, so any end of it
/// ends the connection.
pub async fn write_side<S>(
    mut sink: S,
    mut queue: Queue,
    ping_every: Option<Duration>,
    deadline: SendDeadline,
) -> WriteEnd
where
    S: Sink<Message> + Unpin,
{
    // The first Ping one period in, then one each period; a period that ends
    // during a write sends its Ping once the write is done.
    let mut tick = ping_every.map(|every| {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick
    });
    loop {
        let frame = tokio::select! {
            // The end first: what is still queued is given up with it. Then
            // the Ping, which goes out each period however much is queued.
            biased;
            () = queue.shared.end.notified() => return queue.end(),
            () = next_ping(&mut tick) => Message::Ping(axum::body::Bytes::new()),
            msg = queue.queue.recv() => match msg {
                Some(msg) => {
                    queue.took(&msg);
                    msg
                }
                None => return WriteEnd::QueueClosed,
            },
        };
        let within = deadline.for_len(weight(&frame));
        tokio::select! {
            // The end gives up a write in progress.
            biased;
            () = queue.shared.end.notified() => return queue.end(),
            written = tokio::time::timeout(within, sink.send(frame)) => match written {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return WriteEnd::Lost { timed_out: false },
                Err(_) => return WriteEnd::Lost { timed_out: true },
            },
        }
    }
}

/// The end of `tick`'s next period, or never, with no period.
async fn next_ping(tick: &mut Option<tokio::time::Interval>) {
    match tick {
        Some(tick) => {
            tick.tick().await;
        }
        None => std::future::pending().await,
    }
}

/// End a connection's writer that has not ended: ask it ([`WsSender::end`]),
/// and abort it if it has not ended within [`WRITER_ENDS_WITHIN`]. Its end, or
/// `None` once aborted.
pub async fn end_writer(sender: &WsSender, mut writer: JoinHandle<WriteEnd>) -> Option<WriteEnd> {
    sender.end();
    match tokio::time::timeout(WRITER_ENDS_WITHIN, &mut writer).await {
        Ok(ended) => ended.ok(),
        Err(_) => {
            writer.abort();
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use tokio::time::{Instant, timeout};

    /// The send deadline and the periods the cells below run.
    const BOUND: Duration = Duration::from_millis(200);
    /// What a cell allows the runtime on top of a bound.
    const SLACK: Duration = Duration::from_secs(1);
    /// Longer than any cell waits.
    const WAIT: Duration = Duration::from_secs(5);
    /// A period or a deadline no cell reaches.
    const HOUR: Duration = Duration::from_secs(3600);

    /// The same deadline for every frame.
    fn fixed(deadline: Duration) -> SendDeadline {
        SendDeadline::fixed(deadline)
    }

    /// A sink whose writes never complete.
    struct NeverWrites;

    impl Sink<Message> for NeverWrites {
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

    /// A message, numbered.
    fn text(n: usize) -> Message {
        Message::text(format!("{{\"n\":{n}}}"))
    }

    /// A message of `len` bytes.
    fn sized(len: usize) -> Message {
        Message::text("x".repeat(len))
    }

    /// Wait until the writer has taken everything on the queue.
    async fn taken(sender: &WsSender) {
        timeout(WAIT, async {
            while sender.queue.capacity() < sender.queue.max_capacity() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the writer takes what is queued");
    }

    /// A deployment pings every 30 s, ends a socket silent for 90 s and gives
    /// each write 30 s. Only a test's settings replace them, and the deadline
    /// stays three of the test's periods.
    #[test]
    fn a_deployment_pings_every_30_s_ends_a_silent_socket_at_90_s_and_gives_each_write_30_s() {
        let mut rc = roomler_ai_config::RcSettings::default();
        assert_eq!(
            keepalive(&rc),
            (Duration::from_secs(30), Duration::from_secs(90))
        );
        assert_eq!(send_deadline(&rc), Duration::from_secs(30));
        rc.user_socket_ping_every = Some(Duration::from_millis(400));
        rc.user_socket_send_deadline = Some(Duration::from_millis(250));
        assert_eq!(
            keepalive(&rc),
            (Duration::from_millis(400), Duration::from_millis(1200))
        );
        assert_eq!(send_deadline(&rc), Duration::from_millis(250));
    }

    #[tokio::test]
    async fn a_write_that_does_not_complete_within_the_deadline_ends_the_connection() {
        let (sender, queue) = WsSender::new();
        let started = Instant::now();
        let writer = tokio::spawn(write_side(NeverWrites, queue, Some(HOUR), fixed(BOUND)));
        assert_eq!(sender.send(text(0)), Queued::Yes);

        let ended = timeout(BOUND + SLACK, writer)
            .await
            .expect("the writer ends within the deadline")
            .unwrap();

        assert_eq!(ended, WriteEnd::Lost { timed_out: true });
        assert!(started.elapsed() >= BOUND, "the write had its deadline");
        assert_eq!(
            sender.send(text(1)),
            Queued::Ended,
            "an ended connection takes nothing more"
        );
    }

    #[tokio::test]
    async fn a_write_that_fails_ends_the_connection() {
        let (sink, written) = futures::channel::mpsc::unbounded::<Message>();
        drop(written);
        let (sender, queue) = WsSender::new();
        let writer = tokio::spawn(write_side(sink, queue, Some(HOUR), fixed(HOUR)));
        assert_eq!(sender.send(text(0)), Queued::Yes);

        let ended = timeout(WAIT, writer)
            .await
            .expect("the writer ends at its failed write")
            .unwrap();

        assert_eq!(ended, WriteEnd::Lost { timed_out: false });
    }

    #[tokio::test]
    async fn a_ping_that_does_not_complete_within_the_deadline_ends_the_connection() {
        let (_sender, queue) = WsSender::new();
        let started = Instant::now();

        let ended = timeout(
            2 * BOUND + SLACK,
            write_side(NeverWrites, queue, Some(BOUND), fixed(BOUND)),
        )
        .await
        .expect("the writer ends within the period and the deadline");

        assert_eq!(ended, WriteEnd::Lost { timed_out: true });
        assert!(
            started.elapsed() >= 2 * BOUND,
            "the Ping goes one period in and has its deadline"
        );
    }

    /// The first Ping goes one period in, then one each period, while nothing
    /// else is written.
    #[tokio::test]
    async fn the_ping_goes_out_every_period() {
        let (sink, mut written) = futures::channel::mpsc::unbounded::<Message>();
        let (_sender, queue) = WsSender::new();
        let period = BOUND / 2;
        let started = Instant::now();
        let writer = tokio::spawn(write_side(sink, queue, Some(period), fixed(HOUR)));

        for k in 1..=5u32 {
            let frame = timeout(period + SLACK, written.next())
                .await
                .expect("a Ping each period")
                .expect("the writer runs");
            assert!(matches!(frame, Message::Ping(_)), "Ping {k}: {frame:?}");
            assert!(
                started.elapsed() >= period * k,
                "Ping {k} came {:?} in",
                started.elapsed()
            );
        }
        writer.abort();
    }

    /// #4675 — with no Ping period the writer sends no Ping: over six of the
    /// other cells' periods it writes the queue's messages, in order, and
    /// nothing else.
    #[tokio::test]
    async fn the_writer_sends_no_ping_without_a_period() {
        let (sink, written) = futures::channel::mpsc::unbounded::<Message>();
        let (sender, queue) = WsSender::new();
        let writer = tokio::spawn(write_side(sink, queue, None, fixed(HOUR)));
        let period = BOUND / 2;
        let mut sent = Vec::new();
        let started = Instant::now();
        while started.elapsed() < 6 * period {
            let msg = text(sent.len());
            sent.push(msg.clone());
            assert_eq!(sender.send(msg), Queued::Yes);
            tokio::time::sleep(period / 5).await;
        }
        taken(&sender).await;
        drop(sender);

        let ended = timeout(WAIT, writer)
            .await
            .expect("the writer ends with its last handle")
            .unwrap();
        assert_eq!(ended, WriteEnd::QueueClosed);
        let frames: Vec<Message> = written.collect().await;
        assert_eq!(frames, sent, "the queue's messages, in order, and no Ping");
    }

    /// #4675 — a fixed deadline gives every frame its base, whatever its
    /// size: a write of a large frame that does not complete ends the
    /// connection at the base.
    #[tokio::test]
    async fn a_fixed_deadline_gives_every_frame_its_base() {
        let deadline = fixed(BOUND);
        for len in [0, 1, 1 << 20, usize::MAX] {
            assert_eq!(deadline.for_len(len), BOUND, "{len} bytes");
        }
        let (sender, queue) = WsSender::new();
        let started = Instant::now();
        let writer = tokio::spawn(write_side(NeverWrites, queue, None, deadline));
        assert_eq!(sender.send(sized(1 << 20)), Queued::Yes);

        let ended = timeout(BOUND + SLACK, writer)
            .await
            .expect("the writer ends at the base")
            .unwrap();

        assert_eq!(ended, WriteEnd::Lost { timed_out: true });
        assert!(started.elapsed() >= BOUND, "the write had its deadline");
    }

    /// #4675 — a scaled deadline gives a frame its base plus the time its
    /// bytes take at the floor: a small frame gets the base, and a large one
    /// more.
    #[tokio::test]
    async fn a_scaled_deadline_gives_a_large_frame_more_time_and_a_small_frame_the_base() {
        // 1,000 bytes a second.
        let deadline = SendDeadline::scaled(BOUND, NonZeroU32::new(1000).unwrap());
        assert_eq!(deadline.for_len(0), BOUND);
        assert_eq!(deadline.for_len(1), BOUND + Duration::from_millis(1));
        assert_eq!(deadline.for_len(3000), BOUND + Duration::from_secs(3));
        assert!(deadline.for_len(usize::MAX) > BOUND + HOUR);

        // A small frame's write that does not complete ends at the base.
        let (sender, queue) = WsSender::new();
        let started = Instant::now();
        let writer = tokio::spawn(write_side(NeverWrites, queue, None, deadline));
        assert_eq!(sender.send(sized(1)), Queued::Yes);
        let ended = timeout(BOUND + SLACK, writer)
            .await
            .expect("a small frame's write ends at the base")
            .unwrap();
        assert_eq!(ended, WriteEnd::Lost { timed_out: true });
        assert!(started.elapsed() >= BOUND, "the write had its deadline");

        // A frame of 600 bytes gets 600 ms on top.
        let longer = BOUND + Duration::from_millis(600);
        let (sender, queue) = WsSender::new();
        let started = Instant::now();
        let writer = tokio::spawn(write_side(NeverWrites, queue, None, deadline));
        assert_eq!(sender.send(sized(600)), Queued::Yes);
        let ended = timeout(longer + SLACK, writer)
            .await
            .expect("a large frame's write ends at its deadline")
            .unwrap();
        assert_eq!(ended, WriteEnd::Lost { timed_out: true });
        assert!(
            started.elapsed() >= longer,
            "the large frame had the base and its bytes' time: {:?}",
            started.elapsed()
        );
    }

    /// #4675 — a queue that drops, of two, behind a write that never
    /// completes: the writer takes the first message, and two more fill the
    /// queue. Every later one is dropped and the connection stays: the writer
    /// is still in its write, and the server's end still ends it.
    #[tokio::test]
    async fn a_full_queue_that_drops_keeps_the_connection() {
        let (sender, queue) = WsSender::dropping(2, USER_SOCKET_QUEUE_BYTES);
        let writer = tokio::spawn(write_side(NeverWrites, queue, None, fixed(HOUR)));
        assert_eq!(sender.send(text(0)), Queued::Yes);
        taken(&sender).await;
        assert_eq!(sender.send(text(1)), Queued::Yes);
        assert_eq!(sender.send(text(2)), Queued::Yes);

        for n in 3..10 {
            assert_eq!(sender.send(text(n)), Queued::Dropped, "message {n}");
        }
        tokio::task::yield_now().await;
        assert!(!writer.is_finished(), "the connection stays");

        sender.end();
        let ended = timeout(SLACK, writer)
            .await
            .expect("the server's end ends the writer at once")
            .unwrap();
        assert_eq!(ended, WriteEnd::Ended);
    }

    /// #4675 — a queue that drops, of 100 bytes, behind a write that never
    /// completes: an empty queue takes a message of any size, and a message
    /// that would take the queue past its bytes is dropped, the connection
    /// staying.
    #[tokio::test]
    async fn a_queue_that_drops_keeps_its_bytes_and_an_empty_one_takes_any_size() {
        let (sender, queue) = WsSender::dropping(64, 100);
        let writer = tokio::spawn(write_side(NeverWrites, queue, None, fixed(HOUR)));
        assert_eq!(
            sender.send(sized(1000)),
            Queued::Yes,
            "any size, when empty"
        );
        taken(&sender).await;
        assert_eq!(sender.send(sized(60)), Queued::Yes);
        assert_eq!(sender.send(sized(40)), Queued::Yes);

        assert_eq!(sender.send(sized(1)), Queued::Dropped);
        tokio::task::yield_now().await;
        assert!(!writer.is_finished(), "the connection stays");
        writer.abort();
    }

    /// A queue of two, and a writer whose write never completes: it takes the
    /// first message and holds it, and two more fill the queue. The next one
    /// ends the connection at once, its writer's write given up, and every
    /// later one finds it ended.
    #[tokio::test]
    async fn a_full_queue_ends_the_connection_once() {
        let (sender, queue) = WsSender::with_limits(2, USER_SOCKET_QUEUE_BYTES);
        let writer = tokio::spawn(write_side(NeverWrites, queue, Some(HOUR), fixed(HOUR)));
        assert_eq!(sender.send(text(0)), Queued::Yes);
        taken(&sender).await;
        assert_eq!(sender.send(text(1)), Queued::Yes);
        assert_eq!(sender.send(text(2)), Queued::Yes);

        assert_eq!(
            sender.send(text(3)),
            Queued::Full,
            "the message that finds the queue full ends the connection"
        );
        let ended = timeout(SLACK, writer)
            .await
            .expect("the writer ends at once")
            .unwrap();
        assert_eq!(ended, WriteEnd::Full);
        for n in 4..10 {
            assert_eq!(sender.send(text(n)), Queued::Ended, "the end comes once");
        }
    }

    /// A queue of 100 bytes, behind a write that never completes: a message
    /// that would take it past 100 ends the connection, once.
    #[tokio::test]
    async fn a_queue_past_its_bytes_ends_the_connection_once() {
        let (sender, queue) = WsSender::with_limits(64, 100);
        let writer = tokio::spawn(write_side(NeverWrites, queue, Some(HOUR), fixed(HOUR)));
        assert_eq!(sender.send(sized(80)), Queued::Yes);
        taken(&sender).await;
        assert_eq!(sender.send(sized(60)), Queued::Yes);
        assert_eq!(sender.send(sized(40)), Queued::Yes);

        assert_eq!(
            sender.send(sized(1)),
            Queued::Full,
            "the message that takes the queue past its bytes ends the connection"
        );
        let ended = timeout(SLACK, writer)
            .await
            .expect("the writer ends at once")
            .unwrap();
        assert_eq!(ended, WriteEnd::Full);
        assert_eq!(sender.send(sized(1)), Queued::Ended, "the end comes once");
    }

    /// An empty queue takes one message of any size, the bytes bound
    /// notwithstanding, and the writer sends it.
    #[tokio::test]
    async fn an_empty_queue_takes_a_message_of_any_size() {
        let (sink, mut written) = futures::channel::mpsc::unbounded::<Message>();
        let (sender, queue) = WsSender::with_limits(64, 100);
        let writer = tokio::spawn(write_side(sink, queue, Some(HOUR), fixed(HOUR)));
        for _ in 0..3 {
            assert_eq!(sender.send(sized(1000)), Queued::Yes);
            let frame = timeout(WAIT, written.next())
                .await
                .expect("the writer sends it")
                .expect("the writer runs");
            assert!(matches!(&frame, Message::Text(t) if t.len() == 1000));
        }
        assert!(!writer.is_finished(), "nothing ended the connection");
        writer.abort();
    }

    /// A healthy writer: its sink takes every write. Past six deadlines it has
    /// not ended, it has written every message in order, and it ends when its
    /// last handle goes.
    #[tokio::test]
    async fn a_healthy_writer_is_never_ended_early() {
        let (sink, written) = futures::channel::mpsc::unbounded::<Message>();
        let (sender, queue) = WsSender::new();
        let writer = tokio::spawn(write_side(sink, queue, Some(BOUND / 2), fixed(BOUND)));
        let mut sent = Vec::new();
        let started = Instant::now();
        while started.elapsed() < 6 * BOUND {
            let msg = text(sent.len());
            sent.push(msg.clone());
            assert_eq!(sender.send(msg), Queued::Yes);
            tokio::time::sleep(BOUND / 10).await;
        }
        assert!(
            !writer.is_finished(),
            "a healthy writer ran past six deadlines"
        );
        taken(&sender).await;
        drop(sender);

        let ended = timeout(WAIT, writer)
            .await
            .expect("the writer ends with its last handle")
            .unwrap();
        assert_eq!(ended, WriteEnd::QueueClosed);
        let texts: Vec<Message> = written
            .filter(|m| std::future::ready(matches!(m, Message::Text(_))))
            .collect()
            .await;
        assert_eq!(texts, sent, "every message is written, in order");
    }

    /// The server's end, while a write is in progress: the writer gives the
    /// write up and ends at once, and the connection takes nothing more.
    #[tokio::test]
    async fn the_servers_end_ends_the_writer_at_once() {
        let (sender, queue) = WsSender::new();
        let writer = tokio::spawn(write_side(NeverWrites, queue, Some(HOUR), fixed(HOUR)));
        assert_eq!(sender.send(text(0)), Queued::Yes);
        taken(&sender).await;

        sender.end();
        let ended = timeout(SLACK, writer)
            .await
            .expect("the writer ends at once")
            .unwrap();

        assert_eq!(ended, WriteEnd::Ended);
        assert_eq!(sender.send(text(1)), Queued::Ended);
    }

    /// `end_writer` asks the writer, which ends at once, so nothing is
    /// aborted; a task that does not end is aborted within the bound.
    #[tokio::test]
    async fn end_writer_ends_a_writer_and_aborts_one_that_does_not_end() {
        let (sender, queue) = WsSender::new();
        let writer = tokio::spawn(write_side(NeverWrites, queue, Some(HOUR), fixed(HOUR)));
        assert_eq!(sender.send(text(0)), Queued::Yes);
        taken(&sender).await;
        let ended = timeout(SLACK, end_writer(&sender, writer))
            .await
            .expect("the writer ends at once");
        assert_eq!(ended, Some(WriteEnd::Ended));

        let (sender, _queue) = WsSender::new();
        let task: JoinHandle<WriteEnd> = tokio::spawn(futures::future::pending());
        let aborted = task.abort_handle();
        let started = Instant::now();
        let ended = timeout(WRITER_ENDS_WITHIN + SLACK, end_writer(&sender, task))
            .await
            .expect("end_writer returns within its bound");
        assert_eq!(ended, None);
        assert!(started.elapsed() >= WRITER_ENDS_WITHIN);
        timeout(SLACK, async {
            while !aborted.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the task is aborted");
    }

    /// FR-158 P2b — on a full queue of two, a send that waits for room waits
    /// until the writer takes a message, then queues its message behind the
    /// ones the queue held, on a queue that drops (where a plain send is
    /// dropped meanwhile) and on one that does not (where it ends nothing).
    #[tokio::test]
    async fn a_send_that_waits_for_room_is_queued_once_the_writer_takes_a_message() {
        for drops in [true, false] {
            let (sender, mut queue) = if drops {
                WsSender::dropping(2, USER_SOCKET_QUEUE_BYTES)
            } else {
                WsSender::with_limits(2, USER_SOCKET_QUEUE_BYTES)
            };
            assert_eq!(sender.send(text(0)), Queued::Yes);
            assert_eq!(sender.send(text(1)), Queued::Yes);
            let waiting = sender.send_when_room(text(2));
            tokio::pin!(waiting);
            assert!(
                futures::poll!(waiting.as_mut()).is_pending(),
                "drops {drops}: it waits while the queue is full"
            );
            if drops {
                assert_eq!(
                    sender.send(text(9)),
                    Queued::Dropped,
                    "a plain send meanwhile"
                );
            }
            assert!(
                futures::poll!(waiting.as_mut()).is_pending(),
                "drops {drops}: still full"
            );

            assert_eq!(queue.take(), Some(text(0)));
            assert_eq!(
                futures::poll!(waiting.as_mut()),
                std::task::Poll::Ready(Queued::Yes),
                "drops {drops}: queued once the writer took a message"
            );
            assert_eq!(queue.take(), Some(text(1)));
            assert_eq!(queue.take(), Some(text(2)), "drops {drops}: behind them");
            assert_eq!(queue.take(), None);
            assert_eq!(
                sender.send(text(3)),
                Queued::Yes,
                "drops {drops}: the connection stays"
            );
        }
    }

    /// FR-158 P2b — on a queue of 100 bytes that holds 100, a send that
    /// waits for room waits until the writer takes a message.
    #[tokio::test]
    async fn a_send_that_waits_for_the_queues_bytes_is_queued_once_the_writer_takes_a_message() {
        let (sender, mut queue) = WsSender::dropping(64, 100);
        assert_eq!(sender.send(sized(60)), Queued::Yes);
        assert_eq!(sender.send(sized(40)), Queued::Yes);
        let waiting = sender.send_when_room(sized(1));
        tokio::pin!(waiting);
        assert!(
            futures::poll!(waiting.as_mut()).is_pending(),
            "it waits while the bytes are full"
        );
        assert!(matches!(queue.take(), Some(Message::Text(t)) if t.len() == 60));
        assert_eq!(
            futures::poll!(waiting.as_mut()),
            std::task::Poll::Ready(Queued::Yes)
        );
    }

    /// FR-158 P2b — a send that waits for room answers `Ended` on a
    /// connection that has ended, and on one whose writer ends while it
    /// waits, by its writer's end or the server's.
    #[tokio::test]
    async fn a_send_that_waits_for_room_answers_ended_on_an_ended_connection() {
        let (sender, _queue) = WsSender::dropping(2, USER_SOCKET_QUEUE_BYTES);
        sender.end();
        assert_eq!(sender.send_when_room(text(0)).await, Queued::Ended);

        // The writer's end, while the send waits.
        let (sender, queue) = WsSender::dropping(1, USER_SOCKET_QUEUE_BYTES);
        assert_eq!(sender.send(text(0)), Queued::Yes);
        let waiting = sender.send_when_room(text(1));
        tokio::pin!(waiting);
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        drop(queue);
        assert_eq!(
            futures::poll!(waiting.as_mut()),
            std::task::Poll::Ready(Queued::Ended)
        );

        // The server's end of a writer in a write that never completes.
        let (sender, queue) = WsSender::dropping(1, USER_SOCKET_QUEUE_BYTES);
        let writer = tokio::spawn(write_side(NeverWrites, queue, None, fixed(HOUR)));
        assert_eq!(sender.send(text(0)), Queued::Yes);
        taken(&sender).await;
        assert_eq!(sender.send(text(1)), Queued::Yes);
        let waiting = tokio::spawn({
            let sender = sender.clone();
            async move { sender.send_when_room(text(2)).await }
        });
        sender.end();
        assert_eq!(
            timeout(WAIT, writer)
                .await
                .expect("the writer ends")
                .unwrap(),
            WriteEnd::Ended
        );
        assert_eq!(
            timeout(WAIT, waiting)
                .await
                .expect("the wait ends")
                .unwrap(),
            Queued::Ended
        );
    }

    /// FR-158 P2b — a weak handle never holds the queue open: once the last
    /// handle has gone, the writer ends with the queue as before, and the
    /// weak handle reaches nothing.
    #[tokio::test]
    async fn a_weak_handle_does_not_hold_the_queue_open() {
        let (sink, mut written) = futures::channel::mpsc::unbounded::<Message>();
        let (sender, queue) = WsSender::dropping(4, USER_SOCKET_QUEUE_BYTES);
        let writer = tokio::spawn(write_side(sink, queue, None, fixed(HOUR)));
        let weak = sender.downgrade();
        let upgraded = weak.upgrade().expect("a handle is left");
        assert_eq!(upgraded.send_when_room(text(0)).await, Queued::Yes);
        assert_eq!(
            timeout(WAIT, written.next()).await.expect("written"),
            Some(text(0))
        );
        drop(upgraded);
        drop(sender);
        let ended = timeout(WAIT, writer)
            .await
            .expect("the writer ends with its last handle")
            .unwrap();
        assert_eq!(ended, WriteEnd::QueueClosed);
        assert!(weak.upgrade().is_none(), "the weak handle reaches nothing");
    }
}
