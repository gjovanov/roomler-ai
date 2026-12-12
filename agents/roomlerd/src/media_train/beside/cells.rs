// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! The machine beside a stream over the vendored SCTP and the shaped link of
//! `media_delivery`, in real time. These are measurements, not CI gates
//! (D44): each runs alone, and its numbers go into `docs/rate-control.md`.
//!
//! `cargo test -p roomlerd --lib media_train::beside::cells::<name> --
//! --ignored --exact --nocapture`
//!
//! A cell opens a session on its link and runs a synthetic stream under the
//! link's rate. The pump makes a frame at the stream's rate every frame
//! interval and ticks a [`RateGovernor`] before it, as the pumps do; its
//! capacity gate skips a frame while the send channel (the pumps' depth) is
//! full, and its watermark sheds one while the channel's buffered bytes are
//! over the VP9-444 pump's relay watermark, each a governor event as in the
//! pumps. A send task writes each frame in 16 KiB messages, as the pumps'
//! send tasks do (`peer.rs`, `SCTP_CHUNK_SIZE`). After [`WARM`] of the stream
//! alone, the writer steps the machine every [`TICK`] with the association's
//! clock and gauges and what it saw, writes its padding on `rc-probe`, steers
//! the pacer to its pace, and at its stop runs its [`Exit`] a step a tick.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use bytes::Bytes;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use webrtc::sctp::association::Association;
use webrtc::sctp::association::delivery::DeliveryClock;
use webrtc::sctp::association::gauges::GaugeReader;
use webrtc::sctp::association::windows::WindowHandle;
use webrtc::sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;
use webrtc::sctp::stream::Stream;

use super::*;
use crate::encode::governor::{AppliedBitrate, GateSkip, GovernorFlags, RateGovernor};
use crate::media_delivery::shaped_link::{self, FromMark, OpenPath, Outages, ShapedConn};
use crate::media_train::cells::TURN;

/// The writer's step: the probe task's tick (`media_probe`).
const TICK: Duration = Duration::from_millis(1);

/// The stream alone before the first probe, from the link's start: the
/// session's least and the stream's rate are read over it.
const WARM: Duration = Duration::from_secs(4);

/// The send task's message (`peer.rs`, `SCTP_CHUNK_SIZE`).
const SLICE: usize = 16 * 1024;

/// The harness's full packet: 1,228 bytes of SCTP packet, 1,200 of them
/// payload (D42).
const PAYLOAD: u64 = 1_200;
const PACKET: u64 = 1_228;

/// A frame whose bytes waited this long in SCTP's pending queue was held.
const HELD: Duration = Duration::from_millis(5);

/// The pumps' send channels on a constrained transport: VP9 4:4:4's, and
/// FFmpeg's (`peer.rs`).
const VP9_DEPTH: usize = 2;
const FFMPEG_DEPTH: usize = 4;

/// The VP9-444 pump's watermark on the channel's buffered bytes on a
/// constrained transport (`peer.rs`, `dc_buffered_high`).
const WATERMARK: usize = 256 * 1024;

/// How long E3's control arm runs the stream alone: a probe's longest.
const ALONE: Duration = DEADLINE;

/// When a cell's burst or step comes, after the probe's first step: within
/// its third round at 80 ms, before the queue stands.
const MID_PROBE: Duration = Duration::from_millis(200);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The link a cell runs on. The agent's direction is the one read.
#[derive(Debug, Clone, Copy)]
enum Link {
    /// `bps` each way, `rtt`, a queue of `queue` at each end.
    Plain {
        bps: u64,
        rtt: Duration,
        queue: Duration,
    },
    /// As `Plain`, and the agent's direction loses every `every`-th packet
    /// that carries a full DATA chunk: UDP over a lossy carrier.
    Lossy {
        bps: u64,
        rtt: Duration,
        queue: Duration,
        every: u64,
    },
    /// As `Plain`, behind a first hop of `hop` bytes that holds a write while
    /// it is full, as a socket does: D51's TURN over TCP, where SCTP sees no
    /// loss and the queue reads only as acknowledgement delay (O11).
    Tcp {
        bps: u64,
        rtt: Duration,
        queue: Duration,
        hop: u64,
    },
    /// O23's policer: a token bucket filled at `bps` and `depth` bytes deep,
    /// ahead of a `wire` link whose queue (1 s) never fills.
    Policed {
        wire: u64,
        rtt: Duration,
        bps: u64,
        depth: u64,
    },
    /// As `Plain`, and the agent's direction goes at `to` from `at` after
    /// the link's start, for good.
    Stepped {
        bps: u64,
        rtt: Duration,
        queue: Duration,
        at: Duration,
        to: u64,
    },
    /// As `Plain`, and the whole link stops for `len` at `at` after its
    /// start, and again every `at` after that.
    Outage {
        bps: u64,
        rtt: Duration,
        queue: Duration,
        at: Duration,
        len: Duration,
    },
    /// FR-148 D98 — as `Plain`, and the acknowledgement clock stops once:
    /// `len` from `at` after the link's start, what reaches the held ends
    /// waits, and reaches them at its end (the first packet) and 5 ms after
    /// (the rest), while the bottleneck's queue drains.
    Held {
        bps: u64,
        rtt: Duration,
        queue: Duration,
        at: Duration,
        len: Duration,
        ends: Held,
    },
    /// FR-148 D98 — as `Plain`, and the return path stops once, as `Held`'s
    /// `Return` does, where the probe arms it ([`Gap`]) rather than at a
    /// time.
    Armed {
        bps: u64,
        rtt: Duration,
        queue: Duration,
        gap: Gap,
    },
}

/// FR-148 D98 — the gap a [`Link::Armed`] cell's probe arms. It comes at the
/// writer's first step at which the probe's pipe, less J's two messages,
/// holds [`ARM_OVER`] of what the link carries over the least, with no more
/// in flight than the pipe: the padding stops at the pipe, so a sample of
/// the gap reads J/s at most (pipe − 2 messages)/(C·least), and only a pipe
/// that far over the link's lets it read over the bar. A probe that stops
/// first arms no gap and reads nothing of one. The return path then holds
/// what reaches the agent for `len`, the first packet to its end and the
/// rest 5 ms after. With `still`, the stream makes no frame from the probe's
/// reach of the link (its pipe at what the link carries over the least) to
/// its stop: no frame is blocked in the gap. With `stands`, the writer and
/// the pump stand through it, as the harness's whole process stood still in
/// its stalls: no step and no frame, the frame due in it made at its end,
/// while the link delivers and the receiver acknowledges.
#[derive(Debug, Clone, Copy)]
struct Gap {
    len: Duration,
    still: bool,
    stands: bool,
}

/// FR-148 D98 — where a [`Gap`] arms, as `(numerator, denominator)`: the
/// probe's pipe, less J's two messages, at 1.10 times what the link carries
/// over the least or more.
const ARM_OVER: (u64, u64) = (11, 10);

/// FR-148 D98 — which ends a [`Link::Held`] stall holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// What reaches the agent: a return path's gap
    /// (`shaped_link::shaped_stalled`).
    Return,
    /// What reaches either end: the receiver's and the return's, as the
    /// harness's own stalls held both (`shaped_link::shaped_held`).
    Both,
}

impl Link {
    /// The link's two ends; a stall it makes is armed in `slot`.
    fn ends(self, t0: Instant, slot: &Arc<shaped_link::StallSlot>) -> (ShapedConn, ShapedConn) {
        match self {
            Link::Plain { bps, rtt, queue } => shaped_link::shaped(bps, rtt / 2, queue),
            Link::Lossy {
                bps,
                rtt,
                queue,
                every,
            } => shaped_link::shaped_lossy(bps, rtt / 2, queue, every),
            Link::Tcp {
                bps,
                rtt,
                queue,
                hop,
            } => {
                let (agent, viewer) = shaped_link::shaped(bps, rtt / 2, queue);
                (agent.with_hop(hop), viewer)
            }
            Link::Policed {
                wire,
                rtt,
                bps,
                depth,
            } => {
                let (agent, viewer) = shaped_link::shaped(wire, rtt / 2, Duration::from_secs(1));
                (agent.with_policer(bps, depth), viewer)
            }
            Link::Stepped {
                bps,
                rtt,
                queue,
                at,
                to,
            } => {
                let (agent, viewer) = shaped_link::shaped(bps, rtt / 2, queue);
                (agent.with_step(t0 + at, to), viewer)
            }
            Link::Outage {
                bps,
                rtt,
                queue,
                at,
                len,
            } => shaped_link::shaped_outaged(bps, rtt / 2, queue, Outages { t0, every: at, len }),
            Link::Held {
                bps,
                rtt,
                queue,
                at,
                len,
                ends,
            } => {
                slot.arm(shaped_link::HostStall { from: t0 + at, len });
                let slot = Arc::clone(slot);
                match ends {
                    Held::Return => shaped_link::shaped_stalled(bps, rtt / 2, queue, slot),
                    Held::Both => shaped_link::shaped_held(bps, rtt / 2, queue, slot),
                }
            }
            Link::Armed {
                bps, rtt, queue, ..
            } => shaped_link::shaped_stalled(bps, rtt / 2, queue, Arc::clone(slot)),
        }
    }

    /// The gap the probe arms, on a [`Link::Armed`].
    fn gap(self) -> Option<Gap> {
        match self {
            Link::Armed { gap, .. } => Some(gap),
            _ => None,
        }
    }

    /// The SCTP payload the agent's direction carries a second (D42): the
    /// policer's rate behind a policer, and the rate before a step.
    fn payload_bps(self) -> u64 {
        let bps = match self {
            Link::Plain { bps, .. }
            | Link::Lossy { bps, .. }
            | Link::Tcp { bps, .. }
            | Link::Policed { bps, .. }
            | Link::Stepped { bps, .. }
            | Link::Outage { bps, .. }
            | Link::Held { bps, .. }
            | Link::Armed { bps, .. } => bps,
        };
        bps * PAYLOAD / PACKET
    }

    /// After a step, the step's rate; the link's otherwise.
    fn stepped_payload_bps(self) -> u64 {
        match self {
            Link::Stepped { to, .. } => to * PAYLOAD / PACKET,
            other => other.payload_bps(),
        }
    }

    fn rtt(self) -> Duration {
        match self {
            Link::Plain { rtt, .. }
            | Link::Lossy { rtt, .. }
            | Link::Tcp { rtt, .. }
            | Link::Policed { rtt, .. }
            | Link::Stepped { rtt, .. }
            | Link::Outage { rtt, .. }
            | Link::Held { rtt, .. }
            | Link::Armed { rtt, .. } => rtt,
        }
    }
}

/// What the pump makes mid-probe, this long after the probe's first step.
#[derive(Debug, Clone, Copy)]
enum Burst {
    /// One key frame, `frames` frames long.
    Key { at: Duration, frames: u64 },
    /// Frames `times` the stream's frame, for `len`: a scroll.
    Scroll {
        at: Duration,
        times: u64,
        len: Duration,
    },
}

/// One cell: the link, the stream and what the probe is told.
#[derive(Debug, Clone, Copy)]
struct Cell {
    name: &'static str,
    link: Link,
    /// The stream: payload bits a second, in frames at `fps`.
    stream_bps: u64,
    fps: u32,
    /// The want's top: payload bits a second.
    top_bps: u64,
    /// The pump's send channel's depth.
    depth: usize,
    burst: Option<Burst>,
    /// The room rule (D94, P3-2 item 5) as built: the cap leaves the next
    /// frame's room above the pipe, and a frame with no room stops the
    /// probe. Off (E3's fail-first arm), the probe is told no frame and hears
    /// no `no_room`.
    room: bool,
    /// A probe runs; without one (E3's control) the stream runs alone for
    /// [`ALONE`] after [`WARM`].
    probe: bool,
}

impl Cell {
    /// A stream at half the link's payload rate, 30 frames a second (10 under
    /// 1 Mbit/s), a top at twice the link, at the VP9 pump's depth.
    fn on(name: &'static str, link: Link) -> Self {
        let c = link.payload_bps();
        Self {
            name,
            link,
            stream_bps: c / 2,
            fps: if c < 1_000_000 { 10 } else { 30 },
            top_bps: 2 * c,
            depth: VP9_DEPTH,
            burst: None,
            room: true,
            probe: true,
        }
    }

    /// The stream's frame, bytes.
    fn frame(&self) -> u64 {
        self.stream_bps / 8 / u64::from(self.fps)
    }
}

/// One frame the pump handed to the send channel, and what became of it.
#[derive(Debug, Clone, Copy)]
struct Frame {
    handed: Instant,
    key: bool,
    /// Whether it fit under the in-flight cap when the send task took it
    /// (as [`Beside::fits`] answers); `None` before.
    fits: Option<bool>,
    /// The place of its last byte on the association's axis (acknowledged,
    /// in flight and pending bytes) once it was written, and when.
    end: Option<u64>,
    written: Option<Instant>,
    /// When its last byte had left the pending queue, and when it was
    /// acknowledged.
    left: Option<Instant>,
    acked: Option<Instant>,
    /// The writer's steps at which it waited in the pending queue while what
    /// was in flight stood at the probe's cap: the pacer held it.
    capped: u32,
}

impl Frame {
    fn handed(at: Instant, key: bool) -> Self {
        Self {
            handed: at,
            key,
            fits: None,
            end: None,
            written: None,
            left: None,
            acked: None,
            capped: 0,
        }
    }
}

/// What the pump counts.
#[derive(Debug, Default)]
struct PumpCounts {
    /// Frames the capacity gate skipped (the send channel full), and frames
    /// the watermark shed.
    skips: AtomicU64,
    overflows: AtomicU64,
    /// The most frames the send channel held.
    channel_peak: AtomicU64,
    /// The governor's moves down: on a skip, a shed, or at a tick.
    decreases: AtomicU64,
}

/// What the session tells the pump at any time: to stop, at the close; and,
/// for a [`Gap`], to make no frame while `still` is set, and to stand until
/// the time `stand` holds.
#[derive(Debug, Default)]
struct Told {
    stop: AtomicBool,
    still: AtomicBool,
    stand: StdMutex<Option<Instant>>,
}

/// FR-148 D98 — where a probe armed its [`Gap`]: ms into the probe, and its
/// pipe and what was in flight at that step.
#[derive(Debug, Clone, Copy)]
struct Armed {
    into: Duration,
    pipe: u64,
    inflight: u64,
}

/// FR-148 D98 — the sample with the best J/s a step took from the gap's
/// start on: that rate, bytes a second, its lo and its delay.
#[derive(Debug, Clone, Copy)]
struct Best {
    bps: u64,
    lo: u64,
    delay: Duration,
}

fn is_decrease(applied: &AppliedBitrate) -> bool {
    applied.why.to_string().contains("decrease")
}

/// The session: the association over the link, the stream and `rc-probe`.
struct Session {
    cell: Cell,
    t0: Instant,
    agent: Association,
    viewer: Arc<Association>,
    conn: Arc<ShapedConn>,
    probe: Arc<Stream>,
    clock: DeliveryClock,
    gauges: GaugeReader,
    windows: WindowHandle,
    frames: Arc<StdMutex<Vec<Frame>>>,
    /// The first frame not yet acknowledged.
    unacked: usize,
    counts: Arc<PumpCounts>,
    /// The cap the send task reads for [`Frame::fits`]; `u64::MAX` while no
    /// probe runs.
    cap: Arc<AtomicU64>,
    /// When the running probe took its first step, for the pump's burst.
    probe_t0: Arc<StdMutex<Option<Instant>>>,
    /// What the pump is told: to stop, at the close.
    told: Arc<Told>,
    /// FR-148 D98 — where the link's stall is armed ([`Gap`]).
    held: Arc<shaped_link::StallSlot>,
    /// The session's least acknowledgement delay, every tick's.
    least: Option<Duration>,
    /// The acknowledged bytes at each tick of the last 2.25 s.
    acked: VecDeque<(Instant, u64)>,
}

impl Session {
    async fn open(cell: Cell) -> Self {
        let t0 = Instant::now();
        let held = Arc::new(shaped_link::StallSlot::default());
        let (a, b) = cell.link.ends(t0, &held);
        let conn = Arc::new(a);
        let (agent, viewer) = shaped_link::pair_opened(
            conn.clone(),
            Arc::new(b),
            0,
            OpenPath::InitAck,
            Arc::default(),
        )
        .await;
        let video = agent
            .open_stream(1, PayloadProtocolIdentifier::Binary)
            .await
            .unwrap();
        let probe = agent
            .open_stream(2, PayloadProtocolIdentifier::Binary)
            .await
            .unwrap();
        let session = Self {
            cell,
            t0,
            clock: agent.delivery_clock(),
            gauges: agent.gauges(),
            windows: agent.windows(),
            agent,
            viewer,
            conn,
            probe,
            frames: Arc::default(),
            unacked: 0,
            counts: Arc::default(),
            cap: Arc::new(AtomicU64::new(u64::MAX)),
            probe_t0: Arc::default(),
            told: Arc::default(),
            held,
            least: None,
            acked: VecDeque::new(),
        };
        let (tx, rx) = mpsc::channel(cell.depth);
        tokio::spawn(pump(
            cell,
            tx,
            Arc::clone(&video),
            Arc::clone(&session.frames),
            Arc::clone(&session.counts),
            Arc::clone(&session.probe_t0),
            Arc::clone(&session.told),
        ));
        tokio::spawn(send(
            video,
            rx,
            Arc::clone(&session.frames),
            session.agent.gauges(),
            session.agent.delivery_clock(),
            Arc::clone(&session.cap),
        ));
        session
    }

    /// The gauges and the clock at one tick, the session's least and rate
    /// kept from them. The only reader that takes the gauges.
    fn read(&mut self) -> (Gauges, Delivery) {
        let g = self.gauges.take();
        let d = self.clock.read();
        if let Some(s) = g.ack_delay_min {
            self.least = Some(self.least.map_or(s, |l| l.min(s)));
        }
        let now = Instant::now();
        self.acked.push_back((now, d.acked_bytes));
        while self
            .acked
            .front()
            .is_some_and(|&(t, _)| now.saturating_duration_since(t) > ms(2_250))
        {
            self.acked.pop_front();
        }
        (g, d)
    }

    /// The stream's rate as the in-flight budget reads it
    /// (`media_inflight`, `RATE_WINDOW` and `RATE_HOLD`): the most of the
    /// acknowledgement clock's 1 s counts over the last 2 s, bits a second,
    /// at a grain of 250 ms. Every stream of the association counts, a
    /// probe's padding included.
    fn budget_rate(&self) -> u64 {
        let Some(&(now, acked_now)) = self.acked.back() else {
            return 0;
        };
        let at = |back: Duration| {
            self.acked
                .iter()
                .find(|&&(t, _)| t + back >= now)
                .map(|&(_, a)| a)
        };
        let mut most = 0;
        for k in 0..=4u32 {
            let end = ms(250) * k;
            let to = if k == 0 { Some(acked_now) } else { at(end) };
            if let (Some(to), Some(from)) = (to, at(end + Duration::from_secs(1))) {
                most = most.max(to.saturating_sub(from));
            }
        }
        most * 8
    }

    /// The acknowledgement clock's newest figure as the in-flight budget
    /// reads it (`media_inflight::Budget::newest`, D95's R1″): its bytes
    /// from the newest count a second old or older to now, and that span.
    fn newest(&self) -> (u64, Duration) {
        let second = Duration::from_secs(1);
        let Some(&(now, acked_now)) = self.acked.back() else {
            return (0, second);
        };
        self.acked
            .iter()
            .rev()
            .find(|&&(t, _)| t + second <= now)
            .or(self.acked.front())
            .map_or((0, second), |&(t, a)| {
                (
                    acked_now.saturating_sub(a),
                    now.saturating_duration_since(t).max(second),
                )
            })
    }

    /// The stream alone until `until` after the link's start.
    async fn alone_until(&mut self, until: Duration) {
        while self.t0.elapsed() < until {
            self.read();
            self.note_frames(false);
            tokio::time::sleep(TICK).await;
        }
    }

    /// At a tick: the frames whose last byte left the pending queue or was
    /// acknowledged, and, while a probe's cap binds (`capped`), the frames
    /// it holds there.
    fn note_frames(&mut self, capped: bool) {
        let now = Instant::now();
        let acked = self.clock.read().acked_bytes;
        let sent = acked.saturating_add(self.gauges.peek().inflight_bytes);
        let mut list = self.frames.lock().unwrap();
        while list.get(self.unacked).is_some_and(|f| f.acked.is_some()) {
            self.unacked += 1;
        }
        for f in list[self.unacked..].iter_mut() {
            let Some(end) = f.end else { break };
            if f.left.is_none() {
                if sent >= end {
                    f.left = Some(now);
                } else if capped {
                    f.capped += 1;
                }
            }
            if f.acked.is_none() && acked >= end {
                f.acked = Some(now);
            }
        }
    }

    /// One probe beside the stream, from its first step to the end of its
    /// exit. With `burst`, the cell's burst comes in it.
    async fn probe(&mut self, given: Given, burst: bool) -> Run {
        let snapshot = self
            .windows
            .snapshot()
            .await
            .expect("the association's windows");
        let mut beside = Beside::new(self.gauges.peek().max_payload, given);
        let budget = beside.budget();
        let message = Bytes::from(vec![0x7e; beside.message_len()]);
        let msg = message.len() as u64;
        let frame = self.cell.frame();
        let (mut handed, mut taken) = {
            let list = self.frames.lock().unwrap();
            let taken = list
                .iter()
                .rposition(|f| f.fits.is_some())
                .map_or(0, |i| i + 1);
            (list.len(), taken)
        };
        let alone = self.conn.since_mark();
        self.conn.mark();
        let pacing = Pacing::on(self.agent.pacer());
        let started = Instant::now();
        if burst {
            *self.probe_t0.lock().unwrap() = Some(started);
        }
        let mut rounds = Vec::new();
        let mut event_at = None;
        let mut steps = Steps::default();
        // FR-148 D98: the gap the probe arms ([`Gap`]), and whether its pipe
        // has held what the link carries over the least.
        let gap = self.cell.link.gap();
        let link_least = bytes_in(self.cell.link.payload_bps() / 8, given.least);
        let mut reached = false;
        let mut armed: Option<Armed> = None;
        let mut best: Option<Best> = None;
        let probed = loop {
            let at = self.t0.elapsed();
            let (g, d) = self.read();
            if armed.is_some()
                && let Some(s) = g.ack_sample_min
            {
                let bps = rate(s.inflight.saturating_sub(2 * msg), s.delay);
                if best.is_none_or(|b| bps > b.bps) {
                    best = Some(Best {
                        bps,
                        lo: s.inflight,
                        delay: s.delay,
                    });
                }
            }
            let mut events = Events::default();
            {
                let list = self.frames.lock().unwrap();
                for f in &list[handed..] {
                    if f.key {
                        events.key_frame = true;
                        event_at.get_or_insert(f.handed);
                    }
                }
                handed = list.len();
                while let Some(f) = list.get(taken)
                    && let Some(fits) = f.fits
                {
                    if !fits && self.cell.room {
                        events.no_room = true;
                        event_at.get_or_insert(f.handed);
                    }
                    taken += 1;
                }
            }
            let capped = beside
                .pace()
                .and_then(|p| p.cap)
                .is_some_and(|cap| g.pending_bytes > 0 && g.inflight_bytes >= cap);
            self.note_frames(capped);
            let seen = Seen {
                frame: if self.cell.room { frame } else { 0 },
                events,
            };
            let before = (
                beside.train.rounds,
                beside.target,
                beside.round_offered,
                beside.train.round.at,
            );
            let step = beside.step(at, &d, &g, seen);
            if beside.train.rounds != before.0 {
                rounds.push(Kept {
                    target: before.1,
                    offered: beside.round_offered.saturating_sub(before.2),
                    span: beside.train.round.at.saturating_sub(before.3),
                });
            }
            match step {
                BesideStep::Write(n) => {
                    if let Some(pace) = beside.pace() {
                        pacing.follow(Some(pace));
                        self.cap.store(beside.cap(), Ordering::SeqCst);
                    }
                    steps.note(n, &g, &beside);
                    if n > 0 {
                        self.probe.write(&message).await.unwrap();
                    }
                    // FR-148 D98: the gap, armed at the first step whose pipe,
                    // less J's two messages, holds ARM_OVER of the link's
                    // bytes over the least, with nothing of a frame in flight
                    // over the pipe.
                    if let Some(gap) = gap
                        && armed.is_none()
                    {
                        if !reached && beside.pipe >= link_least {
                            reached = true;
                            if gap.still {
                                self.told.still.store(true, Ordering::SeqCst);
                            }
                        }
                        let over = beside.pipe.saturating_sub(2 * msg) * ARM_OVER.1;
                        if over >= link_least * ARM_OVER.0 && g.inflight_bytes <= beside.pipe {
                            let now = Instant::now();
                            self.held.arm(shaped_link::HostStall {
                                from: now,
                                len: gap.len,
                            });
                            armed = Some(Armed {
                                into: started.elapsed(),
                                pipe: beside.pipe,
                                inflight: g.inflight_bytes,
                            });
                            if gap.stands {
                                let until = now + gap.len;
                                *self.told.stand.lock().unwrap() = Some(until);
                                tokio::time::sleep_until(tokio::time::Instant::from_std(until))
                                    .await;
                                continue;
                            }
                        }
                    }
                }
                BesideStep::Stopped(p) => break *p,
            }
            tokio::time::sleep(TICK).await;
        };
        let stopped = Instant::now();
        self.told.still.store(false, Ordering::SeqCst);
        *self.told.stand.lock().unwrap() = None;
        self.cap.store(u64::MAX, Ordering::SeqCst);
        let link = self.conn.since_mark();
        // The exit, a step a tick: the window lowered, and the pacer off.
        let mut exit = Exit::new(snapshot, pacing);
        let exited = loop {
            let at = self.t0.elapsed();
            self.read();
            self.note_frames(false);
            if let Some(e) = exit.step(at, |to| self.windows.try_lower(to)) {
                break e;
            }
            tokio::time::sleep(TICK).await;
        };
        assert!(!self.agent.pacer().is_on(), "the exit turned the pacer off");
        *self.probe_t0.lock().unwrap() = None;
        Run {
            given,
            budget,
            msg,
            started,
            stopped,
            probed,
            exited,
            alone,
            link,
            rounds,
            steps,
            event_to_stop: event_at.map(|e| stopped.saturating_duration_since(e)),
            armed,
            best,
        }
    }

    /// What the stream's frames handed between `from` and `to` did.
    fn stream_between(&self, from: Instant, to: Instant) -> StreamRead {
        let list = self.frames.lock().unwrap();
        stream_read(list.iter().filter(|f| f.handed >= from && f.handed <= to))
    }

    async fn close(self) {
        self.told.stop.store(true, Ordering::SeqCst);
        let _ = self.agent.close().await;
        let _ = self.viewer.close().await;
    }
}

/// What `frames` did.
fn stream_read<'a>(frames: impl Iterator<Item = &'a Frame>) -> StreamRead {
    let mut read = StreamRead::default();
    let mut latencies = Vec::new();
    for f in frames {
        read.frames += 1;
        let waited = match (f.written, f.left) {
            (Some(w), Some(l)) => l.saturating_duration_since(w),
            (Some(w), None) => Instant::now().saturating_duration_since(w),
            _ => Duration::ZERO,
        };
        read.longest_pending = read.longest_pending.max(waited);
        read.held += u32::from(waited >= HELD);
        read.capped += u32::from(f.capped > 0);
        read.longest_capped = read.longest_capped.max(f.capped);
        if let Some(a) = f.acked {
            latencies.push(a.saturating_duration_since(f.handed));
        }
    }
    latencies.sort();
    read.latency_p50 = latencies
        .get(latencies.len() / 2)
        .copied()
        .unwrap_or_default();
    read.latency_max = latencies.last().copied().unwrap_or_default();
    read
}

/// The pump: a frame every frame interval, at the stream's rate and, in the
/// probe's span, as the cell's burst makes it; the governor ticked before
/// each, as the pumps tick it; a full send channel skips the frame
/// (`GateSkip::Backpressure`), and buffered bytes over the watermark shed it
/// (`on_send_overflow`), as the VP9-444 pump does both.
async fn pump(
    cell: Cell,
    tx: mpsc::Sender<(usize, Bytes)>,
    video: Arc<Stream>,
    frames: Arc<StdMutex<Vec<Frame>>>,
    counts: Arc<PumpCounts>,
    probe_t0: Arc<StdMutex<Option<Instant>>>,
    told: Arc<Told>,
) {
    let mut governor = RateGovernor::new(
        cell.fps,
        cell.depth,
        GovernorFlags::default(),
        0,
        None,
        Instant::now(),
    );
    let ceiling = u32::try_from(2 * cell.stream_bps).unwrap_or(u32::MAX);
    let floor = u32::try_from(cell.stream_bps / 4).unwrap_or(u32::MAX);
    let normal = cell.frame();
    let decreased = |applied: Option<AppliedBitrate>| {
        if applied.is_some_and(|a| is_decrease(&a)) {
            counts.decreases.fetch_add(1, Ordering::SeqCst);
        }
    };
    let mut every = tokio::time::interval(Duration::from_secs(1) / cell.fps);
    every.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut keyed = false;
    loop {
        every.tick().await;
        if told.stop.load(Ordering::SeqCst) {
            return;
        }
        // FR-148 D98: a gap that stands the sender stands the pump too: the
        // frame due in it is made at its end, and the next a frame interval
        // after. A still stream makes no frame.
        let until = *told.stand.lock().unwrap();
        if let Some(until) = until
            && Instant::now() < until
        {
            tokio::time::sleep_until(tokio::time::Instant::from_std(until)).await;
            every.reset();
        }
        if told.still.load(Ordering::SeqCst) {
            continue;
        }
        let now = Instant::now();
        if tx.capacity() == 0 {
            counts.skips.fetch_add(1, Ordering::SeqCst);
            decreased(governor.on_gate_skip(GateSkip::Backpressure(now)));
            continue;
        }
        decreased(governor.pre_encode_tick(ceiling, floor, true, tx.capacity(), now));
        let since = probe_t0
            .lock()
            .unwrap()
            .map(|t| now.saturating_duration_since(t));
        let (len, key) = match (cell.burst, since) {
            (Some(Burst::Key { at, frames: n }), Some(s)) if s >= at && !keyed => {
                keyed = true;
                (normal * n, true)
            }
            (Some(Burst::Scroll { at, times, len }), Some(s)) if s >= at && s < at + len => {
                (normal * times, false)
            }
            _ => (normal, false),
        };
        if video.buffered_amount() > WATERMARK {
            counts.overflows.fetch_add(1, Ordering::SeqCst);
            decreased(governor.on_send_overflow(now));
            continue;
        }
        let wire = Bytes::from(vec![0x5a; usize::try_from(len).unwrap_or(usize::MAX)]);
        let mut list = frames.lock().unwrap();
        // The gate read a free slot, and this task is the channel's only
        // sender: an error is a closed channel.
        if tx.try_send((list.len(), wire)).is_err() {
            return;
        }
        list.push(Frame::handed(now, key));
        let held = (cell.depth - tx.capacity()) as u64;
        counts.channel_peak.fetch_max(held, Ordering::SeqCst);
    }
}

/// The send task: each frame in 16 KiB messages on the stream's channel.
/// Before the first, whether the frame fits under the probe's cap; after the
/// last, the place of its last byte.
async fn send(
    video: Arc<Stream>,
    mut rx: mpsc::Receiver<(usize, Bytes)>,
    frames: Arc<StdMutex<Vec<Frame>>>,
    gauges: GaugeReader,
    clock: DeliveryClock,
    cap: Arc<AtomicU64>,
) {
    while let Some((i, wire)) = rx.recv().await {
        let inflight = gauges.peek().inflight_bytes;
        let fits = inflight.saturating_add(wire.len() as u64) <= cap.load(Ordering::SeqCst);
        frames.lock().unwrap()[i].fits = Some(fits);
        let mut off = 0;
        while off < wire.len() {
            let end = (off + SLICE).min(wire.len());
            if video.write(&wire.slice(off..end)).await.is_err() {
                return;
            }
            off = end;
        }
        let g = gauges.peek();
        let end = clock
            .read()
            .acked_bytes
            .saturating_add(g.inflight_bytes)
            .saturating_add(g.pending_bytes);
        let mut list = frames.lock().unwrap();
        list[i].end = Some(end);
        list[i].written = Some(Instant::now());
    }
}

/// One closed round as the probe kept it.
#[derive(Debug, Clone, Copy)]
struct Kept {
    target: u64,
    offered: u64,
    span: Duration,
}

/// The probe's steps that went on, and what held back the padding of those
/// that wrote none, as the step left the machine: the pending queue, the
/// target's pipe, the meter, or else the budget.
#[derive(Debug, Default, Clone, Copy)]
struct Steps {
    steps: u32,
    padded: u32,
    pending: u32,
    pipe: u32,
    meter: u32,
    budget: u32,
}

impl Steps {
    fn note(&mut self, wrote: u64, g: &Gauges, beside: &Beside) {
        let msg = beside.train.msg;
        self.steps += 1;
        if wrote > 0 {
            self.padded += 1;
        } else if g.pending_bytes > 0 {
            self.pending += 1;
        } else if g.inflight_bytes.saturating_add(msg) > beside.pipe() {
            self.pipe += 1;
        } else if beside.credit < micro(msg) {
            self.meter += 1;
        } else {
            self.budget += 1;
        }
    }
}

/// One probe's run.
#[derive(Debug)]
struct Run {
    given: Given,
    budget: u64,
    msg: u64,
    started: Instant,
    stopped: Instant,
    probed: Probed,
    exited: Exited,
    /// The agent's direction over the stream's last stretch alone, and
    /// during the probe.
    alone: Option<FromMark>,
    link: Option<FromMark>,
    rounds: Vec<Kept>,
    steps: Steps,
    /// From the key frame, or the first frame with no room, to the stop.
    event_to_stop: Option<Duration>,
    /// FR-148 D98 — where the probe armed its [`Gap`], and the best J/s a
    /// step's sample read from then on.
    armed: Option<Armed>,
    best: Option<Best>,
}

impl Run {
    /// The steps, and each closed round's target and offered rate.
    fn steps_line(&self) -> String {
        let s = &self.steps;
        let every = self.probed.duration.as_secs_f64() * 1e3 / f64::from(s.steps.max(1));
        let rounds: Vec<String> = self
            .rounds
            .iter()
            .map(|k| {
                format!(
                    "{:.2}/{:.2}",
                    mbps(k.target * 8),
                    mbps(rate(k.offered, k.span) * 8)
                )
            })
            .collect();
        format!(
            "steps {} ({every:.2} ms apart): padded {}, held back by pending {}, pipe {}, \
             meter {}, budget {} | reach {:.2} Mbit/s | rounds, target/offered Mbit/s: {}",
            s.steps,
            s.padded,
            s.pending,
            s.pipe,
            s.meter,
            s.budget,
            mbps(self.reach_bps()),
            rounds.join(" "),
        )
    }

    /// What the association could be offered under P3-2 item 6, payload bits
    /// a second: the stream's rate as given, and one message of padding at
    /// each step the pending queue left the padding, over the probe.
    fn reach_bps(&self) -> u64 {
        let free = u64::from(self.steps.steps.saturating_sub(self.steps.pending));
        self.given
            .rate_bps
            .saturating_add(rate(free * self.msg, self.probed.duration) * 8)
    }

    /// The longest a packet waited for the wire during the probe, over the
    /// longest in the stream's last stretch alone.
    fn peak_over_alone(&self) -> Duration {
        let peak = |m: Option<FromMark>| m.map_or(Duration::ZERO, |m| m.peak_wait);
        peak(self.link).saturating_sub(peak(self.alone))
    }

    /// The most a round offered over what its target carries, bytes.
    fn worst_round(&self) -> i64 {
        self.rounds
            .iter()
            .map(|k| {
                i64::try_from(k.offered).unwrap_or(i64::MAX)
                    - i64::try_from(bytes_in(k.target, k.span)).unwrap_or(i64::MAX)
            })
            .max()
            .unwrap_or(0)
    }
}

/// What the stream's frames did over a span.
#[derive(Debug, Default, Clone, Copy)]
struct StreamRead {
    frames: u32,
    /// Frames whose bytes waited [`HELD`] or more in SCTP's pending queue,
    /// and the longest wait.
    held: u32,
    longest_pending: Duration,
    /// Frames the probe's cap held in the pending queue at one step or more,
    /// and the most steps one was held.
    capped: u32,
    longest_capped: u32,
    /// From a frame's handing to its last byte's acknowledgement: the median
    /// and the longest.
    latency_p50: Duration,
    latency_max: Duration,
}

impl StreamRead {
    fn describe(&self) -> String {
        format!(
            "{} frames, held {} (longest {:.1} ms pending), capped {} (most {} steps), \
             latency p50 {:.1} max {:.1} ms",
            self.frames,
            self.held,
            msf(self.longest_pending),
            self.capped,
            self.longest_capped,
            msf(self.latency_p50),
            msf(self.latency_max),
        )
    }
}

/// A cell's outcome: one probe, or the stream alone.
#[derive(Debug)]
struct Outcome {
    cell: Cell,
    run: Option<Run>,
    /// The stream over its last second alone, and over the probe (or E3's
    /// control span).
    alone: StreamRead,
    stream: StreamRead,
    /// From the probe's first step to 300 ms after its stop: the capacity
    /// gate's skips, the watermark's sheds, the channel's peak, and the
    /// governor's decreases.
    skips: u64,
    overflows: u64,
    channel_peak: u64,
    decreases: u64,
}

/// One cell: the session, the stream alone for [`WARM`], then the probe (or
/// the stream alone for [`ALONE`]).
async fn run(cell: Cell) -> Outcome {
    let _turn = TURN.lock().await;
    #[cfg(target_os = "windows")]
    crate::media_train::cells::keep_timer_resolution();
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let mut s = Session::open(cell).await;
    s.alone_until(WARM - Duration::from_secs(1)).await;
    s.conn.mark();
    let quiet = Instant::now();
    s.alone_until(WARM).await;
    let skips = s.counts.skips.load(Ordering::SeqCst);
    let overflows = s.counts.overflows.load(Ordering::SeqCst);
    let decreases = s.counts.decreases.load(Ordering::SeqCst);
    s.counts.channel_peak.store(0, Ordering::SeqCst);
    let from = Instant::now();
    let run = if cell.probe {
        let given = Given {
            rate_bps: s.budget_rate(),
            least: s.least.unwrap_or_default(),
            top_bps: cell.top_bps,
            delivered: s.newest(),
            noise: None,
        };
        Some(s.probe(given, true).await)
    } else {
        let until = s.t0.elapsed() + ALONE;
        s.alone_until(until).await;
        None
    };
    let to = run.as_ref().map_or_else(Instant::now, |r| r.stopped);
    // The frames given time to be acknowledged.
    let after = s.t0.elapsed() + ms(300);
    s.alone_until(after).await;
    let outcome = Outcome {
        cell,
        alone: s.stream_between(quiet, from),
        stream: s.stream_between(from, to),
        skips: s.counts.skips.load(Ordering::SeqCst) - skips,
        overflows: s.counts.overflows.load(Ordering::SeqCst) - overflows,
        channel_peak: s.counts.channel_peak.load(Ordering::SeqCst),
        decreases: s.counts.decreases.load(Ordering::SeqCst) - decreases,
        run,
    };
    s.close().await;
    outcome
}

fn mbps(bps: u64) -> f64 {
    bps as f64 / 1e6
}

fn msf(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn describe(o: &Outcome) -> String {
    let cell = &o.cell;
    let c = cell.link.payload_bps();
    let pump = format!(
        "pump: skips {}, sheds {}, channel peak {}/{}, AIMD decreases {}",
        o.skips, o.overflows, o.channel_peak, cell.depth, o.decreases,
    );
    let stream = format!(
        "stream alone: {} | stream in it: {}",
        o.alone.describe(),
        o.stream.describe()
    );
    let Some(r) = &o.run else {
        return format!("BESIDE | {} | no probe | {pump} | {stream}", cell.name);
    };
    let p = &r.probed;
    let e = &r.exited;
    let peak = |m: Option<FromMark>| m.map_or(Duration::ZERO, |m| m.peak_wait);
    let drops = r.link.map_or((0, 0), |m| (m.tail_drops, m.policed));
    format!(
        "BESIDE | {} | {} low {:.3} ({:.2} of the link) high {} floor_only {} void {} rounds {} \
         padding {} (budget {}) offered {} start {:.3} target {:.3} least {:.1} ms queue {} \
         t {} ms worst round {:+} B | link peak {:.1} ms (alone {:.1}) drops {} policed {} | \
         {pump} | {stream} | exit {} busy {} recovery {} paced off {:.1} ms took {:.1} ms{}",
        cell.name,
        p.ended.as_str(),
        mbps(p.low_bps),
        p.low_bps as f64 / c as f64,
        p.high_bps
            .map_or("-".to_owned(), |h| format!("{:.3}", mbps(h))),
        p.floor_only,
        p.void,
        p.rounds,
        p.padding_bytes,
        r.budget,
        p.offered_bytes,
        mbps(p.start_bps),
        mbps(p.target_bps),
        msf(p.least),
        p.queue
            .map_or("-".to_owned(), |q| format!("{:.1} ms", msf(q))),
        p.duration.as_millis(),
        r.worst_round(),
        msf(peak(r.link)),
        msf(peak(r.alone)),
        drops.0,
        drops.1,
        e.lowered.map_or_else(
            || format!(
                "refused {}",
                e.refused.map_or("-", |refusal| refusal.as_str())
            ),
            |l| format!("lowered {} -> {}", l.before, l.after)
        ),
        e.busy,
        e.recovery,
        msf(e.paced_off),
        msf(e.took),
        r.event_to_stop.map_or(String::new(), |d| format!(
            " | event to stop {:.1} ms",
            msf(d)
        )),
    )
}

/// D32's properties, restated beside a stream, that the run breaks, and
/// the exit's.
fn broken(o: &Outcome) -> Vec<&'static str> {
    let mut out = Vec::new();
    let Some(r) = &o.run else {
        return out;
    };
    let p = &r.probed;
    // A step makes two links: a reading of either, or one between them,
    // holds.
    let (before, after) = (o.cell.link.payload_bps(), o.cell.link.stepped_payload_bps());
    let (lo, hi) = (before.min(after), before.max(after));
    // P-a: on a push-back the low edge is within 20 % of the link. A loss
    // with no round's least delay standing first is P3-1's policer or
    // lossy-carrier reading, which raises no low edge: P-a does not judge
    // it.
    let loss_without_delay =
        p.ended == Ended::Stop(Stop::Loss) && p.queue.is_none_or(|q| q < STANDING);
    if p.ended.is_push_back()
        && !loss_without_delay
        && (p.low_bps < lo - lo / 5 || p.low_bps > hi + hi / 5)
    {
        out.push("P-a");
    }
    // P-b: otherwise a floor, never more than 20 % above the link.
    if !p.ended.is_push_back() && (!p.floor_only || p.low_bps > hi + hi / 5) {
        out.push("P-b");
    }
    // P-c: never inverted.
    if p.high_bps.is_some_and(|h| h < p.low_bps) {
        out.push("P-c");
    }
    // P-d: no delay stop while no packet waited 10 ms.
    if p.ended == Ended::Stop(Stop::Delay) && r.link.is_some_and(|m| m.peak_wait < STANDING) {
        out.push("P-d");
    }
    // P-e: the peak wait no more above the stream's own than max(one round
    // trip, 50 ms); the bytes within the probe's budget and D38's; the time
    // within D38's.
    if r.peak_over_alone() > o.cell.link.rtt().max(ms(50)) {
        out.push("P-e: peak over the stream's");
    }
    if p.padding_bytes > r.budget || r.budget > BUDGET {
        out.push("P-e: bytes");
    }
    if p.duration > DEADLINE {
        out.push("P-e: time");
    }
    // P-f: at 0.4 Mbit/s, 64 kB at most, and a bound per round: no round
    // offers more than its target carries over it, what the meter holds,
    // and a frame of the stream's.
    if lo < 500_000 {
        if p.padding_bytes > 64_000 {
            out.push("P-f");
        }
        let frame = o.cell.frame();
        if r.rounds
            .iter()
            .any(|k| k.offered > bytes_in(k.target, k.span) + METER_MESSAGES * r.msg + frame)
        {
            out.push("P-f: a round past its target");
        }
    }
    if p.floor_only == p.ended.is_push_back() {
        out.push("floor-only is not the end's");
    }
    // The exit lowers the window and never raises it.
    match r.exited.lowered {
        Some(l) if l.after > l.before => out.push("exit: raised the window"),
        None if r.exited.refused != Some(RestoreRefusal::Gone) => {
            out.push("exit: never lowered the window")
        }
        _ => {}
    }
    out
}

async fn assert_cell(cell: Cell, extra: fn(&Outcome) -> Vec<&'static str>) {
    let o = run(cell).await;
    let line = describe(&o);
    println!("{line}");
    if let Some(r) = &o.run {
        println!("STEPS | {} | {}", cell.name, r.steps_line());
    }
    let mut b = broken(&o);
    b.extend(extra(&o));
    assert!(b.is_empty(), "{line}: breaks {b:?}");
}

fn none(_: &Outcome) -> Vec<&'static str> {
    Vec::new()
}

/// The probe ends on push-back: `delay`, `plateau` or `loss`.
fn pushes_back(o: &Outcome) -> Vec<&'static str> {
    match &o.run {
        Some(r) if r.probed.ended.is_push_back() => Vec::new(),
        _ => vec!["no push-back"],
    }
}

/// The probe pushes back where it could, and reads what it could reach
/// where it could not. Its reach is the stream's rate and one message of
/// padding at each step the pending queue left it (P3-2 item 6), at the
/// writer's measured step ([`Run::reach_bps`]). Where that passes the link
/// by a growth step, it ends on `delay`, `plateau` or `loss`. Under the
/// link no machine that keeps item 6 makes the queue stand, and a floor is
/// all it reads (P-b, which [`broken`] checks); between the two, either.
/// A probe that ran to its budget or its deadline reads within 20 % of the
/// least of the link and its reach: P-a's margin, on what it could offer.
fn reads_within_reach(o: &Outcome) -> Vec<&'static str> {
    let Some(r) = &o.run else {
        return vec!["no probe"];
    };
    let p = &r.probed;
    let link = o.cell.link.payload_bps();
    let reach = r.reach_bps();
    let mut out = Vec::new();
    if !p.ended.is_push_back() && reach >= link + link / 4 {
        out.push("no push-back within reach");
    }
    let could = link.min(reach);
    if matches!(p.ended, Ended::Stop(Stop::Budget | Stop::Deadline))
        && p.low_bps < could - could / 5
    {
        out.push("a floor under its reach");
    }
    out
}

/// The probe ends on `event`, at the writer's next step after the frame
/// that made it.
fn ends_on(o: &Outcome, event: Event) -> Vec<&'static str> {
    let Some(r) = &o.run else {
        return vec!["no probe"];
    };
    let mut out = Vec::new();
    if r.probed.ended != Ended::Event(event) {
        out.push("not stopped by the event");
    }
    if r.event_to_stop.is_none_or(|d| d > ms(20)) {
        out.push("not stopped at the next step");
    }
    out
}

fn plain(bps: u64, rtt_ms: u64, queue: Duration) -> Link {
    Link::Plain {
        bps,
        rtt: ms(rtt_ms),
        queue,
    }
}

/// UDP over a lossy carrier: 8 Mbit/s at 40 ms, one full packet in 300 lost,
/// about one every 0.4 s at the link's rate. A loss before the queue stands
/// stops the probe with no delay rise first, P3-1's reading of a lossy
/// carrier, which raises no low edge; the exit then meets fast recovery
/// (E2).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_udp_with_drops() {
    assert_cell(
        Cell::on(
            "udp with drops, 8 Mbit/s 40 ms, 1 in 300",
            Link::Lossy {
                bps: 8_000_000,
                rtt: ms(40),
                queue: Duration::from_secs(1),
                every: 300,
            },
        ),
        none,
    )
    .await;
}

/// D43's path I with a queue no probe fills: 8 Mbit/s at 80 ms, 1 s deep.
/// It pushes back where its reach passes the link, and reads what it could
/// reach otherwise ([`reads_within_reach`]): at the 2.3 ms a step a Windows
/// host gives the probe task's tick, the stream at half the link and a
/// message a step offer about the link, and no more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_deep_queue() {
    assert_cell(
        Cell::on(
            "deep queue, 8 Mbit/s 80 ms",
            plain(8_000_000, 80, Duration::from_secs(1)),
        ),
        reads_within_reach,
    )
    .await;
}

/// D43's red cell, path I's shallow buffer: 8 Mbit/s at 80 ms behind a
/// 20 ms queue. Where its reach passes the link, the gentler growth reads
/// the link before the queue overflows, or the overflow stops it
/// ([`reads_within_reach`]). The stream is a quarter of the link: at half,
/// its 16 kB frames and SCTP's unpaced window overflowed the queue with no
/// probe, and its frames waited 0.5 s. At a quarter, the stream and a
/// message a step at a Windows host's 2.3 ms reach about 6 Mbit/s, under
/// the link, and SCTP's window, cut in the warm-up, holds the pending
/// queue a third of the steps: that host reads a floor here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_shallow_queue() {
    assert_cell(
        Cell {
            stream_bps: plain(8_000_000, 80, ms(20)).payload_bps() / 4,
            ..Cell::on(
                "shallow queue, 8 Mbit/s 80 ms, 20 ms",
                plain(8_000_000, 80, ms(20)),
            )
        },
        reads_within_reach,
    )
    .await;
}

/// A TCP leg: D51's TURN over TCP, 2 Mbit/s at 30 ms behind a 512 KiB first
/// hop. Nothing is lost, and the queue reads only as acknowledgement delay:
/// the probe stops on `delay`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_tcp_leg() {
    assert_cell(
        Cell::on(
            "tcp leg, 2 Mbit/s 30 ms, 512 KiB hop",
            Link::Tcp {
                bps: 2_000_000,
                rtt: ms(30),
                queue: Duration::from_secs(60),
                hop: 512 * 1024,
            },
        ),
        |o| {
            let mut out = pushes_back(o);
            if o.run
                .as_ref()
                .is_some_and(|r| r.probed.ended == Ended::Stop(Stop::Loss))
            {
                out.push("a loss over TCP");
            }
            out
        },
    )
    .await;
}

/// O23's policer: 2 Mbit/s and a 32 KB bucket ahead of a 50 Mbit/s wire
/// whose queue never fills, at 80 ms. The probe ends on the policer's first
/// drop with no delay rise before it: the signature P3-1 reads as a policer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_policer() {
    assert_cell(
        Cell::on(
            "policer, 2 Mbit/s 32 KB over 50 Mbit/s 80 ms",
            Link::Policed {
                wire: 50_000_000,
                rtt: ms(80),
                bps: 2_000_000,
                depth: 32_000,
            },
        ),
        |o| {
            let Some(r) = &o.run else {
                return vec!["no probe"];
            };
            let p = &r.probed;
            let mut out = Vec::new();
            if p.ended != Ended::Stop(Stop::Loss) {
                out.push("not a loss");
            }
            if p.queue.is_some_and(|q| q >= STANDING) {
                out.push("a delay rise before the policer's loss");
            }
            out
        },
    )
    .await;
}

/// 0.4 Mbit/s at 80 ms: P-f's bounds, 64 kB of padding and a bound a round.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_0_4_mbps_80_ms() {
    assert_cell(
        Cell::on(
            "0.4 Mbit/s 80 ms",
            plain(400_000, 80, Duration::from_secs(1)),
        ),
        none,
    )
    .await;
}

/// 0.4 Mbit/s at 250 ms: as at 80 ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_0_4_mbps_250_ms() {
    assert_cell(
        Cell::on(
            "0.4 Mbit/s 250 ms",
            plain(400_000, 250, Duration::from_secs(1)),
        ),
        none,
    )
    .await;
}

/// The link steps from 2 to 4 Mbit/s 200 ms into the probe, at 80 ms: a
/// push-back reads either link, or one between them, and a floor stays
/// under the faster.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_capacity_step_up() {
    let link = Link::Stepped {
        bps: 2_000_000,
        rtt: ms(80),
        queue: Duration::from_secs(1),
        at: WARM + MID_PROBE,
        to: 4_000_000,
    };
    assert_cell(
        Cell {
            top_bps: 2 * link.stepped_payload_bps(),
            ..Cell::on("step up, 2 to 4 Mbit/s 200 ms in, 80 ms", link)
        },
        none,
    )
    .await;
}

/// The link steps from 4 to 2 Mbit/s 200 ms into the probe, at 80 ms, with
/// the stream at a third of the faster link, under the slower: the queue
/// the fall builds stops the probe.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_capacity_step_down() {
    let link = Link::Stepped {
        bps: 4_000_000,
        rtt: ms(80),
        queue: Duration::from_secs(1),
        at: WARM + MID_PROBE,
        to: 2_000_000,
    };
    assert_cell(
        Cell {
            stream_bps: link.payload_bps() / 3,
            ..Cell::on("step down, 4 to 2 Mbit/s 200 ms in, 80 ms", link)
        },
        pushes_back,
    )
    .await;
}

/// The whole link stops for 1.5 s, longer than SCTP's least RTO (1 s), 300
/// ms into the probe, at 2 Mbit/s and 80 ms: no SACK comes, so the next
/// frame finds no room under the cap, or the stall rule or a T3-rtx expiry
/// stops the probe; and its exit ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_an_outage_longer_than_the_rto() {
    assert_cell(
        Cell::on(
            "outage of 1.5 s 300 ms in, 2 Mbit/s 80 ms",
            Link::Outage {
                bps: 2_000_000,
                rtt: ms(80),
                queue: Duration::from_secs(1),
                at: WARM + ms(300),
                len: ms(1_500),
            },
        ),
        |o| {
            let Some(r) = &o.run else {
                return vec!["no probe"];
            };
            match r.probed.ended {
                Ended::Stop(Stop::Stall | Stop::Loss) | Ended::Event(Event::NoRoom) => Vec::new(),
                _ => vec!["not a frame with no room, a stall nor a loss"],
            }
        },
    )
    .await;
}

/// A key frame ten frames long, handed 200 ms into the probe, at 2 Mbit/s
/// and 80 ms: it stops the probe at the writer's next step, on a floor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_key_frame_mid_probe() {
    assert_cell(
        Cell {
            burst: Some(Burst::Key {
                at: MID_PROBE,
                frames: 10,
            }),
            ..Cell::on(
                "key frame 200 ms in, 2 Mbit/s 80 ms",
                plain(2_000_000, 80, Duration::from_secs(1)),
            )
        },
        |o| ends_on(o, Event::KeyFrame),
    )
    .await;
}

/// A scroll 200 ms into the probe, at 2 Mbit/s and 80 ms: frames four times
/// the stream's for 0.5 s, larger than the cap's room. The first stops the
/// probe at the writer's next step, on a floor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_scroll_burst_mid_probe() {
    assert_cell(
        Cell {
            burst: Some(Burst::Scroll {
                at: MID_PROBE,
                times: 4,
                len: ms(500),
            }),
            ..Cell::on(
                "scroll 200 ms in, 2 Mbit/s 80 ms",
                plain(2_000_000, 80, Duration::from_secs(1)),
            )
        },
        |o| ends_on(o, Event::NoRoom),
    )
    .await;
}

/// FR-148 D98 — where a cell's gap comes, after the probe's first step: 300
/// ms, past its second round at 80 ms with a queue standing, and before most
/// plateaus there (at 80 ms the harness's plateaus came p10 285 ms, p50 609
/// ms in). The two stalls that met a probe in the harness's runs met it 227
/// and 387 ms in.
const GAP_AT: Duration = Duration::from_millis(300);

/// FR-148 D98 — the gap: the harness's stalls' length (100.6-105.8 ms).
const GAP_LEN: Duration = Duration::from_millis(100);

/// FR-148 D98 — a sample whose packet left while the acknowledgement clock
/// stood counts toward nothing: J's best and a plateau's low edge stay
/// within 5 % of the link. A probe that ended before the gap read nothing
/// of it, and says so.
fn within_the_link(o: &Outcome) -> Vec<&'static str> {
    let Some(r) = &o.run else {
        return vec!["no probe"];
    };
    let p = &r.probed;
    let c = o.cell.link.payload_bps();
    let bar = c + c / 20;
    let mut out = Vec::new();
    if p.duration <= GAP_AT {
        out.push("the probe ended before the gap: no reading of it");
    }
    if p.judged_bps.is_some_and(|j| j > bar) {
        out.push("J's carried rate over the link");
    }
    if p.ended == Ended::Stop(Stop::Plateau) && p.low_bps > bar {
        out.push("a plateau's low edge over the link");
    }
    out
}

/// FR-148 D98 — J's best, the pipe's rate and the edges, each over the link.
fn gap_line(o: &Outcome) -> String {
    let Some(r) = &o.run else {
        return format!("GAP | {} | no probe", o.cell.name);
    };
    let p = &r.probed;
    let c = o.cell.link.payload_bps() as f64;
    let of_c = |bps: u64| format!("{:.3} C", bps as f64 / c);
    format!(
        "GAP | {} | {} J {} pipe {} low {} high {} t {} ms rounds {}",
        o.cell.name,
        p.ended.as_str(),
        p.judged_bps.map_or("-".to_owned(), of_c),
        of_c(p.pipe_bps),
        of_c(p.low_bps),
        p.high_bps.map_or("-".to_owned(), of_c),
        p.duration.as_millis(),
        p.rounds,
    )
}

/// FR-148 D98, a guard — the acknowledgement clock stops 100 ms, 300 ms into
/// a probe at 4 Mbit/s and 80 ms: what reaches the viewer and the agent
/// waits, and the bottleneck drains. The writer and the stream run through
/// the gap, so in-flight stands at the cap in it and the stream's next frame
/// finds no room: a gap during which the stream's frames are blocked ends
/// the probe on `no_room`, before any SACK the gap held comes back, and no
/// sample of it is read. On D97, in 2 runs (both under load), the probe
/// stopped on `no_room` at 341 and 344 ms, J 0.61 and 0.63 C. The gap that
/// reaches the over-read blocks no frame: a still stream
/// ([`beside_a_still_stream_and_a_return_gap_at_the_link`]), or a sender that
/// stands through it
/// ([`beside_a_sender_that_stands_through_a_return_gap_at_the_link`]).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_receiver_and_return_gap_mid_probe() {
    assert_cell(
        Cell::on(
            "a receiver and return gap, 100 ms 300 ms in, 4 Mbit/s 80 ms",
            Link::Held {
                bps: 4_000_000,
                rtt: ms(80),
                queue: Duration::from_secs(1),
                at: WARM + GAP_AT,
                len: GAP_LEN,
                ends: Held::Both,
            },
        ),
        |o| {
            println!("{}", gap_line(o));
            within_the_link(o)
        },
    )
    .await;
}

/// FR-148 D98, a guard — as [`beside_a_receiver_and_return_gap_mid_probe`],
/// the return alone held: the receiver acknowledges on time, and its SACKs
/// reach the agent at the gap's end, the first alone and the rest 5 ms
/// later. The stream's frames are blocked in the gap, so the probe ends on
/// `no_room` within it. On D97, in 2 runs (both under load), the probe
/// stopped on `no_room` inside the gap, at 343 and 324 ms, J 0.63 and 0.60 C.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_return_gap_mid_probe() {
    assert_cell(
        Cell::on(
            "a return gap, 100 ms 300 ms in, 4 Mbit/s 80 ms",
            Link::Held {
                bps: 4_000_000,
                rtt: ms(80),
                queue: Duration::from_secs(1),
                at: WARM + GAP_AT,
                len: GAP_LEN,
                ends: Held::Return,
            },
        ),
        |o| {
            println!("{}", gap_line(o));
            within_the_link(o)
        },
    )
    .await;
}

/// FR-148 D98 — the bar of a gap the probe arms ([`Gap`]): the gap came,
/// and neither J's best nor the low edge stands over the link by more than
/// 5 %.
fn armed_within_the_link(o: &Outcome) -> Vec<&'static str> {
    let Some(r) = &o.run else {
        return vec!["no probe"];
    };
    let p = &r.probed;
    let c = o.cell.link.payload_bps();
    let bar = c + c / 20;
    let mut out = Vec::new();
    if r.armed.is_none() {
        out.push("no gap: the probe stopped before it armed one");
    }
    if p.judged_bps.is_some_and(|j| j > bar) {
        out.push("J's carried rate over the link");
    }
    if p.low_bps > bar {
        out.push("the low edge over the link");
    }
    out
}

/// FR-148 D98 — where the probe armed its gap: its pipe and what was in
/// flight, each over what the link carries over the least, and the best J/s
/// a sample read from then on, with its lo and its delay; the pipe the arm
/// needs ([`ARM_OVER`]), and with no gap, the pipe at the stop.
fn armed_line(o: &Outcome) -> String {
    let Some(r) = &o.run else {
        return format!("ARMED | {} | no probe", o.cell.name);
    };
    let c = o.cell.link.payload_bps() / 8;
    let link_least = bytes_in(c, r.given.least);
    let bdp = link_least.max(1) as f64;
    let needs = link_least * ARM_OVER.0 / ARM_OVER.1 + 2 * r.msg;
    let armed = r.armed.map_or_else(
        || {
            let pipe = bytes_in(r.probed.pipe_bps / 8, r.probed.least + STANDING);
            format!(
                "no gap: pipe at the stop {pipe} B ({:.3} C x least)",
                pipe as f64 / bdp,
            )
        },
        |a| {
            format!(
                "armed {} ms in: pipe {} B ({:.3} C x least), in flight {} B ({:.3})",
                a.into.as_millis(),
                a.pipe,
                a.pipe as f64 / bdp,
                a.inflight,
                a.inflight as f64 / bdp,
            )
        },
    );
    let best = r.best.map_or("no sample".to_owned(), |b| {
        format!(
            "best J/s from it {:.3} C (lo {} B, s {:.2} ms)",
            b.bps as f64 / c as f64,
            b.lo,
            msf(b.delay),
        )
    });
    format!(
        "ARMED | {} | least {:.2} ms | arms at pipe {needs} B ({:.3} C x least) | {armed} | {best}",
        o.cell.name,
        msf(r.given.least),
        needs as f64 / bdp,
    )
}

/// FR-148 D98 — the link of the two cells whose gap blocks no frame. A
/// sample whose lo is a pipe's worth of stale bytes reads that pipe, less
/// J's two messages, over the least, and the pipe grows to D95's bound,
/// C·(least + [`STANDING`]) and a message, at most: 1.09 C at 4 Mbit/s and
/// 80 ms, and 1.17 C at 40 ms, where STANDING is a larger share of the
/// least. So the gap arms where that reading passes 1.10 C ([`ARM_OVER`]):
/// at 40 ms with the pipe at about 1.21 times what the link carries over
/// the least, which the probe reached 280 to 390 ms in, in all 4 runs on
/// D97. The writer's step (2.3 ms on a Windows host) lets the padding alone
/// reach 4.2 Mbit/s, so the link stays at 4 Mbit/s.
fn armed_link(gap: Gap) -> Link {
    Link::Armed {
        bps: 4_000_000,
        rtt: ms(40),
        queue: Duration::from_secs(1),
        gap,
    }
}

/// FR-148 D98, a guard — a still stream: no frame from the probe's reach of
/// the link to its stop, so none is blocked in the gap, and the writer steps
/// through it. Where the probe's pipe, less J's two messages, first holds
/// 1.10 times what the link carries over the least ([`ARM_OVER`]), the
/// return path holds the SACKs 100 ms while the bottleneck drains. At the
/// gap's end the first SACK frees two messages, and the writer's padding
/// leaves with the bytes the link delivered in the gap still in its
/// in-flight figure; its own SACK comes back over an empty queue, and J/s
/// reads that stale pipe over the least. The padding stops at the pipe, so
/// a sample of the gap reads at most (pipe − 2 messages)/(C·least): 1.113
/// and 1.171 C at the pipes it armed at on D97, at 40 ms, 1.225 and 1.283
/// times what the link carries over the least. In those 2 runs the best J/s
/// from the gap read 0.972 C and 1.093 C: over the bar once, not twice, so
/// the cell guards the bar (1.05 C) and the model's cells, whose gap holds
/// a frame's bytes over the pipe (1.346 C), are the over-read's proof.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_still_stream_and_a_return_gap_at_the_link() {
    assert_cell(
        Cell::on(
            "a still stream, a return gap of 100 ms at the link, 4 Mbit/s 40 ms",
            armed_link(Gap {
                len: GAP_LEN,
                still: true,
                stands: false,
            }),
        ),
        |o| {
            println!("{}", gap_line(o));
            println!("{}", armed_line(o));
            armed_within_the_link(o)
        },
    )
    .await;
}

/// FR-148 D98, a guard — the sender stands: where the probe's pipe, less
/// J's two messages, first holds 1.10 times what the link carries over the
/// least ([`ARM_OVER`]), at a step with nothing of a frame in flight over the
/// pipe, the writer and the pump stand 100 ms while the link delivers, the
/// receiver acknowledges and the return path holds its SACKs, as in the
/// harness's stalls the whole process stood still. At the end the pump
/// makes the frame due in the stand, which fits under the cap, and its
/// packets leave before the held SACKs come in: the stale bytes are in
/// their in-flight figure, and their SACKs come back over an empty queue.
/// The writer then takes the held acknowledgements, the first and, 5 ms
/// later, the rest at once. The padding stops at the pipe, so its samples of
/// the gap read at most (pipe − 2 messages)/(C·least); the frame made at the
/// end is all that stands over the pipe, and its packets queue behind each
/// other. On D97, at 40 ms, armed at pipes of 1.261 and 1.219 times what the
/// link carries over the least, the best J/s from the gap read 1.023 C and
/// 1.038 C (lo 30,943 and 30,686 B, over the pipe at the arm, standing 57.1
/// and 55.8 ms): under the bar (1.05 C) twice, a guard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn beside_a_sender_that_stands_through_a_return_gap_at_the_link() {
    assert_cell(
        Cell::on(
            "a sender that stands, a return gap of 100 ms at the link, 4 Mbit/s 40 ms",
            armed_link(Gap {
                len: GAP_LEN,
                still: false,
                stands: true,
            }),
        ),
        |o| {
            println!("{}", gap_line(o));
            println!("{}", armed_line(o));
            armed_within_the_link(o)
        },
    )
    .await;
}

/// D94's E3, fail first: the pump's writer and its send channel at the
/// pumps' depths beside the machine, on 2 Mbit/s at 80 ms with the stream
/// at half the link. Three arms a depth: the stream alone; a probe with the
/// room rule removed (it is told no frame, so its cap is the target's pipe,
/// which its padding fills, and no frame stops it); and the probe as built.
/// Each arm counts the frames the probe's cap held in SCTP's pending queue,
/// the frames that waited there 5 ms or more, the send channel's peak and
/// skips, the watermark's sheds, and the governor's AIMD decreases, driven
/// as the pumps drive them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn e3_a_frame_held_under_the_cap() {
    let link = plain(2_000_000, 80, Duration::from_secs(1));
    let mut lines = Vec::new();
    let mut b = Vec::new();
    for depth in [VP9_DEPTH, FFMPEG_DEPTH] {
        let base = Cell {
            depth,
            ..Cell::on("e3", link)
        };
        let alone = run(Cell {
            name: "e3, the stream alone",
            probe: false,
            ..base
        })
        .await;
        let removed = run(Cell {
            name: "e3, the room rule removed",
            room: false,
            ..base
        })
        .await;
        let built = run(Cell {
            name: "e3, the room rule as built",
            ..base
        })
        .await;
        for o in [&alone, &removed, &built] {
            let line = format!("depth {depth}: {}", describe(o));
            println!("{line}");
            lines.push(line);
        }
        // Fail first: without the rule the cap holds the stream's frames;
        // with it, none past the step that stops the probe.
        if removed.stream.capped == 0 {
            b.push("the rule removed held no frame under the cap");
        }
        if built.stream.longest_capped > 2 {
            b.push("the rule as built held a frame under the cap past two steps");
        }
    }
    assert!(b.is_empty(), "{}: breaks {b:?}", lines.join("\n"));
}

/// O32's schedules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Schedule {
    /// A probe every this long while the want stands.
    Every(Duration),
    /// A probe 4 s after the first, then the interval doubles to 64 s. A new
    /// want, pair or association sets it back to 4 s (none comes on this
    /// shape); with `least`, so does a session's least that fell by that
    /// much since the last probe.
    Doubling { least: Option<Duration> },
}

/// O32's shape: 2 Mbit/s at 80 ms, stepping up to 4 Mbit/s 70 s in, with the
/// stream at 1 Mbit/s and a want whose top is 4 Mbit/s. Seventy seconds in,
/// the doubling's interval has reached 64 s.
const O32_STEP_AT: Duration = Duration::from_secs(70);

/// The doubling's first interval and its last.
const O32_FIRST: Duration = Duration::from_secs(4);
const O32_LAST: Duration = Duration::from_secs(64);

/// O32's driver, test-only and no production caller: probes on `schedule`
/// over the step-up shape, until a probe that started after the step reads
/// a low edge over 1.2 times the link before it, or `limit` after the
/// link's start. Each probe starts from the in-flight budget's rate and the
/// session's least.
async fn o32(schedule: Schedule, limit: Duration) {
    let _turn = TURN.lock().await;
    #[cfg(target_os = "windows")]
    crate::media_train::cells::keep_timer_resolution();
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let link = Link::Stepped {
        bps: 2_000_000,
        rtt: ms(80),
        queue: Duration::from_secs(1),
        at: O32_STEP_AT,
        to: 4_000_000,
    };
    let cell = Cell {
        stream_bps: 1_000_000,
        top_bps: 4_000_000,
        ..Cell::on("o32", link)
    };
    let before = link.payload_bps();
    let mut s = Session::open(cell).await;
    let mut gap = O32_FIRST;
    let mut next = WARM;
    let mut last_start: Option<Duration> = None;
    let mut least_after_probe: Option<Duration> = None;
    let mut resets = 0u32;
    let mut runs: Vec<Run> = Vec::new();
    let mut read_at = None;
    let mut least_at_step = None;
    'probes: loop {
        let mut marked = false;
        loop {
            let now = s.t0.elapsed();
            if now >= limit {
                break 'probes;
            }
            if least_at_step.is_none() && now >= O32_STEP_AT {
                least_at_step = s.least;
            }
            if let Schedule::Doubling { least: Some(by) } = schedule
                && let (Some(was), Some(least)) = (least_after_probe, s.least)
                && was.saturating_sub(least) >= by
            {
                resets += 1;
                gap = O32_FIRST;
                least_after_probe = Some(least);
                if let Some(last) = last_start {
                    next = next.min((last + gap).max(now));
                }
                println!(
                    "O32 | {schedule:?} | at {:.1} s the least fell {:.1} ms: the interval is {} s",
                    now.as_secs_f64(),
                    msf(was.saturating_sub(least)),
                    gap.as_secs(),
                );
            }
            if now >= next {
                break;
            }
            // The stream's last second alone before the probe, for its
            // link peak.
            if !marked && now + Duration::from_secs(1) >= next {
                s.conn.mark();
                marked = true;
            }
            s.read();
            s.note_frames(false);
            tokio::time::sleep(TICK).await;
        }
        if !marked {
            s.conn.mark();
        }
        let given = Given {
            rate_bps: s.budget_rate(),
            least: s.least.unwrap_or_default(),
            top_bps: cell.top_bps,
            delivered: s.newest(),
            noise: None,
        };
        let r = s.probe(given, false).await;
        least_after_probe = s.least;
        let started = r.started.saturating_duration_since(s.t0);
        let ended = r.stopped.saturating_duration_since(s.t0);
        println!(
            "O32 | {schedule:?} | probe at {:.1} s: {} low {:.3} floor_only {} padding {} start \
             {:.3} least {:.1} ms queue {} t {} ms | link peak over alone {:.1} ms",
            started.as_secs_f64(),
            r.probed.ended.as_str(),
            mbps(r.probed.low_bps),
            r.probed.floor_only,
            r.probed.padding_bytes,
            mbps(r.given.rate_bps),
            msf(r.given.least),
            r.probed
                .queue
                .map_or("-".to_owned(), |q| format!("{:.1} ms", msf(q))),
            r.probed.duration.as_millis(),
            msf(r.peak_over_alone()),
        );
        let read = started >= O32_STEP_AT && r.probed.low_bps > before + before / 5;
        last_start = Some(started);
        runs.push(r);
        if read {
            read_at = Some(ended);
            break;
        }
        next = (started + gap).max(s.t0.elapsed());
        if let Schedule::Doubling { .. } = schedule {
            gap = (gap * 2).min(O32_LAST);
        }
    }
    // The frames given time to be acknowledged.
    let after = s.t0.elapsed() + ms(300);
    s.alone_until(after).await;
    let span = s.t0.elapsed().saturating_sub(WARM);
    // The cost while nothing changes: the padding of the probes that
    // started before the step, over the span from the first to the step.
    let padding_before: u64 = runs
        .iter()
        .filter(|r| r.started.saturating_duration_since(s.t0) < O32_STEP_AT)
        .map(|r| r.probed.padding_bytes)
        .sum();
    let padding: u64 = runs.iter().map(|r| r.probed.padding_bytes).sum();
    let queues: Vec<Duration> = runs.iter().filter_map(|r| r.probed.queue).collect();
    let queue_most = queues.iter().max().copied().unwrap_or_default();
    let queue_mean = if queues.is_empty() {
        Duration::ZERO
    } else {
        queues.iter().sum::<Duration>() / u32::try_from(queues.len()).unwrap_or(u32::MAX)
    };
    let bump = runs
        .iter()
        .map(Run::peak_over_alone)
        .max()
        .unwrap_or_default();
    let (inside, outside) = {
        let list = s.frames.lock().unwrap();
        let in_probe = |f: &&Frame| {
            runs.iter()
                .any(|r| f.handed >= r.started && f.handed <= r.stopped)
        };
        (
            stream_read(list.iter().filter(in_probe)),
            stream_read(list.iter().filter(|f| !in_probe(f))),
        )
    };
    let read = read_at.map(|t| t.saturating_sub(O32_STEP_AT));
    println!(
        "O32 | {schedule:?} | probes {} over {:.1} s, resets {resets} | the step read {} | \
         padding {} B in all, {:.1} kB a minute before the step | the probes' queue over the \
         least: most {:.1} ms, mean {:.1} ms | link peak over the stream alone: most {:.1} ms | \
         least {:.1} ms at the step, {:.1} ms at the end | frames in probes: {} | frames \
         outside: {} | viewer key-frame asks: none (the harness's viewer never asks)",
        runs.len(),
        span.as_secs_f64(),
        read.map_or("never".to_owned(), |r| format!(
            "{:.1} s after the step",
            r.as_secs_f64()
        )),
        padding,
        padding_before as f64 / 1e3 / (O32_STEP_AT.saturating_sub(WARM).as_secs_f64() / 60.0),
        msf(queue_most),
        msf(queue_mean),
        msf(bump),
        msf(least_at_step.unwrap_or_default()),
        msf(s.least.unwrap_or_default()),
        inside.describe(),
        outside.describe(),
    );
    s.close().await;
    assert!(read.is_some(), "the step was never read");
}

/// O32: a probe every 4 s while the want stands, over the step-up shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn o32_every_4_s_over_a_step_up() {
    o32(Schedule::Every(O32_FIRST), Duration::from_secs(100)).await;
}

/// O32: the doubling interval, back to 4 s on a least that fell 1 ms, over
/// the step-up shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn o32_doubling_over_a_step_up() {
    o32(
        Schedule::Doubling { least: Some(ms(1)) },
        Duration::from_secs(150),
    )
    .await;
}

/// O32: the doubling interval with no reset on the least, over the step-up
/// shape: the bound where a step does not move the least.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn o32_doubling_without_a_least_reset_over_a_step_up() {
    o32(Schedule::Doubling { least: None }, Duration::from_secs(150)).await;
}
