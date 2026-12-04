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
use crate::media_delivery::shaped_link::{self, OpenPath, Outages, ShapedConn};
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
/// The link's packet: 1,228 bytes, 1,200 of them payload (D42).
const PAYLOAD: u64 = 1_200;
const PACKET: u64 = 1_228;
/// The watcher's step, and how often it keeps the acknowledged count.
const POLL: Duration = Duration::from_millis(1);
const ACKED_EVERY: Duration = Duration::from_millis(100);
/// The pump's skip: the gate again 2 ms later (`peer.rs`).
const RETRY: Duration = Duration::from_millis(2);
/// The link in every cell: 80 ms, a 1 s queue at each end (O32's shape).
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
}

impl Shape {
    fn ends(self, t0: Clock) -> (ShapedConn, ShapedConn) {
        match self {
            Shape::Plain { bps } => shaped_link::shaped(bps, RTT / 2, QUEUE),
            Shape::Stepped { bps, at, to } => {
                let (agent, viewer) = shaped_link::shaped(bps, RTT / 2, QUEUE);
                (agent.with_step(t0 + at, to), viewer)
            }
            Shape::Outage { bps, at, len } => {
                shaped_link::shaped_outaged(bps, RTT / 2, QUEUE, Outages { t0, every: at, len })
            }
        }
    }

    fn bps(self) -> u64 {
        let (Shape::Plain { bps } | Shape::Stepped { bps, .. } | Shape::Outage { bps, .. }) = self;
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
    /// Its last byte's place on the association's axis once written, and
    /// when.
    end: Option<u64>,
    written: Option<Clock>,
    /// When its last byte left SCTP's pending queue, and when it was
    /// acknowledged, to the watcher's step.
    left: Option<Clock>,
    acked: Option<Clock>,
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
                    end: None,
                    written: None,
                    left: None,
                    acked: None,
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
            let beat = Beat {
                t: at.saturating_duration_since(rig.t0),
                applied: governor.applied_bps(),
                low: bps(view.model_low),
                high: bps(view.model_high),
                floor: bps(view.model_floor),
                terms: rig.state.terms(),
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
/// its bytes the pump's own until SCTP takes them; after the last, the place
/// of its last byte.
async fn send(
    rig: Arc<Rig>,
    video: Arc<Stream>,
    mut rx: mpsc::Receiver<(usize, Bytes)>,
    clock: DeliveryClock,
    gauges: GaugeReader,
    count: PumpCount,
) {
    while let Some((i, wire)) = rx.recv().await {
        let mut unsent = count.unsent(wire.len());
        let mut off = 0;
        while off < wire.len() {
            let end = (off + SLICE).min(wire.len());
            if video.write(&wire.slice(off..end)).await.is_err() {
                return;
            }
            unsent.sent(end - off);
            off = end;
        }
        let g = gauges.peek();
        let end = clock
            .read()
            .acked_bytes
            .saturating_add(g.inflight_bytes)
            .saturating_add(g.pending_bytes);
        let mut list = rig.frames.lock().unwrap();
        list[i].end = Some(end);
        list[i].written = Some(Clock::now());
    }
}

/// The watcher, a step each [`POLL`]: when each frame's last byte left the
/// pending queue and was acknowledged, each probe's span, and the
/// acknowledged count.
async fn watch(rig: Arc<Rig>, clock: DeliveryClock, gauges: GaugeReader) {
    let mut unacked = 0;
    let mut kept: Option<Clock> = None;
    while !rig.stop.load(Ordering::SeqCst) {
        let now = Clock::now();
        let acked = clock.read().acked_bytes;
        let sent = acked.saturating_add(gauges.peek().inflight_bytes);
        {
            let mut list = rig.frames.lock().unwrap();
            while list.get(unacked).is_some_and(|f| f.acked.is_some()) {
                unacked += 1;
            }
            for f in list[unacked..].iter_mut() {
                let Some(end) = f.end else { break };
                if f.left.is_none() && sent >= end {
                    f.left = Some(now);
                }
                if f.acked.is_none() && acked >= end {
                    f.acked = Some(now);
                }
            }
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
            "{:6.1}s ran  wants={} stop={} start={:.3} target={:.3} low={:.3} high={} moved={} \
             lent={:.3} written={} wire={} rounds={} ms={} interval_s={}",
            self.t.as_secs_f64(),
            self.get("wants"),
            self.get("stop"),
            mbps(self.num("start_bps")),
            mbps(self.num("target_bps")),
            mbps(self.num("low_bps")),
            high.map_or("none".to_owned(), |h| format!("{h:.3}")),
            self.get("moved"),
            mbps(self.num("lent_bps")),
            self.num("written"),
            self.num("wire_bytes"),
            self.num("rounds"),
            self.num("duration_ms"),
            self.get("interval_s"),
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
    /// Its wait in the send channel; its last byte's wait in the pending
    /// queue, and from leaving it to its acknowledgement.
    channel: Duration,
    wait: Duration,
    ack: Duration,
    /// From its write to its last byte's acknowledgement, less its own
    /// chunks' link time ahead of its last ([`Run::own_ahead`]): what the
    /// least round trip, a standing queue and a padding message ahead of it
    /// add up to.
    delay: Duration,
    /// Written inside a probe's span, and inside the span's padding.
    inside: bool,
    padding: bool,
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
            "cell {}: link {:.2} Mbit/s ({:.3} payload) {:?}, constrained {}, ceiling {}, budget {:?}, probes {:?}, end {:?}\n",
            c.name,
            mbps(c.shape.bps()),
            mbps(c.shape.payload_bps()),
            c.shape,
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
        for (i, (a, b)) in self.span_times().iter().enumerate() {
            s += &format!(
                "  span {i}: {:.2}s to {:.2}s\n",
                a.as_secs_f64(),
                b.as_secs_f64()
            );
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
    let (a, b) = cell.shape.ends(t0);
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
        .open_stream(2, PayloadProtocolIdentifier::Binary)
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
        agent.delivery_clock(),
        agent.gauges(),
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
    let frames = rig.frames.lock().unwrap().clone();
    let writes = rig.writes.lock().unwrap().clone();
    let spans = rig.spans.lock().unwrap().clone();
    let acked = rig.acked.lock().unwrap().clone();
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

/// No probe while still or stalled, or after a viewer's ask: an outage of
/// 1.5 s at 30 s and 60 s (the budget's still span, then its quiet), and the
/// viewer's key-frame asks at 42 s and 47 s. No span starts from half a
/// second into an outage to 9 s after it, or from 1 s after an ask to 10 s
/// after it; the skip lines there name the term.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
async fn no_probe_while_still_or_stalled_or_after_an_ask() {
    const ASKS: &[Duration] = &[Duration::from_secs(42), Duration::from_secs(47)];
    let len = Duration::from_millis(1_500);
    let r = measured(Cell {
        name: "still, stalled, a viewer's ask",
        shape: Shape::Outage {
            bps: 4_000_000,
            at: secs(30),
            len,
        },
        asks: ASKS,
        run_for: secs(75),
        ..Cell::relay("")
    })
    .await;
    let mut windows: Vec<(&str, Duration, Duration)> = [30, 60]
        .iter()
        .map(|&o| {
            (
                "stall",
                secs(o) + Duration::from_millis(500),
                secs(o) + len + secs(9),
            )
        })
        .collect();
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

/// A frame's delay during a probe at most the least plus 10 ms plus one
/// message (the design's §2.2: a frame written during a probe waits behind
/// one padding message at most, and behind the standing queue the delay
/// stop keeps near 10 ms over the least). Each frame written inside a span,
/// from its write into SCTP to its last byte's acknowledgement, less its own
/// chunks' link time ahead of its last, against the session's least, 10 ms,
/// one packet on the link, and the probe task's two steps.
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
        "a frame's delay ms (its write to its last byte's acknowledgement, less its own chunks ahead of its last):\n  \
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
        println!(
            "  {:6.2}s {} {:6} B: channel {:5.1} pending {:5.1} ack {:5.1} delay {:5.1} ms",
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
