// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-148 P3-3's harness: the session's probes in a closed loop with the
//! governor, over the vendored SCTP and `media_delivery`'s shaped link, in
//! real time. These are measurements, not CI gates (D44): each runs alone,
//! and its numbers go into `docs/rate-control.md`.
//!
//! `cargo test -p roomlerd --lib media_probe::session::harness::<name> --
//! --ignored --exact --nocapture`
//!
//! A cell is the VP9-444 data-channel pump, which starts the probe task with
//! no train (D36), as `peer.rs` runs it. At each frame, 30 a second: the
//! delivery sampler's gate; a skip while the send channel is full or the
//! budget holds, handed to the governor as the sampler classes it, and the
//! gate again 2 ms later; the frame's reading; the governor's viewer window
//! and its tick, whose applied rate sizes the frame (the loop's close: the
//! encoder makes what the governor applies); the watermark; the frame into a
//! send channel two deep. Every 30 frames, the plan's facts and the sampler's
//! heartbeat, which folds a probe's reading into the governor's bracket and
//! publishes the probe task's terms. A send task writes each frame in 16 KiB
//! messages, as the pumps' do. The probe task is [`run`] itself on the
//! association, its `rc-probe` the association's stream 1, opened at its
//! first probe. Two things are not the pump's own: the frames are the
//! governor's rate in bytes, not an encoder's, and the send task is a copy of
//! the pumps', on a raw SCTP stream: the pumps' own is inline in
//! `media_pump_vp9_444_dc` and needs a peer connection, a capture and an
//! encoder.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant as Clock;

use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use webrtc::sctp::association::Association;
use webrtc::sctp::association::delivery::DeliveryClock;
use webrtc::sctp::association::gauges::GaugeReader;
use webrtc::sctp::association::windows::WindowHandle;
use webrtc::sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;
use webrtc::sctp::stream::Stream;

use super::*;
use crate::encode::governor::{AppliedBitrate, GateSkip, GovernorFlags, RateGovernor};
use crate::media_delivery::DeliverySampler;
use crate::media_delivery::shaped_link::{self, Noise, OpenPath, Outages, ShapedConn, Tap, Tapped};
use crate::media_inflight::{Mode as Budget, PumpCount};
use crate::media_probe::{Mode as Probes, SctpMeters, Unsent};
use crate::media_train::cells::TURN;

/// The pump's frame rate, and its heartbeat: every 30 frames (`peer.rs`, the
/// VP9-444 pump's `frames_encoded.is_multiple_of(30)`).
const FPS: u32 = 30;
const BEAT_FRAMES: u64 = 30;
/// The VP9-444 pump's send channel and its watermark on a relay (`peer.rs`).
const DEPTH: usize = 2;
const WATERMARK: usize = 256 * 1024;
/// The send task's message (`peer.rs`, `SCTP_CHUNK_SIZE`).
const SLICE: usize = 16 * 1024;
/// The video stream; the probe task's `rc-probe` is stream 1.
const VIDEO: u16 = 2;
/// The link's packet: 1,228 bytes, 1,200 of them payload (D42).
const PAYLOAD: u64 = 1_200;
const PACKET: u64 = 1_228;
/// The watcher's step, and how often it keeps the acknowledged count.
const POLL: Duration = Duration::from_millis(1);
const ACKED_EVERY: Duration = Duration::from_millis(100);
/// The pump's skip: the gate again 2 ms later (`peer.rs`).
const RETRY: Duration = Duration::from_millis(2);
/// The link in every cell: 80 ms, a 1 s queue at each end (O32's shape).
/// `ROOMLERD_HARNESS_RTT_MS` runs every cell at another round trip.
const RTT: Duration = Duration::from_millis(80);
const QUEUE: Duration = Duration::from_secs(1);
/// The smallest frame the pump makes.
const SMALLEST: u64 = 200;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn mbps(bps: u64) -> f64 {
    bps as f64 / 1e6
}

fn msf(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// The link a cell runs on. The agent's direction is the one read.
#[derive(Debug, Clone, Copy)]
enum Shape {
    Plain {
        bps: u64,
    },
    /// The agent's direction goes at `to` from `at` after the link's start.
    Stepped {
        bps: u64,
        at: Duration,
        to: u64,
    },
    /// The whole link stops for `len` at `at` after its start, and again
    /// every `at` after that.
    Outage {
        bps: u64,
        at: Duration,
        len: Duration,
    },
    /// FR-148 D96 — each packet's delivery comes up to `jitter` late, both
    /// ways, each direction its own seeded draws ([`shaped_link::Noise`]),
    /// in order: a return path that spreads as a field path's does.
    Spread {
        bps: u64,
        jitter: Duration,
    },
}

impl Shape {
    fn ends(self, t0: Clock, rtt: Duration) -> (ShapedConn, ShapedConn) {
        match self {
            Shape::Plain { bps } => shaped_link::shaped(bps, rtt / 2, QUEUE),
            Shape::Spread { bps, jitter } => shaped_link::shaped_noisy(
                bps,
                rtt / 2,
                QUEUE,
                Noise {
                    seed: 0x00F1_5EED,
                    jitter,
                    stall: Duration::ZERO,
                    stall_every: Duration::ZERO,
                },
            ),
            Shape::Stepped { bps, at, to } => {
                let (agent, viewer) = shaped_link::shaped(bps, rtt / 2, QUEUE);
                (agent.with_step(t0 + at, to), viewer)
            }
            Shape::Outage { bps, at, len } => {
                shaped_link::shaped_outaged(bps, rtt / 2, QUEUE, Outages { t0, every: at, len })
            }
        }
    }

    fn bps(self) -> u64 {
        let (Shape::Plain { bps }
        | Shape::Stepped { bps, .. }
        | Shape::Outage { bps, .. }
        | Shape::Spread { bps, .. }) = self;
        bps
    }

    /// The SCTP payload the agent's direction carries a second (D42), before
    /// a step.
    fn payload_bps(self) -> u64 {
        self.bps() * PAYLOAD / PACKET
    }

    /// One packet's serialisation on the link, before a step.
    fn packet_time(self) -> Duration {
        Duration::from_micros(PACKET * 8 * 1_000_000 / self.bps())
    }
}

/// One cell: the link, the transport, the plan, the switches, and what the
/// viewer does.
#[derive(Debug, Clone, Copy)]
struct Cell {
    name: &'static str,
    shape: Shape,
    /// The link's round trip.
    rtt: Duration,
    /// A relay is constrained: the pump's transport as its plan reads it.
    constrained: bool,
    /// The plan's ceiling, the pump's `bitrate_cap`; `u32::MAX`, the VP9-444
    /// pump's direct cap, is none.
    ceiling: u32,
    budget: Budget,
    probes: Probes,
    run_for: Duration,
    /// The viewer's key-frame asks, this long after the link's start.
    asks: &'static [Duration],
    /// O32's read: the run ends 2 s after the bracket's low edge passed 1.2
    /// times the link before the step, at a heartbeat after this.
    read_after: Option<Duration>,
}

impl Cell {
    /// A relay at 4 Mbit/s under the VP9-444 pump's relay cap, 3 Mbit/s
    /// (`relay_max_bps`), which the encoder pins: W-rate stands, its top
    /// twice the cap (`wants`), over the link. The budget in shadow,
    /// `path_probe=session`.
    fn relay(name: &'static str) -> Self {
        Self {
            name,
            shape: Shape::Plain { bps: 4_000_000 },
            rtt: std::env::var("ROOMLERD_HARNESS_RTT_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .map_or(RTT, Duration::from_millis),
            constrained: true,
            ceiling: crate::encode::relay_max_bps(),
            budget: Budget::Shadow,
            probes: Probes::Session,
            run_for: secs(90),
            asks: &[],
            read_after: None,
        }
    }
}

/// One frame the pump handed to the send channel, and what became of it.
#[derive(Debug, Clone, Copy)]
struct Frame {
    handed: Clock,
    len: u64,
    /// Its messages on the video stream, once written: the first's number,
    /// counted from the stream's first message, and how many.
    msgs: Option<(u64, u64)>,
    written: Option<Clock>,
    /// R7: dated from its own chunks, read off the link once the run ends
    /// ([`Chunks::date`]): `left`, when its last chunk was first put on the
    /// link; `acked`, when the agent was handed the SACK that covered the
    /// last of its chunks, cumulatively or in a gap block.
    left: Option<Clock>,
    acked: Option<Clock>,
    /// The rest of its trip, off the link.
    trail: Option<Trail>,
    /// R7: when its first chunk was first put on the link, and the longest
    /// any of its chunks waited for that behind the one before it.
    first_out: Option<Clock>,
    gap: Option<Duration>,
}

/// R7: a frame's trip past `left`, off the link: its last chunk at the
/// bottleneck and at the viewer, and the SACK that covered the last of its
/// chunks.
#[derive(Debug, Clone, Copy)]
struct Trail {
    /// When the bottleneck began serialising the packet that first carried
    /// its last chunk (its wait runs from `left`), and when it finished.
    wire: Option<(Clock, Clock)>,
    /// When the viewer was handed the last of its chunks to be covered.
    arrived: Option<Clock>,
    /// When the viewer put on the link the SACK that covered it.
    sack_sent: Option<Clock>,
    /// The last of its chunks to be covered was its last chunk.
    in_order: bool,
}

/// What the cell's tasks share.
struct Rig {
    cell: Cell,
    sid: bson::oid::ObjectId,
    t0: Clock,
    state: Arc<ProbeState>,
    frames: StdMutex<Vec<Frame>>,
    /// Each padding message's write, and its length.
    writes: StdMutex<Vec<Clock>>,
    msg: AtomicU64,
    /// Each probe's span as `ProbeState::fence` answers it.
    spans: StdMutex<Vec<(Clock, Option<Clock>)>>,
    /// The acknowledged bytes, every [`ACKED_EVERY`].
    acked: StdMutex<Vec<(Clock, u64)>>,
    /// The least acknowledgement delay the watcher saw, microseconds
    /// (`u64::MAX`: none): the least sample delay with no probe, whose terms
    /// carry it otherwise.
    least: AtomicU64,
    stop: AtomicBool,
    read: AtomicBool,
}

impl Rig {
    /// Whether `at` lies inside a probe's span.
    fn in_span(&self, at: Instant) -> bool {
        self.state
            .fence(at)
            .is_some_and(|f| f.start <= at && f.inside(at))
    }
}

/// The bracket and the terms at one heartbeat.
#[derive(Debug, Clone, Copy)]
struct Beat {
    t: Duration,
    applied: u32,
    low: Option<u64>,
    high: Option<u64>,
    floor: Option<u64>,
    terms: Option<Terms>,
    /// A want stood, and the stall rule's terms held (`room`'s R3: the
    /// budget stalled, or still within QUIET): where it holds, the stall
    /// rule, and not a want's absence, kept a probe out (R6, printed).
    stall_held: bool,
}

/// What the pump counts, inside a probe's span and outside one.
#[derive(Debug, Default)]
struct Pumped {
    beats: Vec<Beat>,
    frames: u64,
    /// Passes the full send channel shut.
    full: u64,
    /// Passes the budget's hold shut, and the holds the governor heard.
    held_in: u64,
    held_out: u64,
    heard_in: u64,
    heard_out: u64,
    /// The AIMD's decreases, and the watermark's sheds.
    dec_in: u64,
    dec_out: u64,
    sheds: u64,
    /// When the bracket's low edge first read the step (O32).
    read_at: Option<Duration>,
}

impl Pumped {
    fn note(&mut self, target: &mut u64, applied: Option<AppliedBitrate>, in_span: bool) {
        let Some(a) = applied else { return };
        if a.why.to_string().contains("decrease") {
            if in_span {
                self.dec_in += 1;
            } else {
                self.dec_out += 1;
            }
        }
        *target = u64::from(a.bps);
    }
}

/// The pump, as the VP9-444 data-channel pump runs on a relay (module doc).
async fn pump(
    rig: Arc<Rig>,
    mut sampler: DeliverySampler,
    tx: mpsc::Sender<(usize, Bytes)>,
    video: Arc<Stream>,
    clock: DeliveryClock,
    gauges: GaugeReader,
) -> Pumped {
    let cell = rig.cell;
    let mut governor = RateGovernor::new(FPS, DEPTH, GovernorFlags::default(), 0, None, rig.t0);
    // The VP9-444 pump's floor on a relay (`area_min_bitrate_bps`).
    let floor = crate::encode::area_min_bitrate_bps(1_280, 800, cell.constrained);
    let mut out = Pumped::default();
    let mut every = tokio::time::interval(Duration::from_secs(1) / FPS);
    every.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let (mut target, mut encoded, mut sent_total) = (0_u64, 0_u64, 0_u64);
    let mut asks = cell.asks.iter().copied().peekable();
    let mut key_pending = false;
    let mut retry = false;
    while !rig.stop.load(Ordering::SeqCst) {
        if !retry {
            every.tick().await;
        }
        retry = false;
        let now = Clock::now();
        let in_span = rig.in_span(Instant::from_std(now));
        if asks
            .peek()
            .is_some_and(|&a| now.saturating_duration_since(rig.t0) >= a)
        {
            asks.next();
            crate::session_telemetry::counters(rig.sid).note_keyframe_ask(true);
            key_pending = true;
        }
        sampler.gate_with(&mut governor, &clock, &gauges, cell.constrained, false);
        let full = tx.capacity() == 0;
        if full || sampler.shuts() {
            match (full, in_span) {
                (true, _) => out.full += 1,
                (false, true) => out.held_in += 1,
                (false, false) => out.held_out += 1,
            }
            sampler.note_gate(full, false);
            let mut heard = false;
            let applied = sampler.on_skip(false, |s| {
                heard = matches!(s, GateSkip::BudgetHold(_));
                governor.on_gate_skip(s)
            });
            if heard {
                if in_span {
                    out.heard_in += 1;
                } else {
                    out.heard_out += 1;
                }
            }
            out.note(&mut target, applied, in_span);
            tokio::time::sleep(RETRY).await;
            retry = true;
            continue;
        }
        sampler.on_frame_with(&mut governor, &clock, &gauges);
        let _ = governor.tick_viewer_window(
            now,
            FPS,
            || 0,
            || 0,
            || 0,
            cell.constrained,
            |divisor| divisor,
            sent_total,
        );
        let applied =
            governor.pre_encode_tick(cell.ceiling, floor, cell.constrained, tx.capacity(), now);
        out.note(&mut target, applied, in_span);
        if target == 0 {
            target = u64::from(governor.applied_bps());
        }
        encoded += 1;
        let key = std::mem::take(&mut key_pending);
        let len = (target / 8 / u64::from(FPS)).max(SMALLEST) * if key { 4 } else { 1 };
        if sampler.sheds(video.buffered_amount() > WATERMARK) {
            out.sheds += 1;
            let applied = governor.on_send_overflow(now);
            out.note(&mut target, applied, in_span);
            sampler.note_watermark();
        } else {
            let wire = Bytes::from(vec![0x5a; usize::try_from(len).unwrap_or(usize::MAX)]);
            let mut list = rig.frames.lock().unwrap();
            if tx.try_send((list.len(), wire)).is_ok() {
                list.push(Frame {
                    handed: now,
                    len,
                    msgs: None,
                    written: None,
                    left: None,
                    acked: None,
                    trail: None,
                    first_out: None,
                    gap: None,
                });
                drop(list);
                sampler.on_handed(len);
                sent_total += len;
                out.frames += 1;
                if key {
                    sampler.note_key_frame();
                }
            } else {
                drop(list);
                sampler.note_full();
            }
        }
        if encoded.is_multiple_of(BEAT_FRAMES) {
            sampler.note_plan(Plan::of(
                cell.constrained,
                cell.ceiling,
                false,
                key_pending,
                false,
            ));
            sampler.heartbeat_with(rig.sid, &mut governor, &clock, &gauges);
            let at = Clock::now();
            let view = governor.path_view(at, None);
            let bps = |n: Option<crate::encode::pipe::PathNumber>| n.map(|n| u64::from(n.bps));
            let terms = rig.state.terms();
            let beat = Beat {
                t: at.saturating_duration_since(rig.t0),
                applied: governor.applied_bps(),
                low: bps(view.model_low),
                high: bps(view.model_high),
                floor: bps(view.model_floor),
                terms,
                stall_held: terms.is_some_and(|t| {
                    !wants(&t).0.is_empty() && (t.stalled || within(t.still_at, QUIET, at.into()))
                }),
            };
            if let (Some(after), Some(low)) = (cell.read_after, beat.low)
                && out.read_at.is_none()
                && beat.t >= after
                && low * 10 > cell.shape.payload_bps() * 12
            {
                out.read_at = Some(beat.t);
                rig.read.store(true, Ordering::SeqCst);
            }
            out.beats.push(beat);
        }
    }
    out
}

/// The send task: each frame in 16 KiB messages on the stream's channel,
/// its bytes the pump's own until SCTP takes them; after the last, when, and
/// which of the stream's messages are its own. An ordered stream numbers its
/// messages from 0 (their stream sequence number, modulo 2^16), and this
/// task is the stream's only writer, so the count names them.
async fn send(
    rig: Arc<Rig>,
    video: Arc<Stream>,
    mut rx: mpsc::Receiver<(usize, Bytes)>,
    count: PumpCount,
) {
    let mut messages = 0_u64;
    while let Some((i, wire)) = rx.recv().await {
        let mut unsent = count.unsent(wire.len());
        let first = messages;
        let mut off = 0;
        while off < wire.len() {
            let end = (off + SLICE).min(wire.len());
            if video.write(&wire.slice(off..end)).await.is_err() {
                return;
            }
            messages += 1;
            unsent.sent(end - off);
            off = end;
        }
        let written = Clock::now();
        let mut list = rig.frames.lock().unwrap();
        list[i].msgs = Some((first, messages - first));
        list[i].written = Some(written);
    }
}

/// The watcher, a step each [`POLL`]: each probe's span, the acknowledged
/// count, and the least acknowledgement delay.
async fn watch(rig: Arc<Rig>, clock: DeliveryClock, gauges: GaugeReader) {
    let mut kept: Option<Clock> = None;
    while !rig.stop.load(Ordering::SeqCst) {
        let now = Clock::now();
        let acked = clock.read().acked_bytes;
        if let Some(d) = gauges.peek().ack_delay {
            let us = u64::try_from(d.as_micros()).unwrap_or(u64::MAX - 1);
            rig.least.fetch_min(us, Ordering::SeqCst);
        }
        if let Some(f) = rig.state.fence(Instant::from_std(now)) {
            let (start, end) = (f.start.into_std(), f.end.map(Instant::into_std));
            let mut spans = rig.spans.lock().unwrap();
            match spans.last_mut() {
                Some(s) if s.0 == start => s.1 = end,
                _ => spans.push((start, end)),
            }
        }
        if kept.is_none_or(|k| now.saturating_duration_since(k) >= ACKED_EVERY) {
            kept = Some(now);
            rig.acked.lock().unwrap().push((now, acked));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// R7: what the link carried of the association, read off its taps once a
/// run ends ([`Tap`]): each DATA chunk's first transmission and its arrival
/// at the viewer, and the first SACK the agent was handed that covered it.
/// A TSN is read as its distance from the first DATA chunk's, in serial
/// arithmetic (RFC 1982), so a run's TSNs never wrap.
struct Chunks {
    /// The agent's packets on the link.
    sent: Vec<Tapped>,
    /// By TSN: the packet in `sent` that first carried it.
    first: Vec<Option<usize>>,
    /// By TSN: when the viewer was first handed it.
    arrived: Vec<Option<Clock>>,
    /// By TSN: the first SACK in `sacks` that covered it.
    covered: Vec<Option<usize>>,
    /// Each SACK the agent was handed: when, and when the viewer put it on
    /// the link. The n-th packet the agent is handed is the n-th the viewer
    /// sent: one queue each way, in order, and none lost on the way back.
    sacks: Vec<(Clock, Option<Clock>)>,
    /// The video stream's messages in order: the TSN of each one's first
    /// chunk and, once it was sent, of its last.
    messages: Vec<(usize, Option<usize>)>,
}

impl Chunks {
    fn read(agent: &Tap, viewer: &Tap) -> Self {
        let sent = agent.sent();
        let base = sent
            .iter()
            .find_map(|p| p.data.first())
            .map_or(0, |d| d.tsn);
        let at = |tsn: u32| usize::try_from(tsn.wrapping_sub(base) as i32).ok();
        let mut first: Vec<Option<usize>> = Vec::new();
        let mut messages: Vec<(usize, Option<usize>)> = Vec::new();
        for (k, p) in sent.iter().enumerate() {
            for d in &p.data {
                let Some(i) = at(d.tsn) else { continue };
                if first.len() <= i {
                    first.resize(i + 1, None);
                }
                if first[i].is_some() {
                    continue; // A retransmission.
                }
                first[i] = Some(k);
                if d.stream != VIDEO {
                    continue;
                }
                if d.first {
                    // The stream's messages leave in their order, each
                    // numbered by its sequence number, modulo 2^16.
                    assert_eq!(
                        d.ssn,
                        messages.len() as u16,
                        "the video stream's message {} at TSN {}",
                        messages.len(),
                        d.tsn
                    );
                    messages.push((i, None));
                }
                if d.last
                    && let Some(m) = messages.last_mut()
                {
                    m.1 = Some(i);
                }
            }
        }
        let len = first.len();
        let mut arrived = vec![None; len];
        for p in viewer.handed() {
            for d in &p.data {
                if let Some(i) = at(d.tsn).filter(|&i| i < len)
                    && arrived[i].is_none()
                {
                    arrived[i] = Some(p.at);
                }
            }
        }
        let back = viewer.sent();
        let mut covered = vec![None; len];
        let mut sacks = Vec::new();
        // The TSNs under this one are covered cumulatively.
        let mut through = 0;
        for (n, p) in agent.handed().iter().enumerate() {
            let Some(s) = &p.sack else { continue };
            let k = sacks.len();
            let departed = back
                .get(n)
                .filter(|v| v.sack.as_ref() == Some(s))
                .map(|v| v.at);
            sacks.push((p.at, departed));
            let cum = i64::from(s.cumulative.wrapping_sub(base) as i32);
            let upto = usize::try_from(cum + 1).unwrap_or(0).min(len);
            for c in covered.iter_mut().take(upto).skip(through) {
                c.get_or_insert(k);
            }
            through = through.max(upto);
            for &(from, to) in &s.gaps {
                for i in cum + i64::from(from)..=cum + i64::from(to) {
                    if let Some(c) = usize::try_from(i).ok().and_then(|i| covered.get_mut(i)) {
                        c.get_or_insert(k);
                    }
                }
            }
        }
        Self {
            sent,
            first,
            arrived,
            covered,
            sacks,
            messages,
        }
    }

    /// `f`'s dates from its own chunks: `left`, its last chunk's first
    /// transmission; `acked`, the first SACK the agent was handed that
    /// covered the last of its chunks to be covered; and its trail. A frame
    /// whose chunks were not all sent keeps no dates, and one whose chunks
    /// were not all covered keeps no `acked`.
    fn date(&self, f: &mut Frame) {
        let Some((m, n)) = f.msgs else { return };
        let (Ok(m), Ok(n)) = (usize::try_from(m), usize::try_from(n)) else {
            return;
        };
        let Some(msgs) = self.messages.get(m..m + n) else {
            return;
        };
        if msgs.iter().any(|&(_, last)| last.is_none()) {
            return;
        }
        let Some(&(_, Some(last))) = msgs.last() else {
            return;
        };
        let Some(k) = self.first.get(last).copied().flatten() else {
            return;
        };
        f.left = Some(self.sent[k].at);
        // Its chunks' first transmissions in TSN order, the order the
        // association put them on the link.
        let outs: Vec<Clock> = msgs
            .iter()
            .flat_map(|&(from, to)| from..=to.unwrap_or(from))
            .filter_map(|i| self.first.get(i).copied().flatten())
            .map(|k| self.sent[k].at)
            .collect();
        f.first_out = outs.first().copied();
        f.gap = f.first_out.map(|_| {
            outs.windows(2)
                .map(|p| p[1].saturating_duration_since(p[0]))
                .max()
                .unwrap_or_default()
        });
        let wire = self.sent[k].wire;
        // The last of its chunks to be covered: when, its TSN, its SACK.
        let mut closing: Option<(Clock, usize, usize)> = None;
        for &(from, to) in msgs {
            for i in from..=to.unwrap_or(from) {
                let Some(s) = self.covered.get(i).copied().flatten() else {
                    return;
                };
                let at = self.sacks[s].0;
                if closing.is_none_or(|(t, _, _)| at >= t) {
                    closing = Some((at, i, s));
                }
            }
        }
        let Some((at, i, s)) = closing else { return };
        f.acked = Some(at);
        f.trail = Some(Trail {
            wire,
            arrived: self.arrived.get(i).copied().flatten(),
            sack_sent: self.sacks[s].1,
            in_order: i == last,
        });
    }
}

/// The probe task's link: the association's handles, and `rc-probe` its
/// stream 1, each padding message's write kept.
struct OnTheLink {
    agent: Arc<Association>,
    rig: Arc<Rig>,
}

struct Padding {
    stream: Arc<Stream>,
    rig: Arc<Rig>,
}

impl Link for OnTheLink {
    type Writer = Padding;
    type Windows = WindowHandle;
    type Control = Stream;

    fn handles(&self) -> Reach<Handles<WindowHandle>> {
        Reach::Ready(Handles {
            meters: Arc::new(SctpMeters::new(
                self.agent.delivery_clock(),
                self.agent.gauges(),
            )),
            pacer: self.agent.pacer(),
            windows: self.agent.windows(),
        })
    }

    async fn open_probe(&self) -> Result<Padding, Unopened> {
        let stream = self
            .agent
            .open_stream(1, PayloadProtocolIdentifier::Binary)
            .await
            .map_err(|_| Unopened::Refused)?;
        Ok(Padding {
            stream,
            rig: Arc::clone(&self.rig),
        })
    }

    fn alive(&self) -> bool {
        true
    }
}

impl ProbeWriter for Padding {
    async fn send_within(&self, message: &Bytes, bound: Duration) -> Result<(), Unsent> {
        self.rig.writes.lock().unwrap().push(Clock::now());
        self.rig.msg.store(message.len() as u64, Ordering::SeqCst);
        self.stream.send_within(message, bound).await
    }

    async fn buffered(&self) -> usize {
        self.stream.buffered_amount()
    }
}

/// One `path probe` line: its time from the link's start (the capture's
/// uptime) and its fields.
#[derive(Debug, Clone)]
struct Line {
    t: Duration,
    fields: Vec<(String, String)>,
}

impl Line {
    fn get(&self, name: &str) -> &str {
        self.fields
            .iter()
            .find(|(n, _)| n == name)
            .map_or("", |(_, v)| v.as_str())
    }

    fn num(&self, name: &str) -> u64 {
        self.get(name).parse().unwrap_or(0)
    }

    fn ran(&self) -> bool {
        self.get("ran") == "true"
    }

    fn short(&self) -> String {
        if !self.ran() {
            return format!(
                "{:6.1}s skip wants={} why={} interval_s={}",
                self.t.as_secs_f64(),
                self.get("wants"),
                self.get("why"),
                self.get("interval_s")
            );
        }
        let high = self.get("high_bps").parse::<u64>().ok().map(mbps);
        format!(
            "{:6.1}s ran  wants={} stop={} start={:.3} target={:.3} pipe={:.3} low={:.3} high={} \
             moved={} lent={:.3} written={} wire={} rounds={} noise={} ms={} interval_s={} \
             step_ms={} windows={} refused={}",
            self.t.as_secs_f64(),
            self.get("wants"),
            self.get("stop"),
            mbps(self.num("start_bps")),
            mbps(self.num("target_bps")),
            mbps(self.num("pipe_bps")),
            mbps(self.num("low_bps")),
            high.map_or("none".to_owned(), |h| format!("{h:.3}")),
            self.get("moved"),
            mbps(self.num("lent_bps")),
            self.num("written"),
            self.num("wire_bytes"),
            self.num("rounds"),
            self.get("noise"),
            self.num("duration_ms"),
            self.get("interval_s"),
            self.get("step_ms"),
            self.get("windows"),
            self.get("refused"),
        )
    }
}

fn lines_of(text: &str) -> Vec<Line> {
    text.lines()
        .filter_map(|l| {
            let at = l.find(LINE)?;
            let t = l
                .trim_start()
                .split('s')
                .next()
                .and_then(|s| s.parse::<f64>().ok())
                .map_or(Duration::ZERO, Duration::from_secs_f64);
            let fields = l[at + LINE.len()..]
                .split_whitespace()
                .filter_map(|f| f.split_once('='))
                .map(|(n, v)| (n.to_owned(), v.to_owned()))
                .collect();
            Some(Line { t, fields })
        })
        .collect()
}

/// One frame's delay, from its write into SCTP.
#[derive(Debug, Clone, Copy)]
struct Delay {
    /// Its write, from the link's start.
    t: Duration,
    len: u64,
    /// Its wait in the send channel; from its write to its last chunk's
    /// first transmission (its pending time), and from there to the SACK
    /// that covered the last of its chunks.
    channel: Duration,
    wait: Duration,
    ack: Duration,
    /// R7: the rest of its trip, off the link.
    parts: Option<Parts>,
    /// From its write to its last byte's acknowledgement, less its own
    /// chunks' link time ahead of its last ([`Run::own_ahead`]): what the
    /// least round trip, a standing queue and a padding message ahead of it
    /// add up to.
    delay: Duration,
    /// Written inside a probe's span, and inside the span's padding.
    inside: bool,
    padding: bool,
}

/// R7: a frame's trip from its last chunk's first transmission to the SACK
/// that covered the last of its chunks, in its parts.
#[derive(Debug, Clone, Copy)]
struct Parts {
    /// The packet that carried its last chunk: its wait at the bottleneck,
    /// and its serialisation there.
    queued: Duration,
    wire: Duration,
    /// From the bottleneck to the viewer's reader: the link's one way and
    /// its delivery.
    out: Duration,
    /// The receiver's ack delay: from the viewer's reader being handed the
    /// last of its chunks to be covered to the SACK that covered it leaving.
    receiver: Duration,
    /// That SACK's return, to the agent's reader.
    back: Duration,
    in_order: bool,
}

impl Parts {
    fn of(f: &Frame) -> Option<Self> {
        let (left, acked, t) = (f.left?, f.acked?, f.trail?);
        let (start, end) = t.wire?;
        let (arrived, sack) = (t.arrived?, t.sack_sent?);
        Some(Self {
            queued: start.saturating_duration_since(left),
            wire: end.saturating_duration_since(start),
            out: arrived.saturating_duration_since(end),
            receiver: sack.saturating_duration_since(arrived),
            back: acked.saturating_duration_since(sack),
            in_order: t.in_order,
        })
    }
}

/// What a cell's run gave.
struct Run {
    cell: Cell,
    t0: Clock,
    end: Option<End>,
    pumped: Pumped,
    frames: Vec<Frame>,
    writes: Vec<Clock>,
    msg: u64,
    spans: Vec<(Clock, Option<Clock>)>,
    acked: Vec<(Clock, u64)>,
    /// The least acknowledgement delay the watcher saw over the run.
    least_sample: Option<Duration>,
    lines: Vec<Line>,
}

impl Run {
    fn at(&self, t: Clock) -> Duration {
        t.saturating_duration_since(self.t0)
    }

    fn ran(&self) -> Vec<&Line> {
        self.lines.iter().filter(|l| l.ran()).collect()
    }

    /// Each span's start and end from the link's start; an open one ends at
    /// its bound.
    fn span_times(&self) -> Vec<(Duration, Duration)> {
        self.spans
            .iter()
            .map(|&(s, e)| (self.at(s), self.at(e.unwrap_or(s + SPAN))))
            .collect()
    }

    fn inside(&self, t: Clock) -> bool {
        let t = self.at(t);
        self.span_times().iter().any(|&(s, e)| t >= s && t <= e)
    }

    /// The probe task's step: the median gap between two padding writes in
    /// one span, under 20 ms (a gap the pending queue or the meter held is
    /// longer).
    fn step(&self) -> Option<Duration> {
        let mut gaps: Vec<Duration> = self
            .writes
            .windows(2)
            .map(|w| w[1].saturating_duration_since(w[0]))
            .filter(|&g| g < Duration::from_millis(20))
            .collect();
        gaps.sort();
        gaps.get(gaps.len() / 2).copied()
    }

    /// The reach (rule 6, one message a step): what the padding can carry
    /// at the task's step, bits a second of payload.
    fn reach_bps(&self) -> Option<u64> {
        let step = self.step()?.as_micros().max(1);
        Some(u64::try_from(u128::from(self.msg) * 8 * 1_000_000 / step).unwrap_or(u64::MAX))
    }

    /// The least the budget read, over the run.
    fn least(&self) -> Option<Duration> {
        self.pumped
            .beats
            .iter()
            .filter_map(|b| b.terms.and_then(|t| t.least))
            .min()
    }

    fn acked_between(&self, from: Duration, to: Duration) -> u64 {
        let at = |d: Duration| {
            self.acked
                .iter()
                .find(|&&(t, _)| self.at(t) >= d)
                .or(self.acked.last())
                .map_or(0, |&(_, a)| a)
        };
        at(to).saturating_sub(at(from))
    }

    /// The last heartbeat's bracket.
    fn last_beat(&self) -> Option<&Beat> {
        self.pumped.beats.last()
    }

    /// The link time of a frame's chunks ahead of its last: each 16 KiB
    /// message in chunks of [`PAYLOAD`], each a packet of its own with the
    /// headers [`PACKET`] adds. The least round trip carries the last.
    fn own_ahead(&self, len: u64) -> Duration {
        let head = PACKET - PAYLOAD;
        let (mut wire, mut last, mut left) = (0, 0, len);
        while left > 0 {
            let mut message = left.min(SLICE as u64);
            left -= message;
            while message > 0 {
                let chunk = message.min(PAYLOAD);
                message -= chunk;
                last = chunk + head;
                wire += last;
            }
        }
        Duration::from_nanos((wire - last) * 8 * 1_000_000_000 / self.cell.shape.bps())
    }

    /// Each span's padding: from its first padding write to a least round
    /// trip after its last.
    fn padding_times(&self, least: Duration) -> Vec<(Duration, Duration)> {
        self.span_times()
            .iter()
            .filter_map(|&(s, e)| {
                let mut writes = self
                    .writes
                    .iter()
                    .map(|&w| self.at(w))
                    .filter(|&w| w >= s && w <= e);
                let first = writes.next()?;
                Some((first, writes.next_back().unwrap_or(first) + least))
            })
            .collect()
    }

    /// Each acknowledged frame's delay.
    fn frame_delays(&self, least: Duration) -> Vec<Delay> {
        let padding = self.padding_times(least);
        self.frames
            .iter()
            .filter_map(|f| {
                let (w, l, a) = (f.written?, f.left?, f.acked?);
                let t = self.at(w);
                Some(Delay {
                    t,
                    len: f.len,
                    channel: w.saturating_duration_since(f.handed),
                    wait: l.saturating_duration_since(w),
                    ack: a.saturating_duration_since(l),
                    parts: Parts::of(f),
                    delay: a
                        .saturating_duration_since(w)
                        .saturating_sub(self.own_ahead(f.len)),
                    inside: self.inside(w),
                    padding: padding.iter().any(|&(s, e)| t >= s && t <= e),
                })
            })
            .collect()
    }

    fn describe(&self) -> String {
        let c = self.cell;
        let mut s = format!(
            "cell {}: link {:.2} Mbit/s ({:.3} payload) {:?}, rtt {:?}, constrained {}, ceiling {}, budget {:?}, probes {:?}, end {:?}\n",
            c.name,
            mbps(c.shape.bps()),
            mbps(c.shape.payload_bps()),
            c.shape,
            c.rtt,
            c.constrained,
            c.ceiling,
            c.budget,
            c.probes,
            self.end,
        );
        let ran = self.ran();
        let written: u64 = ran.iter().map(|l| l.num("written")).sum();
        let mut whys: Vec<(String, u32)> = Vec::new();
        for l in self.lines.iter().filter(|l| !l.ran()) {
            let why = l.get("why").to_owned();
            match whys.iter_mut().find(|(w, _)| *w == why) {
                Some((_, n)) => *n += 1,
                None => whys.push((why, 1)),
            }
        }
        s += &format!(
            "  probes {} ran, padding {} B; {} spans; skip lines {:?}\n",
            ran.len(),
            written,
            self.spans.len(),
            whys
        );
        for l in &self.lines {
            s += &format!("  {}\n", l.short());
        }
        let payload = c.shape.payload_bps();
        for (i, (a, b)) in self.span_times().iter().enumerate() {
            s += &format!(
                "  span {i}: {:.2}s to {:.2}s",
                a.as_secs_f64(),
                b.as_secs_f64()
            );
            // D95 (R1″): the terms the probe started from, the last
            // heartbeat's before its span, and the pipe they start.
            let terms = self
                .pumped
                .beats
                .iter()
                .rfind(|beat| beat.t <= *a && beat.terms.is_some())
                .and_then(|beat| beat.terms);
            if let Some((t, (bytes, over), least)) =
                terms.and_then(|t| Some((t, t.newest?, t.least?)))
            {
                let pipe0 = crate::media_train::beside::start_pipe((bytes, over), least, self.msg);
                let link_pipe = payload as f64 / 8.0 * least.as_secs_f64();
                s += &format!(
                    "; started from the newest figure {bytes} B over {:.0} ms ({:.3} C), \
                     the held rate {:.3} C, least {:.1} ms: pipe0 {pipe0} B ({:.3} C x least)",
                    msf(over),
                    bytes as f64 * 8.0 / over.as_secs_f64() / payload as f64,
                    t.rate_bps.unwrap_or(0) as f64 / payload as f64,
                    msf(least),
                    pipe0 as f64 / link_pipe,
                );
            }
            s += "\n";
        }
        for b in self.pumped.beats.iter().step_by(5) {
            let wants = b.terms.map(|t| Shown(wants(&t).0).to_string());
            s += &format!(
                "  beat {:6.1}s applied {:.3} low {:?} high {:?} floor {:?} wants {:?}\n",
                b.t.as_secs_f64(),
                mbps(u64::from(b.applied)),
                b.low.map(mbps),
                b.high.map(mbps),
                b.floor.map(mbps),
                wants
            );
        }
        if let Some(b) = self.last_beat() {
            s += &format!(
                "  bracket at the end ({:.1}s): low {:?} high {:?} floor {:?}, applied {:.3}\n",
                b.t.as_secs_f64(),
                b.low.map(mbps),
                b.high.map(mbps),
                b.floor.map(mbps),
                mbps(u64::from(b.applied))
            );
        }
        let p = &self.pumped;
        s += &format!(
            "  pump: frames {}, full {}, held in/out {}/{}, heard in/out {}/{}, AIMD decreases in/out {}/{}, sheds {}\n",
            p.frames,
            p.full,
            p.held_in,
            p.held_out,
            p.heard_in,
            p.heard_out,
            p.dec_in,
            p.dec_out,
            p.sheds
        );
        let gaps = self.writes.len().saturating_sub(1);
        s += &format!(
            "  padding writes {} ({} B a message), step {:?} ms (median of the gaps under 20 ms of {gaps}), reach {:?} Mbit/s; least {:?} ms\n",
            self.writes.len(),
            self.msg,
            self.step().map(msf),
            self.reach_bps().map(mbps),
            self.least().map(msf),
        );
        s
    }
}

/// One cell's run, its probe lines captured with their time from the start.
async fn measure(cell: Cell) -> Run {
    let _turn = TURN.lock().await;
    #[cfg(target_os = "windows")]
    crate::media_train::cells::keep_timer_resolution();
    #[cfg(target_os = "windows")]
    let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
    let log = roomler_log_capture::Captured::default();
    let subscriber = roomler_log_capture::fmt(log.clone())
        .with_target(false)
        .with_timer(tracing_subscriber::fmt::time::Uptime::default())
        .finish();
    let t0 = Clock::now();
    let run = roomler_log_capture::with_default_async(subscriber, session(cell, t0)).await;
    Run {
        lines: lines_of(&log.text()),
        ..run
    }
}

async fn session(cell: Cell, t0: Clock) -> Run {
    let (a, b) = cell.shape.ends(t0, cell.rtt);
    // R7: what each end carries, read off the link, for the frames' dates.
    let taps = (Arc::new(Tap::default()), Arc::new(Tap::default()));
    let (a, b) = (a.tapped(Arc::clone(&taps.0)), b.tapped(Arc::clone(&taps.1)));
    let (agent, viewer) = shaped_link::pair_opened(
        Arc::new(a),
        Arc::new(b),
        0,
        OpenPath::InitAck,
        Arc::default(),
    )
    .await;
    let agent = Arc::new(agent);
    let video = agent
        .open_stream(VIDEO, PayloadProtocolIdentifier::Binary)
        .await
        .unwrap();
    let rig = Arc::new(Rig {
        cell,
        sid: bson::oid::ObjectId::new(),
        t0,
        state: Arc::new(ProbeState::default()),
        frames: StdMutex::default(),
        writes: StdMutex::default(),
        msg: AtomicU64::new(0),
        spans: StdMutex::default(),
        acked: StdMutex::default(),
        least: AtomicU64::new(u64::MAX),
        stop: AtomicBool::new(false),
        read: AtomicBool::new(false),
    });
    let sampler = DeliverySampler::new(true);
    let sampler = match cell.budget {
        Budget::On => sampler.with_budget_on(),
        _ => sampler.with_budget(),
    };
    let mut sampler = sampler.with_path_probe(cell.probes);
    let probes = cell.probes.probes();
    if probes {
        sampler.hold_probe(Arc::clone(&rig.state));
    }
    let (tx, rx) = mpsc::channel(DEPTH);
    let sender = tokio::spawn(send(
        Arc::clone(&rig),
        Arc::clone(&video),
        rx,
        sampler.pump_count(),
    ));
    let watcher = tokio::spawn(watch(
        Arc::clone(&rig),
        agent.delivery_clock(),
        agent.gauges(),
    ));
    let pumper = tokio::spawn(pump(
        Arc::clone(&rig),
        sampler,
        tx,
        Arc::clone(&video),
        agent.delivery_clock(),
        agent.gauges(),
    ));
    let link = OnTheLink {
        agent: Arc::clone(&agent),
        rig: Arc::clone(&rig),
    };
    let ctx = LineContext {
        session_id: rig.sid,
        pump: crate::media_delivery::Pump::Vp9444Dc,
        ..crate::media_probe::line_tests::ctx()
    };
    let session_end = CancellationToken::new();
    let (life, guard) = Lifetime::new(&session_end);
    let task = async {
        if probes {
            Some(run(&link, &rig.state, &life, &ctx, None).await)
        } else {
            None
        }
    };
    let timer = async {
        let mut read: Option<Clock> = None;
        loop {
            let now = Clock::now();
            if rig.read.load(Ordering::SeqCst) {
                read.get_or_insert(now);
            }
            if now.saturating_duration_since(t0) >= cell.run_for
                || read.is_some_and(|r| now.saturating_duration_since(r) >= secs(2))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        drop(guard);
    };
    let (end, ()) = tokio::join!(task, timer);
    rig.stop.store(true, Ordering::SeqCst);
    let pumped = pumper.await.unwrap();
    let _ = watcher.await;
    sender.abort();
    let _ = sender.await;
    let _ = tokio::time::timeout(secs(5), agent.close()).await;
    let _ = tokio::time::timeout(secs(5), viewer.close()).await;
    let mut frames = rig.frames.lock().unwrap().clone();
    let chunks = Chunks::read(&taps.0, &taps.1);
    for f in &mut frames {
        chunks.date(f);
    }
    let writes = rig.writes.lock().unwrap().clone();
    let spans = rig.spans.lock().unwrap().clone();
    let acked = rig.acked.lock().unwrap().clone();
    let least = rig.least.load(Ordering::SeqCst);
    Run {
        cell,
        t0,
        end,
        pumped,
        frames,
        writes,
        msg: rig.msg.load(Ordering::SeqCst),
        spans,
        acked,
        least_sample: (least != u64::MAX).then(|| Duration::from_micros(least)),
        lines: Vec::new(),
    }
}

async fn measured(cell: Cell) -> Run {
    let run = measure(cell).await;
    println!("{}", run.describe());
    run
}

/// No want, no probe: on a direct path under the VP9-444 pump's cap, which
/// is no ceiling, no want can stand (`Plan::of`): no line, no span, no
/// `rc-probe`, no padding. On a 2 Mbit/s relay under the pump's relay cap,
/// 3 Mbit/s, the encoder is never pinned at the cap, so W-rate cannot stand,
/// and the only want is W-open's, before the association is measured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn no_probe_without_a_want() {
    let direct = measured(Cell {
        name: "direct, the VP9-444 cap",
        constrained: false,
        ceiling: u32::MAX,
        run_for: secs(30),
        ..Cell::relay("")
    })
    .await;
    let bound = measured(Cell {
        name: "relay at 2 Mbit/s, under its cap",
        shape: Shape::Plain { bps: 2_000_000 },
        run_for: secs(30),
        ..Cell::relay("")
    })
    .await;
    assert!(direct.lines.is_empty(), "no want, no line");
    assert!(
        direct.spans.is_empty() && direct.writes.is_empty(),
        "no probe"
    );
    let measured_at = bound
        .pumped
        .beats
        .iter()
        .find(|b| b.terms.is_some_and(|t| t.measured))
        .map(|b| b.t);
    for l in bound.ran() {
        assert_eq!(l.get("wants"), "open", "only W-open stands: {}", l.short());
    }
    for (start, _) in bound.span_times() {
        assert!(
            measured_at.is_none_or(|m| start <= m),
            "a span after the association was measured, at {start:?}"
        );
    }
}

/// The bracket converges on C: on a 4 Mbit/s relay, the low edge within 20 %
/// under C and never over it by more than the grain (AC2's bar, in payload),
/// and the high edge, where there is one, not under C by more than it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn the_bracket_converges_on_c() {
    let r = measured(Cell::relay("the bracket converges on C")).await;
    let c = r.cell.shape.payload_bps();
    let b = r.last_beat().expect("a heartbeat");
    let low = b.low.expect("a low edge");
    assert!(!r.ran().is_empty(), "a probe ran");
    assert!(low * 100 >= c * 80, "low {low} within 20 % under C {c}");
    assert!(low * 100 <= c * 105, "low {low} not over C {c}");
    assert!(
        b.high.is_none_or(|h| h * 100 >= c * 95),
        "high {:?} not under C {c}",
        b.high
    );
}

/// O32: the up-step read with the doubling as built. 4 Mbit/s stepping up to
/// 8 at 70 s; the relay cap 3 Mbit/s, so W-rate's top is 6 Mbit/s.
/// The read: the first heartbeat whose low edge passes 1.2 times the link
/// before the step. Its bar: within the interval in force at the step, a
/// probe, and the heartbeat that folds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn an_up_step_read_within_one_interval_and_a_probe() {
    let step = secs(70);
    let r = measured(Cell {
        name: "an up-step read",
        shape: Shape::Stepped {
            bps: 4_000_000,
            at: step,
            to: 8_000_000,
        },
        run_for: secs(200),
        read_after: Some(step),
        ..Cell::relay("")
    })
    .await;
    let before: Vec<&Line> = r
        .ran()
        .into_iter()
        .filter(|l| l.t < step && l.t + secs(60) >= step)
        .collect();
    let padding: u64 = before.iter().map(|l| l.num("written")).sum();
    let interval = r
        .lines
        .iter()
        .rfind(|l| l.t < step)
        .map(|l| secs(l.num("interval_s")));
    let read = r.pumped.read_at.map(|t| t.saturating_sub(step));
    println!(
        "O32: the step read {:?} s after it (interval at the step {:?}); padding in the minute before it {:.1} kB ({} probes); reach {:?} Mbit/s",
        read.map(|d| d.as_secs_f64()),
        interval,
        padding as f64 / 1e3,
        before.len(),
        r.reach_bps().map(mbps),
    );
    let read = read.expect("the step read");
    let bar = interval.unwrap_or(INTERVAL_MAX) + SPAN + secs(2);
    assert!(read <= bar, "the step read in {read:?}, over {bar:?}");
}

/// No probe while still or stalled, or after a viewer's ask. The stall half
/// (R6): an outage of 0.9 s every 20 s from 20 s, under SCTP's least RTO
/// (1 s) and the link's 1 s queue, so no loss moves R4's count; on a relay
/// whose ceiling, 2 Mbit/s, keeps the outage's frames under the watermark
/// (256 KiB), so nothing sheds and the encoder stays pinned; and the first
/// before the first reading, so W-rate stands through its window and the
/// stall rule alone keeps a probe out: the budget's still span, latched
/// between heartbeats (`Budget::take_stalled`), then its quiet. The ask
/// half: the viewer's key-frame asks at 42 s and 47 s. No span starts from
/// half a second into an outage to 9 s after it, or from 1 s after an ask
/// to 10 s after it; the skip lines there name the term. In the first
/// outage's window a want stands at a heartbeat while the stall rule's terms
/// hold (`stall_held`); with the stall rule removed from `room`, a probe
/// starts there. R4: no span stands across an outage it did not start
/// before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn no_probe_while_still_or_stalled_or_after_an_ask() {
    const ASKS: &[Duration] = &[Duration::from_secs(42), Duration::from_secs(47)];
    const OUTAGES: [u64; 3] = [20, 40, 60];
    let len = Duration::from_millis(900);
    let r = measured(Cell {
        name: "still, stalled, a viewer's ask",
        shape: Shape::Outage {
            bps: 4_000_000,
            at: secs(OUTAGES[0]),
            len,
        },
        ceiling: 2_000_000,
        asks: ASKS,
        run_for: secs(75),
        ..Cell::relay("")
    })
    .await;
    let mut windows: Vec<(&str, Duration, Duration)> = OUTAGES
        .iter()
        .map(|&o| {
            (
                "stall",
                secs(o) + Duration::from_millis(500),
                secs(o) + len + secs(9),
            )
        })
        .collect();
    let mut held_first = None;
    for &(_, from, to) in &windows {
        let held = r
            .pumped
            .beats
            .iter()
            .filter(|b| b.t >= from && b.t <= to && b.stall_held)
            .count();
        held_first.get_or_insert(held);
        println!("stall {from:?} to {to:?}: {held} heartbeats with a want the stall rule held");
    }
    assert!(
        held_first.is_some_and(|n| n > 0),
        "no want stood while the stall rule held in the first outage's window"
    );
    for o in OUTAGES.map(secs) {
        for (start, end) in r.span_times() {
            assert!(
                start < o || start >= o + len || end <= o,
                "a span from {start:?} to {end:?} stands across the outage at {o:?}, \
                 which it did not start before"
            );
        }
    }
    windows.extend(ASKS.iter().map(|&a| ("ask", a + secs(1), a + secs(10))));
    for (what, from, to) in windows {
        let whys: Vec<&str> = r
            .lines
            .iter()
            .filter(|l| !l.ran() && l.t >= from && l.t <= to)
            .map(|l| l.get("why"))
            .collect();
        println!("{what} {from:?} to {to:?}: skip lines {whys:?}");
        for (start, _) in r.span_times() {
            assert!(
                start < from || start > to,
                "a span starts at {start:?} in the {what} window {from:?} to {to:?}"
            );
        }
    }
}

/// Probe bytes within budget: on an 8 Mbit/s relay, where W-rate's top
/// (6 Mbit/s) is under C and a probe runs to its budget, the padding over any
/// minute up to a probe's line at most 3 % of the bytes the association
/// delivered in it (the first W-open probe's exemption aside).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn probe_bytes_within_budget() {
    let r = measured(Cell {
        name: "probe bytes within budget, 8 Mbit/s",
        shape: Shape::Plain { bps: 8_000_000 },
        ..Cell::relay("")
    })
    .await;
    let ran = r.ran();
    let exempt = ran.iter().position(|l| l.get("wants").contains("open"));
    for (i, l) in ran.iter().enumerate() {
        let from = l.t.saturating_sub(MINUTE);
        let spent: u64 = ran
            .iter()
            .enumerate()
            .filter(|&(k, m)| m.t >= from && m.t <= l.t && Some(k) != exempt)
            .map(|(_, m)| m.num("written"))
            .sum();
        let delivered = r.acked_between(from, l.t);
        let share = delivered * MINUTE_SHARE_PCT / 100;
        println!(
            "probe {i} at {:.1}s: padding over its minute {spent} B, share {share} B ({delivered} B delivered)",
            l.t.as_secs_f64()
        );
        assert!(
            spent <= share,
            "probe {i}: {spent} B over the share {share} B"
        );
    }
}

/// FR-148 D96 — a probe on a link with room stops on `plateau` only at the
/// link: a plateau's high edge is the full pipe's offered rate, a rate the
/// link did not carry, so it stands at 0.95 C or over (as in
/// [`the_bracket_converges_on_c`]). On an 8 Mbit/s link the relay's stream
/// fills about half of, a probe that plateaus under it read its samples'
/// spread as a queue: the slack is one message at the probe's rate, about
/// 1.2 ms here, and a sample whose packet never waited at the bottleneck
/// stands over the least by the two directions' delivery spread.
fn no_plateau_under_the_link(r: &Run) {
    let c = r.cell.shape.payload_bps();
    let ran = r.ran();
    assert!(!ran.is_empty(), "a probe ran");
    let mut under = Vec::new();
    for (i, l) in ran.iter().enumerate() {
        let high = l.get("high_bps").parse::<u64>().ok();
        println!(
            "probe {i} at {:.1}s: stop={} low {:.3} C high {}",
            l.t.as_secs_f64(),
            l.get("stop"),
            l.num("low_bps") as f64 / c as f64,
            high.map_or("none".to_owned(), |h| format!(
                "{:.3} C",
                h as f64 / c as f64
            )),
        );
        if l.get("stop") == "plateau" && high.is_some_and(|h| h * 100 < c * 95) {
            under.push(i);
        }
    }
    assert!(
        under.is_empty(),
        "probes {under:?} plateaued under 0.95 C ({c} bps)"
    );
}

/// D96's case on the harness's own link: its timer grain alone spreads a sample
/// 0.5-2.3 ms each way (measured on this harness).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn a_probe_with_room_reads_past_its_start() {
    let r = measured(Cell {
        name: "a probe with room, 8 Mbit/s",
        shape: Shape::Plain { bps: 8_000_000 },
        ..Cell::relay("")
    })
    .await;
    no_plateau_under_the_link(&r);
}

/// D96's case on a return path that spreads as a field path's does: each delivery
/// up to 2 ms late, both ways, over the harness's timer grain.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn a_probe_with_room_reads_past_its_start_on_a_spread_path() {
    let r = measured(Cell {
        name: "a probe with room, 8 Mbit/s, 2 ms of spread each way",
        shape: Shape::Spread {
            bps: 8_000_000,
            jitter: Duration::from_millis(2),
        },
        ..Cell::relay("")
    })
    .await;
    no_plateau_under_the_link(&r);
}

/// FR-148 D97 (red first) — a plateau beside a stream reads the link: every
/// probe that stops on `plateau` has its high edge, the pipe over the least
/// and the slack (`Beside::edge`), at 0.95 C or over
/// ([`no_plateau_under_the_link`]). On the 4 Mbit/s relay at its 3 Mbit/s cap
/// the stream stands at 0.77 C, and each frame, written at once, queues behind
/// itself at the bottleneck: its packets' samples stand over the least, a
/// real queue but the frame's, while the link idles between frames. Only a
/// sample within the slack starts the judgement again, in practice a frame's
/// head that found the bottleneck empty; where none comes for two
/// judgements, the probe plateaued in its first round with its pipe near its
/// start, the link 78 to 83 % busy, and its high edge read 0.84 to 0.94 C: a
/// link the probe never filled. At 150 ms N (1.5 to 2.1 ms on this harness)
/// is under one message at C (2.46 ms), so the slack is a message, and before
/// D97 a message at the estimate, which one bunch of SACKs lifts over C: a
/// sample that waited behind one message counted too. The run is long, so
/// that W-stale's probes (every 45 s) give it four.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn a_true_plateau_beside_a_stream_reads_the_link() {
    let r = measured(Cell {
        name: "a true plateau beside a stream reads the link, 4 Mbit/s, 150 ms",
        rtt: Duration::from_millis(150),
        run_for: secs(200),
        ..Cell::relay("")
    })
    .await;
    no_plateau_under_the_link(&r);
}

/// FR-148 D97 (red first) — as [`a_true_plateau_beside_a_stream_reads_the_link`],
/// on a path that spreads 2 ms each way, as a field path does: N is over a
/// message (3.4 to 4.1 ms here), so the slack is N's and the estimate is not
/// read, and still no sample need come within it for two judgements.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn a_true_plateau_beside_a_stream_reads_the_link_on_a_spread_path() {
    let r = measured(Cell {
        name: "a true plateau beside a stream reads the link, 4 Mbit/s, 150 ms, 2 ms of spread each way",
        shape: Shape::Spread {
            bps: 4_000_000,
            jitter: Duration::from_millis(2),
        },
        rtt: Duration::from_millis(150),
        run_for: secs(200),
        ..Cell::relay("")
    })
    .await;
    no_plateau_under_the_link(&r);
}

/// FR-148 D96 on a link where the path's noise, N, is over one message, so
/// the probe's slack is N's and not a message's. The relay at a 6 Mbit/s
/// ceiling, which the encoder pins: the stream stands at 0.77 C, and W-rate's
/// top at the relay's learned most, 8 Mbit/s (`relay_max_hi_bps`), over C
/// (7.82 Mbit/s of payload), so the padding budget plans pipes past the link
/// ([`padding_budget`]), and the probe needs about 1.8 Mbit/s of padding to
/// fill it, a fraction of its budget. (Under the relay's own 3 Mbit/s cap,
/// W-rate's top is 6 Mbit/s, under C: every probe there ends on its budget
/// or its deadline.) A pipe past C offers what the link cannot carry: a
/// queue stands and grows by the excess each round, and the samples rise
/// over any slack.
///
/// It asserts what D96 keeps. (a) No probe plateaued under the link
/// ([`no_plateau_under_the_link`]): a slack of one message under the path's
/// noise reads a sample that never waited at the bottleneck as a queue, and
/// the probe stops on a plateau after a round or two, well under C; D96's
/// slack takes the noise read at rest, so the samples' spread alone never
/// reads as one. (b) The run read the link: a probe stopped on `plateau`
/// with its high edge, the pipe's offer, 0.95 C or over, or ended with its
/// low edge, the link's delivery, 0.95 C or over. A budget end with its low
/// edge there reads the link as a plateau does: the low edge stands within
/// 1.15x of W-rate's top, so the scheduler wants no probe after it either.
/// At a relay least a probe here ends on its budget with a floor that
/// spreads around (b)'s bar, about one run in six under it by less than
/// 0.1 % of C, and O35 and P3-4 own the climb's reach (FR-148 D97).
///
/// D96's cost is printed, not asserted: with N's slack over a message's, a
/// plateau takes about two more rounds, and a probe can spend its padding
/// budget first and end on `budget` at the link, its low edge near C and
/// no high edge. Each probe printed: its stop; the time from its first
/// padding write to its last; its rounds; its low and high edges against C;
/// N and one message at its start; and the frames' delay in its span,
/// against the bar of [`a_frames_delay_during_a_probe`], which it does not
/// assert either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn a_probe_beside_a_stream_near_c_reads_the_link() {
    let r = measured(Cell {
        name: "a probe reads the link, 8 Mbit/s, the stream near C",
        shape: Shape::Plain { bps: 8_000_000 },
        ceiling: 6_000_000,
        ..Cell::relay("")
    })
    .await;
    let c = r.cell.shape.payload_bps();
    let least = r.least().expect("the least");
    let grain = 2 * r.step().unwrap_or(POLL);
    let bar = least + NO_QUEUE + r.cell.shape.packet_time() + grain;
    let delays = r.frame_delays(least);
    let spans = r.span_times();
    let ran = r.ran();
    let mut at_the_link = 0;
    let mut read_the_link = 0;
    let mut since = Duration::ZERO;
    for (i, l) in ran.iter().enumerate() {
        // Its span: the last to start after the line before and before its
        // own (a line is said once the sampler folded the reading).
        let span = spans
            .iter()
            .copied()
            .rfind(|&(s, _)| s >= since && s <= l.t);
        since = l.t;
        let writes: Vec<Duration> = span.map_or(Vec::new(), |(s, e)| {
            r.writes
                .iter()
                .map(|&w| r.at(w))
                .filter(|&w| w >= s && w <= e)
                .collect()
        });
        let wrote = match (writes.first(), writes.last()) {
            (Some(&first), Some(&last)) => format!("{:.0} ms", msf(last - first)),
            _ => "none".to_owned(),
        };
        let mut frames: Vec<Duration> = span.map_or(Vec::new(), |(s, e)| {
            delays
                .iter()
                .filter(|d| d.inside && d.t >= s && d.t <= e)
                .map(|d| d.delay)
                .collect()
        });
        frames.sort();
        let high = l.get("high_bps").parse::<u64>().ok();
        let start = l.num("start_bps");
        let message = (start > 0)
            .then(|| Duration::from_micros(r.msg * 8 * 1_000_000 / start))
            .map_or(f64::NAN, msf);
        let noise = l.get("noise");
        println!(
            "probe {i} at {:.1}s: wants={} stop={} wrote for {wrote} (rounds {}, took {} ms) \
             low {:.3} C high {} | noise {} ms, one message at the start {message:.3} ms | \
             frames in its span: n {} p90 {:.1} max {:.1} ms (bar {:.1}, {} over)",
            l.t.as_secs_f64(),
            l.get("wants"),
            l.get("stop"),
            l.num("rounds"),
            l.num("duration_ms"),
            l.num("low_bps") as f64 / c as f64,
            high.map_or("none".to_owned(), |h| format!(
                "{:.3} C",
                h as f64 / c as f64
            )),
            if noise.is_empty() { "-" } else { noise },
            frames.len(),
            frames
                .get(frames.len() * 9 / 10)
                .copied()
                .map_or(f64::NAN, msf),
            frames.last().copied().map_or(f64::NAN, msf),
            msf(bar),
            frames.iter().filter(|&&d| d > bar).count(),
        );
        let plateau = l.get("stop") == "plateau" && high.is_some_and(|h| h * 100 >= c * 95);
        if plateau {
            at_the_link += 1;
        }
        if plateau || l.num("low_bps") * 100 >= c * 95 {
            read_the_link += 1;
        }
    }
    let mut inside: Vec<Duration> = delays
        .iter()
        .filter(|d| d.inside)
        .map(|d| d.delay)
        .collect();
    inside.sort();
    println!(
        "frames in spans: n {} max {:.1} ms; bar {:.1} ms (least {:.1}); probes plateaued at the link: {at_the_link} of {}; \
         probes that read the link (a plateau at it, or the low edge 0.95 C or over): {read_the_link} of {}",
        inside.len(),
        inside.last().copied().map_or(f64::NAN, msf),
        msf(bar),
        msf(least),
        ran.len(),
        ran.len(),
    );
    no_plateau_under_the_link(&r);
    assert!(read_the_link > 0, "no probe read the link");
}

/// A frame's delay during a probe at most the least plus 10 ms plus one
/// message (the design's §2.2: a frame written during a probe waits behind
/// one padding message at most, and behind the standing queue the delay
/// stop keeps near 10 ms over the least). Each frame written inside a span,
/// from its write into SCTP to the SACK that covered the last of its chunks
/// reaching the agent, less its own chunks' link time ahead of its last,
/// against the session's least, 10 ms, one packet on the link, and the probe
/// task's two steps. Its dates are its own chunks' (R7,
/// [`a_frame_is_dated_from_its_own_chunks`]), and each frame printed shows
/// its trip's parts off the link.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn a_frames_delay_during_a_probe() {
    let r = measured(Cell {
        run_for: secs(60),
        ..Cell::relay("a frame's delay during a probe")
    })
    .await;
    let least = r.least().expect("the least");
    let grain = 2 * r.step().unwrap_or(POLL);
    let bar = least + NO_QUEUE + r.cell.shape.packet_time() + grain;
    let all = r.frame_delays(least);
    let sorted = |keep: fn(&Delay) -> bool, of: fn(&Delay) -> Duration| {
        let mut v: Vec<Duration> = all.iter().filter(|d| keep(d)).map(of).collect();
        v.sort();
        v
    };
    let show = |v: &[Duration]| {
        let at = |p: usize| v.get(v.len() * p / 100).copied().map_or(f64::NAN, msf);
        format!(
            "n {} p50 {:.1} p90 {:.1} max {:.1}",
            v.len(),
            at(50),
            at(90),
            v.last().copied().map_or(f64::NAN, msf)
        )
    };
    let inside = sorted(|d| d.inside, |d| d.delay);
    let padding = sorted(|d| d.padding, |d| d.delay);
    let outside = sorted(|d| !d.inside, |d| d.delay);
    println!(
        "a frame's delay ms (its write to the SACK that covered the last of its chunks, less its own chunks ahead of its last):\n  \
         in spans {}\n  in the padding {}\n  outside {}\n  \
         its pending wait ms: in spans {}; outside {}\n  \
         bar {:.1} ms (least {:.1}, 10 ms, packet {:.2}, grain {:.1}); over the bar: {} in spans, {} in the padding, {} outside",
        show(&inside),
        show(&padding),
        show(&outside),
        show(&sorted(|d| d.inside, |d| d.wait)),
        show(&sorted(|d| !d.inside, |d| d.wait)),
        msf(bar),
        msf(least),
        msf(r.cell.shape.packet_time()),
        msf(grain),
        inside.iter().filter(|&&d| d > bar).count(),
        padding.iter().filter(|&&d| d > bar).count(),
        outside.iter().filter(|&&d| d > bar).count(),
    );
    let mut worst: Vec<&Delay> = all.iter().collect();
    worst.sort_by_key(|d| std::cmp::Reverse(d.delay));
    for d in worst
        .iter()
        .filter(|d| d.inside)
        .take(8)
        .chain(worst.iter().filter(|d| !d.inside).take(4))
    {
        let parts = d
            .parts
            .map_or("; its trip's parts not read".to_owned(), |p| {
                format!(
                    "; last chunk queued {:.2} wire {:.2} out {:.2} receiver {:.2} back {:.2}{}",
                    msf(p.queued),
                    msf(p.wire),
                    msf(p.out),
                    msf(p.receiver),
                    msf(p.back),
                    if p.in_order {
                        ""
                    } else {
                        " (covered last: not its last)"
                    },
                )
            });
        println!(
            "  {:6.2}s {} {:6} B: channel {:5.1} pending {:5.1} ack {:5.1} delay {:5.1} ms{parts}",
            d.t.as_secs_f64(),
            if d.padding {
                "padding"
            } else if d.inside {
                "span   "
            } else {
                "outside"
            },
            d.len,
            msf(d.channel),
            msf(d.wait),
            msf(d.ack),
            msf(d.delay),
        );
    }
    assert!(!inside.is_empty(), "frames inside a probe's span");
    let worst = *inside.last().unwrap();
    assert!(worst <= bar, "a frame's delay {worst:?} over {bar:?}");
}

/// R7, the instrument: a frame is dated from its own chunks. Its write into
/// SCTP; `left`, its last chunk's first transmission onto the link; and
/// `acked`, the SACK that covered the last of its chunks, cumulatively or in
/// a gap block, as the agent was handed it. On the 4 Mbit/s relay with no
/// probe, the pump at its 3 Mbit/s cap (a link with room): every frame
/// written before the run's last 2 s is dated; every frame reads
/// written ≤ left ≤ acked, and acked − left at least the round-trip floor,
/// the least sample delay less one message on the link; and from 5 s on,
/// past the association's slow start, nothing holds a frame 1 ms or more on
/// its way to the link: its first chunk leaves within 1 ms of its write, none
/// of its chunks waits 1 ms or more behind the one before it, and its last
/// leaves before its own chunks ahead of it could cross the link. The
/// congestion window, the receive window, the pacer on this link, and a
/// write loop not woken each hold a frame's start or a gap between its
/// chunks. A frame whose last chunk still leaves 1 ms or more after its
/// write is counted and named: the association's write loop puts its
/// packets on the link one at a time, each marshalled on a blocking thread
/// and then sent (vendored `association/mod.rs`, the write loop).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn a_frame_is_dated_from_its_own_chunks() {
    const WARM: Duration = Duration::from_secs(5);
    const HELD: Duration = Duration::from_millis(1);
    let r = measured(Cell {
        probes: Probes::Off,
        run_for: secs(30),
        ..Cell::relay("a frame dated from its own chunks, no probe")
    })
    .await;
    let least = r.least_sample.expect("an acknowledgement delay");
    let floor = least.saturating_sub(r.cell.shape.packet_time());
    let last = r.cell.run_for.saturating_sub(secs(2));
    let (mut dated, mut undated) = (0, 0);
    let (mut order, mut short) = (Vec::new(), Vec::new());
    let (mut held, mut paced) = (Vec::new(), Vec::new());
    let (mut pending, mut early, mut trip) = (Vec::new(), Vec::new(), Vec::new());
    let (mut start, mut gaps) = (Vec::new(), Vec::new());
    for f in &r.frames {
        let Some(w) = f.written else { continue };
        let t = r.at(w);
        let (Some(l), Some(a)) = (f.left, f.acked) else {
            if t < last {
                undated += 1;
            }
            continue;
        };
        dated += 1;
        if !(w <= l && l <= a) {
            order.push(t);
        }
        let ack = a.saturating_duration_since(l);
        trip.push(ack);
        if ack < floor {
            short.push((t, ack));
        }
        let wait = l.saturating_duration_since(w);
        if t < WARM {
            early.push(wait);
            continue;
        }
        pending.push(wait);
        // What held it, read off the link: a wait before its first chunk
        // left, or between two of its chunks; else its own packets ahead of
        // its last, one at a time.
        let first = f.first_out.map(|s| s.saturating_duration_since(w));
        start.extend(first);
        gaps.extend(f.gap);
        if first.is_none_or(|s| s >= HELD)
            || f.gap.is_none_or(|g| g >= HELD)
            || (wait >= HELD && wait >= r.own_ahead(f.len))
        {
            held.push((t, wait));
        } else if wait >= HELD {
            paced.push((t, wait));
        }
    }
    let show = |v: &mut Vec<Duration>| {
        v.sort();
        let at = |p: usize| v.get(v.len() * p / 100).copied().map_or(f64::NAN, msf);
        format!(
            "n {} min {:.3} p50 {:.3} p90 {:.3} p99 {:.3} max {:.3}",
            v.len(),
            v.first().copied().map_or(f64::NAN, msf),
            at(50),
            at(90),
            at(99),
            v.last().copied().map_or(f64::NAN, msf)
        )
    };
    let listed = |v: &[(Duration, Duration)]| {
        v.iter()
            .take(12)
            .map(|(t, d)| format!("{:.3}s {:.3} ms", t.as_secs_f64(), msf(*d)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!(
        "the instrument: {dated} frames dated, {undated} written before {:.0} s undated\n  \
         written <= left <= acked: {} out of order {:?}\n  \
         acked - left ms {} against the floor {:.3} (least {:.3} less a message {:.3}): {} under: {}\n  \
         pending ms from {:.0} s: {}\n  \
         its write to its first chunk out ms: {}; the longest wait between two of its chunks ms: {}\n  \
         held {:.0} ms or more before its first chunk or between two, or past its own chunks ahead: {}: {}\n  \
         its last chunk out {:.0} ms or more after its write, only the write loop's pace over its own packets: {}: {}\n  \
         pending ms before it: {}",
        last.as_secs_f64(),
        order.len(),
        order
            .iter()
            .take(12)
            .map(|t| t.as_secs_f64())
            .collect::<Vec<_>>(),
        show(&mut trip),
        msf(floor),
        msf(least),
        msf(r.cell.shape.packet_time()),
        short.len(),
        listed(&short),
        WARM.as_secs_f64(),
        show(&mut pending),
        show(&mut start),
        show(&mut gaps),
        msf(HELD),
        held.len(),
        listed(&held),
        msf(HELD),
        paced.len(),
        listed(&paced),
        show(&mut early),
    );
    assert!(dated > 0 && undated == 0, "{undated} frames undated");
    assert!(order.is_empty(), "{} frames out of order", order.len());
    assert!(short.is_empty(), "{} frames under the floor", short.len());
    assert!(
        held.is_empty(),
        "{} frames held {HELD:?} or more",
        held.len()
    );
}

/// E3 with the pump in the loop: the budget `on` on a 4 Mbit/s relay, under
/// `session` and under `open` (no probe after the open, and the VP9-444 pump
/// runs no train): the AIMD's decreases, the holds and the holds heard,
/// inside a probe's span and outside. The lending rule: no hold inside a
/// span is heard.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn e3_aimd_decreases_with_the_pump_in_the_loop() {
    let on = |name: &'static str, probes: Probes| Cell {
        budget: Budget::On,
        probes,
        run_for: secs(60),
        ..Cell::relay(name)
    };
    let session = measured(on("E3, budget on, session", Probes::Session)).await;
    let open = measured(on("E3, budget on, open", Probes::Open)).await;
    let p = &session.pumped;
    println!(
        "E3: AIMD decreases session {} (in spans {}), open {}; holds in spans {} heard {}; outside {} heard {}",
        p.dec_in + p.dec_out,
        p.dec_in,
        open.pumped.dec_in + open.pumped.dec_out,
        p.held_in,
        p.heard_in,
        p.held_out,
        p.heard_out,
    );
    assert!(!session.ran().is_empty(), "a probe ran under `on`");
    assert_eq!(p.heard_in, 0, "no hold inside a span is heard");
}
