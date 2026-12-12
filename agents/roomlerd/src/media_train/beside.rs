// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-148 P3-2 (D94): the open-time train's machine, run beside a running
//! stream. Nothing calls it yet: P3-3's scheduler starts it on the
//! data-channel pumps.
//!
//! At the open the train has the association to itself: it writes the window
//! and one message more, and counts what it wrote as all there is. Beside a
//! stream it is not alone. [`Beside`] drives the same machine, its samples,
//! rounds, runs and dispersion ([`Train`]'s own helpers), through a step of its
//! own, which changes five things (P3's design, §2.4):
//! - It starts from the stream, not from the window ([`Given`]): its pace
//!   from the in-flight budget's rate, its pipe from what the stream
//!   delivered over the acknowledgement clock's newest window.
//! - It counts the association's bytes, acknowledged, in flight and pending,
//!   the stream's and its own together. It writes padding only to top a
//!   round's offered bytes up to the round's target, so the stream's bytes
//!   count first, and a round whose stream bytes alone pass the target writes
//!   no padding and is judged all the same.
//! - FR-148 D95 (R1′, R1″, R1‴): what it keeps in flight follows what the
//!   link was shown to carry ([`Beside::pipe`]). Each sample proves J, what
//!   its packet left in flight less two messages, carried in the time it
//!   stood and the path's noise (D97), both halves read by the association
//!   at the packet's departure, and the pipe grows to F times J and a
//!   message, F the least and [`STANDING`] over that time
//!   ([`Beside::judge`]); the pipe starts at the same rule applied to what
//!   the stream delivered over the acknowledgement clock's newest window
//!   ([`start_pipe`]); samples over the slack of packets within the pipe
//!   judge it full, and two full judgements in a row, with two closed rounds
//!   whose delivery stopped growing while the probe offered what it had
//!   delivered (D97's full-pipe rule), are the plateau. So a frame waits
//!   behind the probe for [`STANDING`],
//!   a message's serialisation and the one padding message ahead of it at
//!   most, by construction, in every round and at every round trip, before
//!   any stop fires.
//! - Its target, the padding's pace, grows by a quarter a round at most, from
//!   what the association offered over the two rounds before (D43's gentler
//!   growth), so that the pipe, and not the pace, holds the writer wherever
//!   the path has room.
//! - It judges rounds against the session's least acknowledgement delay from
//!   the first round ([`Given::least`]): O29's case, a stall before the first
//!   SACK inflating the least, does not arise. The delay stop stays as the
//!   open train's, the safety stop: under the pipe the probe's own queue
//!   cannot reach it, so a stand there is the link moving under the probe.
//! - The stream is variable. The in-flight cap leaves room above the pipe for
//!   the stream's next frame ([`Seen::frame`]); padding goes only into an
//!   empty pending queue, a message a step, so a frame written during a probe
//!   waits behind one padding message at most; and an event the writer saw
//!   ([`Events`]) stops the probe at its next step.
//!
//! It never restores the window: the restore needs nothing pending and
//! nothing in flight, which a running stream never gives. Its [`Exit`] lowers
//! the window toward the snapshot its first write took, never below what is
//! in flight nor one MTU, and turns the pacer off on every path; where fast
//! recovery refuses the lowering, it tries again at each step until recovery
//! has ended (D94's E2).
//!
//! The open-time train is untouched: [`Train::step`], its helpers and every
//! constant it reads are as they were, and this module only calls the
//! helpers. The mode never engages the train's cap on trial or its claims
//! (`Train::judge`): beside a stream the cap is the pipe's from the first
//! step, so no round is held at a cap and `close_round` judges delay alone;
//! its plateau, the open train's 10 % rule, never fires here, and the pipe's
//! own judgement ends a probe on `plateau` instead.

use std::time::Duration;

use webrtc::sctp::association::delivery::Delivery;
use webrtc::sctp::association::gauges::{AckSample, Gauges};
use webrtc::sctp::association::pacer::WHOLE;
use webrtc::sctp::association::windows::{Lowered, RestoreRefusal, Windows};

use super::{
    BUDGET, CAP_FLOOR_MESSAGES, DEADLINE, DEADLINE_LEAD, DELAYED_ACK, EARLY_SPAN, PLATEAU_ROUNDS,
    Pace, Pacing, QUEUE_FLOOR, ROUND_SAMPLES, Round, SACK_PACKETS, STANDING, Start, Stop, Train,
    Unit, bytes_in, rate, time_of, wire_bytes,
};

/// A round's target over the round before's, at most: five quarters (D43's
/// gentler growth, P3's design §2.4). F, the pipe's growth over a judged
/// sample's proof, is never more ([`factor_of`]).
const GROWTH: (u64, u64) = (5, 4);

/// FR-148 D97 — the closed rounds in a row that show the link full: rounds
/// whose delivery did not grow as the pipe let it while the rounds it
/// answers offered the delivery at the last growth, within the grain, so the
/// probe was not short of offer (BBR's full-pipe rule: its app-limited
/// rounds count for nothing; [`Beside::note_round`]). A plateau's high edge
/// needs them as well as [`PLATEAU_ROUNDS`] full judgements
/// ([`Beside::judge`]): a frame's packets queue behind their own frame, and
/// two judgements of them read full while the link idles between frames.
/// Replayed offline on 79 probes traced on the harness, 69 of them
/// plateaus: 59 at the link (high 0.95 C or over), and 10 under it (high
/// 0.83 to 0.94 C, in their first three rounds, the link 78 to 83 % busy).
/// At 2 the rule refuses all 10; of the 59, 4 reach theirs at their own
/// round and the rest 2.2 rounds later on average, 4.0 at most (a bootstrap
/// over the traced rounds near the link), none past the deadline; it shows
/// the link full in 0 of 85 rounds with room (delivery under 0.90 C) at
/// 150 ms and 4 Mbit/s, 2 of 99 at 80 ms and 2 of 68 at 8 Mbit/s, none of
/// them with two full judgements standing, so none ends a probe under the
/// link. At 3: all 10 refused, 1 of the 59 at its round and the rest 3.6
/// rounds later, 0.7 of a probe past the deadline. At 1: 22 of the 59 at
/// their round, but 2 of 85, 3 of 99 and 14 of 68 rounds with room shown
/// full.
const FULL_ROUNDS: u32 = 2;

/// FR-148 D97 (R14) — the full-pipe rule's grain, g, as `(numerator,
/// denominator)`: 3 %, 2.5 times the noise, at the link, of the delivery
/// the rule reads, over a closed round and the one before it. Its p90 on the
/// harness, against the link's own payload rate over the window the
/// round's acknowledged packets crossed it, in rounds whose link was busy
/// 95 % of that window or more: 1.20 % (94 rounds: 0.78 % at 150 ms,
/// 0.55 % on the spread path, 1.82 % at 80 ms, 1.25 % at 8 Mbit/s). The
/// least of three figures: a round's own delivery reads 2.67 %, and a
/// least-squares slope over its steps 1.57 % (27.9 % at most). Near the
/// link the pipe grows F_max = (least + [`STANDING`])/(least + N) a round at
/// most, N the path's noise up to [`NOISE_CAP`], and a delivery the pipe
/// holds grows no faster: 4.5 % at 150 ms with N 3 ms, 3.2 % with N at the
/// cap, 4.0 % at 250 ms with no N and 2.7 % with N 3 ms. A fixed grain that
/// clears the noise of a round's own delivery is coarser than that growth
/// at one least or another, so the rule reads growth against the pipe's own
/// and the grain only where the pipe stopped. A delivery growing at F_max,
/// read with this figure's noise (at 250 ms scaled by the round's
/// acknowledgements, 0.63 of 150 ms's), makes two stalls in a row in none
/// of 100,000 growths on each of those four paths; with the slope's 3.9 %
/// in 1.6 % of them at 150 ms with N at the cap, and with a round's own
/// delivery and 6.7 % in 10 to 97 %.
const GRAIN: (u64, u64) = (103, 100);

/// FR-148 D98 — the least gap in the acknowledgement clock that opens a
/// window ([`Beside::gap`]): between two steps that took acknowledgements,
/// with bytes in flight. A gap that long or longer is a stall of the clock
/// rather than its own pace, and a sample whose packet was in flight across
/// it proves nothing: what the link delivered in it is still counted in
/// flight until the held SACKs come, so its J/s reads that over the link.
/// On the harness a whole-process stall of about 100 ms lifted J/s to 1.106
/// and 1.345 C, and the pipe with it.
const GAP_FLOOR: Duration = Duration::from_millis(40);

/// FR-148 D98 — the packets whose time at what the path was shown to deliver
/// (`shown`) a gap must pass as well ([`Beside::gap`]). A receiver may hold
/// a lone packet's SACK up to [`DELAYED_ACK`], so a sparse stream's clock
/// steps far apart at its own pace; 16 packets at `shown` keep such a pace
/// out of every window. At 0.4 and 1 Mbit/s that is 523 and 201 ms, longer
/// than a stall's gap there (130 and 93 ms on the model), where the probe's
/// budget ends it first and J stays under the link.
const GAP_PACKETS: u64 = 16;

/// The most pipes [`padding_budget`] plans: F's least above 1 passes any top
/// within them, or [`BUDGET`] is spent first.
const PLANNED_PIPES: u32 = 256;

/// The padding message a plan counts in ([`padding_budget`]), bytes: SCTP's
/// largest DATA payload in a 1,228-byte packet, the association's default,
/// before a probe reads its own from the gauges.
pub const PLAN_MESSAGE: u64 = 1_200;

/// The most the padding meter holds past the stream's next frame, in
/// messages ([`Beside::meter`]), and all it holds after a pause: one
/// message, and what the target carries between two steps where that is
/// less than a message. With one, a target that carries less than a message
/// a step loses what it carried in every step that could not write, and
/// pads at half its rate (the model at 8 Mbit/s and 80 ms read 0.87 of the
/// link on a floor).
pub const METER_MESSAGES: u64 = 2;

/// How long an [`Exit`] tries again a lowering that found the association's
/// lock held, a try a step, before it turns the pacer off all the same: the
/// open train's exit's bound (`media_probe::LOWER_WAIT`, ruling C4).
pub const LOCK_WAIT: Duration = Duration::from_millis(10);

/// FR-148 D94 E2 — how long an [`Exit`] tries again, a try a step, a lowering
/// that fast recovery refused. Recovery ends when the chunk it waits for is
/// acknowledged, and the next try then writes the lowering; a T3-rtx expiry
/// inside recovery leaves it in recovery until that chunk is acknowledged, so
/// the bound is twice D38's deadline, the open train's span.
pub const RECOVERY_WAIT: Duration = Duration::from_millis(2 * DEADLINE.as_millis() as u64);

/// What a probe beside a running stream starts from ([`Beside::new`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Given {
    /// The stream's rate, bits a second of SCTP payload: the in-flight
    /// budget's (`media_inflight::Budget::rate_bps`), which holds the most
    /// of the acknowledgement clock's figures over application-limited
    /// seconds, and in those seconds the opening rate at least, which no
    /// delivery showed. The first round's target, the padding's pace, is a
    /// quarter above it; neither the pipe, the slack's message
    /// ([`Beside::slack`], FR-148 D97) nor the low edge ([`Beside::low`])
    /// reads it ([`Given::delivered`]).
    pub rate_bps: u64,
    /// The session's least acknowledgement delay (`media_inflight::Budget::least`):
    /// every round is judged against it from the first, and a lower sample
    /// lowers it. Zero is none: the probe's own samples set it.
    pub least: Duration,
    /// The most the plan would use if the path carried it, bits a second of
    /// SCTP payload: the want's `top` (P3's design §2.1). The padding budget
    /// is what the pipes add above the stream's own until each is judged,
    /// over the judgements they take to reach it ([`padding_budget`]).
    pub top_bps: u64,
    /// FR-148 D95 (R1″) — what the stream itself delivered: the
    /// acknowledgement clock's newest figure
    /// (`media_inflight::Budget::newest`), B bytes acknowledged over the
    /// budget's last window W, a second or longer. The pipe starts from it
    /// ([`start_pipe`]), and the plan from the same pipe; a rate a hold or
    /// the opening keeps never enters the pipe. FR-148 D97: the slack's
    /// message is timed at its rate, less the same two messages, until a
    /// closed round shows more ([`Beside::slack`]).
    pub delivered: (u64, Duration),
    /// FR-148 D96 — the path's noise, N: what a sample that waited in no
    /// queue stands over the least on this path, the median over the
    /// session's last spans at rest of each span's least sample over the
    /// least (`media_probe::session::RestNoise`); `None` while too few were
    /// read. Read before the probe and fixed for its life, so its own
    /// samples never feed it. The slack takes it, up to [`NOISE_CAP`]
    /// ([`Beside::slack`]).
    pub noise: Option<Duration>,
}

/// The span a full judgement's samples stand over ([`Beside::judge`]): half
/// the least, and [`EARLY_SPAN`] at least. FR-148 D96: the path's noise
/// is read over spans of the same length (`media_probe::session::RestNoise`).
pub fn judged_span(least: Duration) -> Duration {
    (least / 2).max(EARLY_SPAN)
}

/// FR-148 D96 — the most of the path's noise the slack takes: half of
/// [`STANDING`]. A slack near STANDING would count a sample that stood a
/// queue as clean, and keep a plateau from ever being reached.
pub const NOISE_CAP: Duration = Duration::from_millis(STANDING.as_millis() as u64 / 2);

/// FR-148 D96 — the path's noise as a probe's line says it: `none` with
/// no N, `capped` where N passed [`NOISE_CAP`], and N in ms otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Noise {
    None,
    Capped,
    Within(Duration),
}

impl Noise {
    /// The word for a probe given `noise`.
    pub fn of(noise: Option<Duration>) -> Self {
        match noise {
            None => Noise::None,
            Some(n) if n > NOISE_CAP => Noise::Capped,
            Some(n) => Noise::Within(n),
        }
    }
}

impl std::fmt::Display for Noise {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Noise::None => f.write_str("none"),
            Noise::Capped => f.write_str("capped"),
            Noise::Within(n) => write!(f, "{:.3}", n.as_secs_f64() * 1_000.0),
        }
    }
}

/// An event that stops a probe beside a stream at its next step: the writer
/// saw it, and tells the step ([`Events`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The viewer asked for a key frame or set its struggling bit.
    Viewer,
    /// The carrier moved: the selected pair changed, the association is new,
    /// or the transport flipped. The probe's rounds ran on two paths, so its
    /// reading is void.
    Carrier,
    /// A key frame was handed to the writer, requested, or is due.
    KeyFrame,
    /// A frame of the stream found no room under the in-flight cap
    /// ([`Beside::fits`]): the pacer would hold it.
    NoRoom,
    /// `rc-probe` closed.
    Channel,
}

impl Event {
    /// The event as a log line names it.
    pub fn as_str(self) -> &'static str {
        match self {
            Event::Viewer => "viewer",
            Event::Carrier => "carrier",
            Event::KeyFrame => "key_frame",
            Event::NoRoom => "no_room",
            Event::Channel => "channel",
        }
    }
}

/// The events the writer saw since the last step. Any of them stops the
/// probe; its reading names the first in [`Events::first`]'s order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Events {
    pub viewer: bool,
    pub carrier: bool,
    pub key_frame: bool,
    pub no_room: bool,
    pub channel: bool,
}

impl Events {
    /// The event a reading names: a carrier move first, since it voids the
    /// reading whatever else happened; then the channel, the viewer, a key
    /// frame and a frame with no room.
    pub fn first(&self) -> Option<Event> {
        [
            (self.carrier, Event::Carrier),
            (self.channel, Event::Channel),
            (self.viewer, Event::Viewer),
            (self.key_frame, Event::KeyFrame),
            (self.no_room, Event::NoRoom),
        ]
        .into_iter()
        .find_map(|(seen, event)| seen.then_some(event))
    }
}

/// What the writer tells a probe beside a stream at each step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seen {
    /// The stream's next frame at its recent size, bytes: the room the
    /// in-flight cap leaves above the target's pipe.
    pub frame: u64,
    /// What happened since the last step.
    pub events: Events,
}

/// Why a probe beside a stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// One of the train's own stops.
    Stop(Stop),
    /// An event the writer saw.
    Event(Event),
}

impl Ended {
    /// Whether the path pushed back: only then is the low edge more than a
    /// floor.
    pub fn is_push_back(self) -> bool {
        matches!(self, Ended::Stop(stop) if stop.is_push_back())
    }

    /// The end as a log line names it.
    pub fn as_str(self) -> &'static str {
        match self {
            Ended::Stop(stop) => stop.as_str(),
            Ended::Event(event) => event.as_str(),
        }
    }
}

/// What a probe beside a stream read. Its rates count the association's
/// bytes, the stream's and the padding's together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probed {
    /// FR-148 D97 (R16) — the best proof the probe holds, at every end
    /// ([`Beside::low`]): the most of what a sample proved the link carries
    /// (D95's J over the time it stood and the path's noise) and what the
    /// path was shown to deliver (the stream over the clock's newest window,
    /// or a closed round over its span, each less two messages). Never a
    /// round's raw delivery, the open train's low edge (`Reading::low_bps`),
    /// which reads over the link.
    pub low_bps: u64,
    /// The offered rate of the round that pushed back with a standing queue
    /// and delivered less than it was offered; `None` otherwise, on a floor,
    /// and where it would be below the low edge (P-c). At `plateau`, the
    /// rate the full pipe offered over the least and the slack, which the
    /// link did not carry, the closed rounds having shown it full (FR-148
    /// D97, [`FULL_ROUNDS`]): the bracket is then about F wide.
    pub high_bps: Option<u64>,
    pub ended: Ended,
    /// The low edge is only a floor: every end but `delay`, `plateau` and
    /// `loss`.
    pub floor_only: bool,
    /// The carrier moved during the probe: nothing it read holds.
    pub void: bool,
    pub unit: Unit,
    /// Rounds closed.
    pub rounds: u32,
    /// The padding written, and the SCTP packets that carry it.
    pub padding_bytes: u64,
    pub wire_bytes: u64,
    /// The association's bytes offered from the probe's first step to its
    /// stop: written to it, the stream's and the padding.
    pub offered_bytes: u64,
    /// The rate it started from, and its last round's target.
    pub start_bps: u64,
    pub target_bps: u64,
    /// D95 — the rate of the pipe at the stop, over the least and
    /// [`STANDING`]; and the most a sample proved the link carries (`None`
    /// where no sample was).
    pub pipe_bps: u64,
    pub judged_bps: Option<u64>,
    /// The least acknowledgement delay its rounds were judged against: the
    /// session's, or a lower sample's.
    pub least: Duration,
    /// The largest least delay over `least` of any round it closed, or of the
    /// run of samples that stopped it. Under [`STANDING`] on a loss, no delay
    /// rose before it: a policer's signature, or a lossy carrier's.
    pub queue: Option<Duration>,
    /// The offered rate of the round that ended it: the closed round that
    /// pushed back, or the round in progress at the stop.
    pub round_offered_bps: u64,
    /// FR-148 P3-3 (R3) — at a `loss` end, the rate offered in the round
    /// that lost (`round_offered_bps`): a policer's high edge, the least that
    /// pushed back. `None` at every other end.
    pub lost_at_bps: Option<u64>,
    /// Fast retransmissions and T3-rtx expiries during the probe.
    pub fast_retransmits: u64,
    pub t3_expiries: u64,
    /// From the first step to the stop.
    pub duration: Duration,
    /// FR-148 D98 — the spacing of the probe's steps, each from the one
    /// before it: the median and the most. A coarse step reads here.
    pub step_p50: Duration,
    pub step_max: Duration,
    /// FR-148 D98 — the windows the acknowledgement clock's gaps opened
    /// ([`Beside::gap`]), and their length, overlaps counted once.
    pub windows: u32,
    pub windows_len: Duration,
    /// FR-148 D98 — the samples a window refused.
    pub refused: u32,
}

/// What the writer does after a step of a probe beside a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BesideStep {
    /// Write this many bytes of padding now, as one message of
    /// [`Beside::message_len`] bytes; 0 writes nothing.
    Write(u64),
    /// The probe is over: write nothing more, and run its [`Exit`]. Boxed:
    /// a reading is a few hundred bytes next to a count (clippy
    /// `large_enum_variant`).
    Stopped(Box<Probed>),
}

/// FR-148 P3-2 — the open-time train's machine, run beside a running stream.
/// The writer steps it every tick with the association's clock and gauges and
/// what it saw ([`Seen`]), writes the padding it answers on `rc-probe`, steers
/// the pacer to [`Beside::pace`] after every step, and at the stop hands the
/// pacer to an [`Exit`].
#[derive(Debug)]
pub struct Beside {
    /// The machine. Its `written` is the padding, and its `min` the least.
    train: Train,
    /// The rate it started from and the round's target, bytes a second.
    start_rate: u64,
    target: u64,
    /// The first round's target: no later target falls below it.
    first_target: u64,
    /// The padding budget, bytes ([`padding_budget`]).
    budget: u64,
    /// The association's bytes sent and offered, on the probe's axis, as the
    /// last step read them: neither ever falls. The axis counts from the
    /// bytes acknowledged at the first step, so what was in flight then sits
    /// at its start.
    sent: u64,
    offered: u64,
    /// What was offered at the first step, and when the round began.
    offered_at_start: u64,
    round_offered: u64,
    /// When the round before this one began, and what was offered and
    /// acknowledged then; `None` in the first round.
    last_round: Option<(Duration, u64, u64)>,
    /// The meter ([`Beside::meter`]): what the round's target has carried
    /// and the association was not yet offered, in millionths of a byte, as
    /// of `metered_at`, when the association had been offered
    /// `metered_offered`.
    credit: i128,
    metered_at: Duration,
    metered_offered: u64,
    /// The room the cap leaves for the stream's next frame, bytes.
    frame: u64,
    /// The largest round least delay over the least so far.
    queue: Option<Duration>,
    stopped: Option<Probed>,
    /// D95 — the pipe, bytes: what the padding keeps in flight within
    /// ([`Beside::pipe`]); and the most the samples proved the link carries,
    /// bytes a second: J, what a sample's packet left in flight less two
    /// messages, over the time it stood and the path's noise
    /// ([`Beside::judge`]).
    pipe: u64,
    judged: Option<u64>,
    /// The pipe's full judgement in progress: its samples over the slack so
    /// far and the step of its first; and its full judgements in a row.
    full: Option<(u32, Duration)>,
    fulls: u32,
    /// The plateau's high edge, bytes a second: the full pipe's offered rate
    /// ([`Beside::edge`]), where the pipe's judgement found the plateau. Its
    /// low edge is every end's ([`Beside::low`]).
    plateau: Option<u64>,
    /// The J and the F of the pipe's last growth: the pipe is a message and
    /// F times J.
    grown: Option<(u64, (u64, u64))>,
    /// FR-148 D96 — the path's noise it was given ([`Given::noise`]).
    noise: Option<Duration>,
    /// FR-148 D97 — the path's shown delivery, bytes a second: the most of
    /// what the stream delivered over the clock's newest window and what
    /// each closed round delivered over its own span, each less
    /// [`start_pipe`]'s two messages, so the link carries it (C ≥ it). The
    /// slack's message is timed at it ([`Beside::slack`]), and the low edge
    /// reads it ([`Beside::low`]); 0 where nothing was shown yet.
    shown: u64,
    /// FR-148 D97 — the full-pipe rule ([`Beside::note_round`]): the
    /// delivery over two rounds at the last growth, D (0 before the first
    /// reading); the pipes that reading answered, summed; the closed rounds
    /// since then that did not grow while the rounds they answer offered D;
    /// the pipe at the last two closes, the older first (the start's before
    /// any); and what the last closed round and the one before it offered,
    /// the offer the next reading answers.
    followed: u64,
    followed_pipes: u64,
    stalled: u32,
    closed_pipes: [u64; 2],
    round_offer: Option<u64>,
    /// FR-148 D98 — the windows the acknowledgement clock's gaps opened
    /// ([`Beside::gap`]), oldest first, overlapping ones merged: from the
    /// step that took acknowledgements before a gap to a least after the
    /// step that ended it. How many opened, and the samples they refused.
    windows: Vec<(Duration, Duration)>,
    opened: u32,
    refused: u32,
    /// FR-148 D98 — what stood in flight after the last step that took
    /// acknowledgements, or at the first step before any did.
    inflight_acked: u64,
    /// FR-148 D98 — the last step's time, and each step's spacing from the
    /// one before it, µs.
    last_step: Option<Duration>,
    spacing: Vec<u32>,
}

impl Beside {
    /// A probe whose padding messages each fill one DATA chunk of
    /// `max_payload` bytes (the gauges' `max_payload`), starting from `given`.
    pub fn new(max_payload: u32, given: Given) -> Self {
        let mut train = Train::new(max_payload);
        train.min = (given.least > Duration::ZERO).then_some(given.least);
        let least = train.min.unwrap_or(QUEUE_FLOOR);
        let round = given.least.max(QUEUE_FLOOR) + STANDING;
        // At least a message a round, so that a stream too thin to have a
        // rate still gives the target something to grow from.
        let start_rate = (given.rate_bps / 8).max(rate(train.msg, round));
        let first_target = grow(start_rate);
        let budget = padding_budget(given.delivered, given.top_bps / 8, given.least);
        // D95 (R1″): the start obeys D95's bound as every growth does, from
        // what the stream itself delivered over the clock's newest window.
        // The held rate stood a queue the link never carried: on the
        // harness's relay it read 0.95 and 0.99 of the link at 80 and 150 ms
        // where the stream delivered 0.77, and every frame over the bar fell
        // in a probe's first 130 ms, its pipe still the start's.
        let pipe = start_pipe(given.delivered, least, train.msg);
        // D97: what the stream delivered, less the same two messages, is a
        // rate the link was shown to carry (C ≥ it, [`start_pipe`]'s proof).
        let shown = rate(
            given.delivered.0.saturating_sub(2 * train.msg),
            given.delivered.1,
        );
        Self {
            train,
            start_rate,
            target: first_target,
            first_target,
            budget,
            sent: 0,
            offered: 0,
            offered_at_start: 0,
            round_offered: 0,
            last_round: None,
            credit: 0,
            metered_at: Duration::ZERO,
            metered_offered: 0,
            frame: 0,
            queue: None,
            stopped: None,
            pipe,
            judged: None,
            full: None,
            fulls: 0,
            plateau: None,
            grown: None,
            noise: given.noise,
            shown,
            followed: 0,
            followed_pipes: 0,
            stalled: 0,
            closed_pipes: [pipe; 2],
            round_offer: None,
            windows: Vec::new(),
            opened: 0,
            refused: 0,
            inflight_acked: 0,
            last_step: None,
            spacing: Vec::new(),
        }
    }

    /// The length of every padding message it asks for.
    pub fn message_len(&self) -> usize {
        self.train.message_len()
    }

    /// The round's target, bits a second.
    pub fn target_bps(&self) -> u64 {
        self.target * 8
    }

    /// The padding it may write in all, bytes.
    pub fn budget(&self) -> u64 {
        self.budget
    }

    /// How the association's pacer runs after this step: `None` once the
    /// probe stopped. Until then the whole window, and the in-flight cap
    /// ([`Beside::cap`]), which binds the stream's chunks as well as the
    /// padding's.
    pub fn pace(&self) -> Option<Pace> {
        if self.stopped.is_some() {
            return None;
        }
        Some(Pace {
            share: WHOLE,
            cap: Some(self.cap()),
        })
    }

    /// The in-flight cap: the pipe ([`Beside::pipe`]), and room above it for
    /// the stream's next frame at the size the last step was told and for
    /// the acknowledgement clock's grain. The receiver acknowledges every
    /// second packet, and a frame's odd last one when the next frame's first
    /// comes, so what the stream has in flight when a frame is written
    /// stands up to [`SACK_PACKETS`] messages over where the padding left
    /// it, and those bytes wait in no queue. Under D95 the pipe holds the
    /// writer, so what is in flight stands at the pipe when a frame comes:
    /// with the frame's room alone, the model at 4 Mbit/s and 250 ms held a
    /// frame's last message under the cap and ended on `no_room` 170 ms in,
    /// before its first sample.
    pub fn cap(&self) -> u64 {
        self.pipe()
            .saturating_add(self.frame)
            .saturating_add(SACK_PACKETS * self.train.msg)
    }

    /// FR-148 P3-3 (R4) — the association's acknowledged bytes once all it
    /// was offered up to the probe's last step is acknowledged, its padding
    /// among them: its span ends there. `None` before its first step.
    pub fn written_through(&self) -> Option<u64> {
        let start = self.train.start?;
        Some(start.acked.saturating_add(self.offered))
    }

    /// Whether a frame of `len` bytes, written with `inflight` bytes in
    /// flight, fits under the cap: one that does not is [`Event::NoRoom`].
    pub fn fits(&self, len: u64, inflight: u64) -> bool {
        self.stopped.is_some() || inflight.saturating_add(len) <= self.cap()
    }

    /// D95 — the pipe: what the padding keeps in flight within, never under
    /// [`CAP_FLOOR_MESSAGES`]. It starts at a message and F₀ times what the
    /// stream delivered over the least ([`start_pipe`]), and is never more
    /// than F times J and a message, J what a sample proved
    /// ([`Beside::judge`]): the same bound from the start on.
    fn pipe(&self) -> u64 {
        self.pipe
    }

    /// The rate a pipe of `bytes` carries over the least and [`STANDING`],
    /// bytes a second: the `pipe_bps` a reading reports.
    fn carried(&self, bytes: u64) -> u64 {
        rate(bytes, self.least() + STANDING)
    }

    /// The plateau's high edge for a full pipe of `bytes`, bytes a second:
    /// its offered rate over the least and the slack, the round trip its
    /// samples passed, so a rate the link did not carry. The low edge is
    /// the best proof the probe holds ([`Beside::low`]), a rate the link
    /// did.
    fn edge(&self, bytes: u64) -> u64 {
        rate(bytes, self.least() + self.slack())
    }

    /// FR-148 D97 (R16) — the low edge, bytes a second, at every end
    /// ([`Beside::end`]): the best proof the probe holds, the most of what a
    /// sample proved the link carries, J's best carried rate, J/(s + N)
    /// ([`Beside::judge`]), and what the path was shown to deliver, `shown`
    /// ([`Beside::slack`]): each a rate the link carried (C ≥ it), so their
    /// most is one. Neither falls, so the low edge only rises, and only by
    /// proof. Never `Train::best`, the best round's raw delivery: its bytes
    /// hold the message the bottleneck began before the round's first SACK
    /// and the one the receiver held at its last, so it is no proof either
    /// way. On the harness a budget end's low edge read it at 1.003 C under
    /// D96, over the link; near C, under D97 before this, at 0.943 to
    /// 0.966 C, where the same probes' J/(s + N) read 0.961 to 0.970 C. Nor
    /// the rate the probe started from, which no delivery showed
    /// ([`Given::rate_bps`]). 0 where nothing was shown and no sample came.
    fn low(&self) -> u64 {
        self.judged.unwrap_or(0).max(self.shown)
    }

    /// D95's slack, the plateau's: what a sample stands over the least with
    /// no queue. The sample is the second packet of a SACK's pair, and a
    /// pair written in one step reads the first's serialisation ahead of
    /// it, the one [`Train::standing`] counts at the train's estimate; here
    /// at the path's shown delivery (FR-148 D97). It judges nothing the
    /// pipe's growth needs ([`Beside::judge`]).
    ///
    /// FR-148 D96: or the path's noise, where that is more, up to
    /// [`NOISE_CAP`]. A sample whose packet waited in no queue still stands
    /// the path's own noise over the least: on the harness, its timers'
    /// grain, a span's least at rest 1.6 to 2.2 ms over the least (p50) on
    /// a plain path and 2.9 to 3.6 ms with 2 ms of spread each way. Over one
    /// message's slack, two runs of such samples read as two full
    /// judgements, and a probe with room ended on a plateau at half the link.
    ///
    /// FR-148 D97: the message is timed at the most the path was shown to
    /// deliver (`shown`), what the stream delivered over the
    /// clock's newest window ([`Given::delivered`]) and what each closed
    /// round delivered over its own span, each less [`start_pipe`]'s two
    /// messages, and never at the estimate, which stays the open train's
    /// search bound. Beside a stream the estimate is the most, over the
    /// probe, of the rate over the newest 4 SACKs and 10 ms: an upper bound
    /// that one bunch of SACKs lifts over the link, 1.19 to 1.39 C on the
    /// harness, so the message came out up to 28 % short, and a sample that
    /// waited behind one message at the link counted toward the plateau.
    /// Nor at the rate the probe started from, the in-flight budget's held
    /// rate, 0.96 to 0.995 C on the harness where the stream delivered
    /// 0.77 C, which no delivery showed. A round's delivery is taken between
    /// two SACKs, so its bytes hold the message the bottleneck began before
    /// the first and the one the receiver held at the last: at a short least
    /// its raw figure reads over the link, and a message timed at it comes
    /// out short of one at the link again.
    ///
    /// With nothing shown (`shown` 0: a probe beside a still screen, whose
    /// stream delivered two messages or less over the window), the message
    /// is timed at `time_of`'s floor of 1 B/s, so no sample judges full until
    /// a round closes and shows a delivery; no plateau comes before the
    /// fifth closed round anyway ([`FULL_ROUNDS`], [`Beside::note_round`]).
    fn slack(&self) -> Duration {
        time_of(self.train.msg, self.shown).max(self.noise())
    }

    /// FR-148 D96 — the path's noise the slack takes: N up to
    /// [`NOISE_CAP`], zero with none. D97: J's carried rate counts it too
    /// ([`Beside::judge`]).
    fn noise(&self) -> Duration {
        self.noise.map_or(Duration::ZERO, |n| n.min(NOISE_CAP))
    }

    /// D95 items 2 to 4 — `sample`, the sample of the least delay among the
    /// SACKs this step took (`Gauges::ack_sample_min`), at `at`.
    ///
    /// Growth. Every sample proves something, at once, whatever it stood.
    /// The sample is one packet's, read at one instant (R1‴). Where the
    /// association stamps a chunk's first transmission, when the cap and
    /// the pacer's tokens let it leave at t₀, it records what was in flight
    /// ahead of it: the user data of the chunks sent and not yet
    /// acknowledged, cumulatively or in a gap block, those marked for
    /// retransmission among them. The SACK that finds it the newest chunk
    /// sent once that it acknowledges gives its delay s, and that count and
    /// its own length, lo, as one pair. Each byte of lo left by t₀, and is
    /// acknowledged by t₀ + s. So each crossed the bottleneck by t₀ + s − r,
    /// r the path's return from the bottleneck to the sender, and after
    /// t₀ − r, or its SACK would have come back by t₀ and it would not be
    /// counted, but for h, the packet the receiver holds unacknowledged (it
    /// acknowledges every second packet, and a packet carries one message's
    /// chunk at most).
    /// That window is s long, and a FIFO bottleneck at the link's rate C
    /// finishes C·s bytes in it and b, the packet it began before the
    /// window. So J = lo − 2·msg ≤ lo − h − b ≤ C·s: J stood s at C at most,
    /// C ≥ J/s (J's carried rate), and the pipe grows to a message and F·J
    /// where that is more, F = (least + [`STANDING`])/s ([`factor_of`]): it
    /// stands at most C·(least + STANDING) and a message, C·(least +
    /// STANDING + m) over the path, m a message's serialisation, in every
    /// step and whatever held the writer. Both halves are the packet's own,
    /// so the proof no longer depends on when the padding leaves: the
    /// pacer's tokens can hold a padding message, and what is acknowledged
    /// while they do is not counted in flight. Read at the step that wrote
    /// the message instead, a hold under a step counted it, and J read 1.045
    /// times the link on the model
    /// (`a_padding_message_the_pacer_held_is_sampled_at_its_departure`) and
    /// 1.052 on the harness. A SACK that
    /// waited on the way back, or one that acknowledges the packet in a gap
    /// block past a chunk lost ahead of it, leaves bytes in lo that did not
    /// cross in the window: a steady return path is assumed, and a loss
    /// ends the probe. With h alone, J = lo − msg, the low edges read up to
    /// 1.088 times the link on the model at 20 ms, 1.024 at 80 and 1.013 at
    /// 150 with the exact pair: b is needed too. The design's judgement, J
    /// the pipe the samples of packets sent while it held the writer stood within a slack of the least,
    /// is the case s ≤ least + slack, and needs those packets: a bursty
    /// stream leaves what is in flight under the pipe where the padding
    /// refills it and over it after each frame, a frame's packets queue
    /// behind their own frame, and at 4 Mbit/s and 80 ms the pipe never
    /// grew again after 186 ms. A sample under the pipe proves too little
    /// to grow it, so a round the pipe did not hold proves nothing.
    ///
    /// FR-148 D97 (O33): one carried rate a sample serves, the low edge's
    /// and the pipe's growth's: J/(s + N), N the path's noise the slack
    /// reads ([`Beside::noise`], at most [`NOISE_CAP`]), and so F =
    /// (least + [`STANDING`])/(s + N). The sample kept is the least delay
    /// among a step's SACKs, the one whose SACK came back fastest, so where
    /// the return path spreads, its s reads short of the time J stood and
    /// J/s over C. With no N (the line's `noise=none`) it is J/s.
    ///
    /// The plateau. A full judgement is [`ROUND_SAMPLES`] samples that
    /// stood over the slack ([`Beside::slack`]), of packets that left
    /// within the pipe, over the span a run stands over: the least of them
    /// over it. Any clean sample starts it again, so two full judgements
    /// with a clean one between them are not in a row; a frame's packets
    /// queue behind their own frame, so only the packet that drains the
    /// queue, a clean one, tells the pipe has room. True at
    /// [`PLATEAU_ROUNDS`] full judgements in a row while the closed rounds
    /// show the link full ([`FULL_ROUNDS`], [`Beside::note_round`]): the
    /// plateau, its high edge kept, the full pipe's offered rate
    /// ([`Beside::edge`]); its low edge is the best proof the probe holds,
    /// as at every end ([`Beside::low`]). FR-148 D97: the full judgements
    /// alone came of frames queued behind themselves while the link idled
    /// between them; on the harness, plateaus in a probe's first three
    /// rounds with the link 78 to 83 % busy and a high edge of 0.83 to
    /// 0.94 C. Where the link has room, a round's delivery grows with the
    /// probe's offer, so its stall is the full pipe's other half.
    fn judge(&mut self, sample: AckSample, at: Duration) -> bool {
        let Some(least) = self.train.min else {
            return false;
        };
        let (s, lo) = (sample.delay, sample.inflight);
        let pipe = self.pipe;
        let j = lo.saturating_sub(2 * self.train.msg);
        let stood = s.saturating_add(self.noise());
        let carried = rate(j, stood);
        self.judged = Some(self.judged.map_or(carried, |r| r.max(carried)));
        let f = factor_of(least, stood);
        let reach = self.train.msg.saturating_add(times(j, f));
        if reach > pipe {
            self.pipe = reach;
            self.grown = Some((j, f));
        }
        if s.saturating_sub(least) <= self.slack() {
            self.fulls = 0;
            self.full = None;
            return false;
        }
        if lo > pipe {
            return false;
        }
        let (n, first) = self.full.get_or_insert((0, at));
        *n += 1;
        if *n < ROUND_SAMPLES || at.saturating_sub(*first) < judged_span(least) {
            return false;
        }
        self.full = None;
        self.fulls += 1;
        if self.fulls < PLATEAU_ROUNDS || self.stalled < FULL_ROUNDS {
            return false;
        }
        self.plateau = Some(self.edge(pipe));
        true
    }

    /// FR-148 D98 — G, the least gap in the acknowledgement clock that opens
    /// a window: [`GAP_FLOOR`], or [`GAP_PACKETS`] packets' time at what the
    /// path was shown to deliver (`shown`, as it stands) where that is
    /// longer. None while nothing was shown: beside a still screen, until a
    /// round closes.
    fn gap(&self) -> Option<Duration> {
        (self.shown > 0).then(|| GAP_FLOOR.max(time_of(GAP_PACKETS * self.train.msg, self.shown)))
    }

    /// FR-148 D98 — the gap window. At a step at `at` that took
    /// acknowledgements, the one before it at `last` (or the first step):
    /// where the clock stood more than G ([`Beside::gap`]) and bytes stood
    /// in flight after that step, a window opens from `last` to a least
    /// after `at`. While the clock stood, the link went on delivering, and
    /// those bytes are counted in flight until the SACKs that the gap held
    /// come: a packet that left meanwhile reads them in its lo and its J/s
    /// over the link, and one that left before the gap reads its own delay
    /// with the gap in it. Bytes in flight are read after the previous step
    /// that took acknowledgements, since read at this one a restart after an
    /// empty pipe would open a window. Overlapping windows merge.
    fn open_window(&mut self, last: Duration, at: Duration) {
        let Some(gap) = self.gap() else {
            return;
        };
        if self.inflight_acked == 0 || at.saturating_sub(last) <= gap {
            return;
        }
        let to = at + self.least();
        self.opened += 1;
        match self.windows.last_mut() {
            Some(w) if w.1 >= last => w.1 = w.1.max(to),
            _ => self.windows.push((last, to)),
        }
    }

    /// FR-148 D98 — whether the packet of a sample of delay `s`, taken at
    /// `at`, was in flight across a window: it left before the window's end
    /// and was acknowledged after its start. Such a sample counts toward
    /// nothing, the gap-ending step's own among them.
    fn crosses(&self, at: Duration, s: Duration) -> bool {
        let left = at.saturating_sub(s);
        self.windows
            .iter()
            .any(|&(from, to)| left < to && at > from)
    }

    /// FR-148 D98 — whether a window touches the span from `from` to `to`.
    fn touches(&self, from: Duration, to: Duration) -> bool {
        self.windows.iter().any(|&(a, b)| a <= to && b >= from)
    }

    /// The least acknowledgement delay rounds are judged against.
    fn least(&self) -> Duration {
        self.train.min.unwrap_or(QUEUE_FLOOR)
    }

    /// One step: `at` is the time on any clock that does not go back,
    /// `delivery` and `gauges` the association's clock and gauges read just
    /// now, and `seen` what the writer saw since the last step. An event stops
    /// it first, before anything the step read, since what an event changed
    /// is no reading of the path; then a loss, a round that queued, a run of
    /// samples that stood, the deadline, the padding budget and a stall, as
    /// the train judges them. Otherwise it answers the padding: one message,
    /// or nothing.
    pub fn step(
        &mut self,
        at: Duration,
        delivery: &Delivery,
        gauges: &Gauges,
        seen: Seen,
    ) -> BesideStep {
        if let Some(p) = &self.stopped {
            return BesideStep::Stopped(Box::new(p.clone()));
        }
        // FR-148 D98: the steps' spacing, for the line.
        if let Some(last) = self.last_step.replace(at) {
            let us = at.saturating_sub(last).as_micros();
            self.spacing.push(u32::try_from(us).unwrap_or(u32::MAX));
        }
        let msg = self.train.msg;
        let Some(start) = self.train.start else {
            self.train.start = Some(Start {
                at,
                acked: delivery.acked_bytes,
                fast_retransmits: gauges.fast_retransmits,
                t3_expiries: gauges.t3_expiries,
                ssthresh: gauges.ssthresh,
                first_window: 0,
            });
            // What is in flight now left before the probe: its first round
            // ends when the first byte sent after now is acknowledged.
            self.sent = gauges.inflight_bytes;
            self.inflight_acked = gauges.inflight_bytes;
            self.offered = self.sent.saturating_add(gauges.pending_bytes);
            self.offered_at_start = self.offered;
            self.round_offered = self.offered;
            self.metered_at = at;
            self.metered_offered = self.offered;
            self.train.sends.push((at, self.sent));
            self.train.round = Round {
                at,
                acked: 0,
                sent: self.sent,
                mark: self.sent,
                ..Round::default()
            };
            self.train.last_at = at;
            self.frame = seen.frame;
            if let Some(event) = seen.events.first() {
                return self.end(Ended::Event(event), at, gauges, 0);
            }
            return self.pad(at, gauges);
        };
        if let Some(event) = seen.events.first() {
            let bps = self.round_bps(at);
            return self.end(Ended::Event(event), at, gauges, bps);
        }
        self.frame = seen.frame;
        let acked = delivery.acked_bytes.saturating_sub(start.acked);
        let sent = acked.saturating_add(gauges.inflight_bytes).max(self.sent);
        let offered = sent.saturating_add(gauges.pending_bytes).max(self.offered);
        self.sent = sent;
        self.offered = offered;
        let acked_before = self.train.last_acked;
        if self.train.sends.last().is_none_or(|&(_, s)| sent > s) {
            self.train.sends.push((at, sent));
        }
        self.meter(at);
        let step_acked = acked.saturating_sub(acked_before);
        // FR-148 D98: the gap this step's acknowledgements end, and what
        // stood in flight before them, read before they move the clock; a
        // gap of G or more opens a window ([`Beside::open_window`]).
        let last_ack = self.train.last_ack_at.unwrap_or(start.at);
        let inflight_acked = self.inflight_acked;
        if step_acked > 0 {
            self.open_window(last_ack, at);
        }
        // A SACK of one message is a lone packet's, and may have waited for
        // the receiver's delayed acknowledgement: it is not a sample.
        let mut ran = false;
        let mut sampled = None;
        if step_acked > msg
            && let Some(s) = gauges.ack_delay_min
        {
            if self.crosses(at, s) {
                // FR-148 D98: its packet was in flight across a window, and
                // counts toward nothing: not J, not the pipe, no judgement
                // nor its reset, no run and no round's sample.
                self.refused += 1;
            } else {
                self.train.sample(s);
                ran = self.train.extend_run(s, at, acked, sent);
                // D95 (R1‴): the pipe's judgement reads the least-delay
                // sample's two halves, one packet's, as the association
                // paired them.
                sampled = gauges.ack_sample_min;
                if sampled.is_some_and(|p| self.crosses(at, p.delay)) {
                    self.refused += 1;
                    sampled = None;
                }
            }
        }
        if step_acked > 0 {
            self.train.last_acked = acked;
            self.train.last_ack_at = Some(at);
            self.inflight_acked = gauges.inflight_bytes;
            self.train.disperse(at, acked, step_acked);
        }
        if gauges.fast_retransmits > start.fast_retransmits
            || gauges.t3_expiries > start.t3_expiries
        {
            let bps = self.round_bps(at);
            return self.end(Ended::Stop(Stop::Loss), at, gauges, bps);
        }
        if step_acked > 0 && acked > self.train.round.mark {
            let round = self.train.round;
            let offered_rate = rate(
                offered.saturating_sub(self.round_offered),
                at.saturating_sub(round.at),
            );
            // What the association offered over this round and the one
            // before it: where a round is shorter than the stream's frame
            // interval, a frame falls in one round and not in the next, and
            // the round without one reads the stream as nothing.
            let (from_at, from_offered, _) =
                self.last_round
                    .unwrap_or((round.at, self.round_offered, round.acked));
            let offered_over_two = rate(
                offered.saturating_sub(from_offered),
                at.saturating_sub(from_at),
            );
            // FR-148 D97 (R14): what it delivered over the same two rounds,
            // over the span a delivery is read over (`Train::span`). The
            // first round answers what the stream had in flight before the
            // probe, short of the pipe (R11), so no reading holds it: `None`
            // at the first two rounds' closes. FR-148 D98: nor where a
            // window touches the two rounds: their delivery holds the gap,
            // and is neither a growth nor a stall.
            let delivered_over_two = self
                .last_round
                .filter(|&(from_at, _, _)| self.train.rounds >= 2 && !self.touches(from_at, at))
                .map(|(from_at, _, from_acked)| {
                    rate(
                        acked.saturating_sub(from_acked),
                        self.train.span(from_at, from_acked, at, acked),
                    )
                });
            self.note_queue(round.min);
            // FR-148 D97: what the round showed the link carries, its bytes
            // less [`start_pipe`]'s two messages over the span its delivery
            // is read over (`Train::close_round`). FR-148 D98: nothing where
            // a window touches the round.
            let showed = if self.touches(round.at, at) {
                0
            } else {
                rate(
                    acked.saturating_sub(round.acked).saturating_sub(2 * msg),
                    self.train.span(round.at, round.acked, at, acked),
                )
            };
            let stop = self.train.close_round(at, acked, sent);
            self.note_round(delivered_over_two, showed, offered_over_two);
            self.last_round = Some((round.at, self.round_offered, round.acked));
            self.round_offered = offered;
            if let Some(stop) = stop {
                return self.end(Ended::Stop(stop), at, gauges, offered_rate);
            }
            // A quarter above what the association offered, or above the
            // target where the stream offered more: a burst lifts nothing,
            // and a target the association does not follow (the pending
            // queue or the pipe holding the padding) does not run ahead of
            // it.
            self.target = grow(self.target.min(offered_over_two)).max(self.first_target);
        }
        if ran && self.train.run_stands(at) {
            // Every sampled packet of the run met a standing queue: the link
            // was busy all that time, and what it delivered is its rate.
            let (delivered, run_offered) = self.train.run_rates(at, acked, sent);
            self.train.best = self.train.best.max(delivered);
            if run_offered > delivered {
                self.train.high.get_or_insert(run_offered);
            }
            self.note_queue(self.train.run.map(|r| r.min));
            return self.end(Ended::Stop(Stop::Delay), at, gauges, run_offered);
        }
        // D95: the pipe's judgement, after the delay stop and before the
        // deadline and the budget, so a plateau found in their step is the
        // push-back it is.
        if let Some(sample) = sampled
            && self.judge(sample, at)
        {
            let bps = self.round_bps(at);
            return self.end(Ended::Stop(Stop::Plateau), at, gauges, bps);
        }
        let elapsed = at.saturating_sub(start.at);
        let lead = DEADLINE_LEAD.max(2 * at.saturating_sub(self.train.last_at));
        if elapsed + lead >= DEADLINE {
            let bps = self.round_bps(at);
            return self.end(Ended::Stop(Stop::Deadline), at, gauges, bps);
        }
        if self.train.written + msg > self.budget {
            let bps = self.round_bps(at);
            return self.end(Ended::Stop(Stop::Budget), at, gauges, bps);
        }
        // Nothing acknowledged for longer than a delayed acknowledgement and
        // two round trips, counted from the start where nothing came since.
        // FR-148 D98: at a step that took acknowledgements, the gap they
        // ended, with what stood in flight before them: read after them, a
        // stall that ended within a step was never seen.
        let (last, held) = if step_acked > 0 {
            (last_ack, inflight_acked)
        } else {
            (
                self.train.last_ack_at.unwrap_or(start.at),
                gauges.inflight_bytes,
            )
        };
        if held > 0 && at.saturating_sub(last) > 2 * (DELAYED_ACK + self.least()) {
            let bps = self.round_bps(at);
            return self.end(Ended::Stop(Stop::Stall), at, gauges, bps);
        }
        self.pad(at, gauges)
    }

    /// The padding of one step. Only into an empty pending queue, one message
    /// at most: a frame written next waits behind one padding message at
    /// most. The pacer's tokens can hold that message, up to a step where
    /// the writer's step is long, and a frame written meanwhile waits behind
    /// it for them; D95's proof does not depend on when it leaves, since the
    /// association reads what it left with at its departure
    /// ([`Beside::judge`]). Only while what is in flight leaves room for it
    /// within the pipe (D95): the cap's room above the pipe stays the
    /// frame's. And only while the meter holds a message: the stream's bytes
    /// count first.
    fn pad(&mut self, at: Duration, gauges: &Gauges) -> BesideStep {
        let msg = self.train.msg;
        self.train.last_at = at;
        if gauges.pending_bytes > 0
            || gauges.inflight_bytes.saturating_add(msg) > self.pipe()
            || self.train.written + msg > self.budget
        {
            // A pause: what the target carried over it is no burst of
            // padding for after it.
            self.credit = self.credit.min(micro(METER_MESSAGES * msg));
            return BesideStep::Write(0);
        }
        if self.credit < micro(msg) {
            return BesideStep::Write(0);
        }
        self.train.written += msg;
        self.offered += msg;
        self.credit -= micro(msg);
        self.metered_offered += msg;
        BesideStep::Write(msg)
    }

    /// The meter, brought to `at`: a bucket filled at the round's target and
    /// emptied by every byte the association is offered, the stream's and the
    /// padding's, so the padding tops the offered bytes up to the target and
    /// the stream's count first. It holds the stream's next frame and
    /// [`METER_MESSAGES`] at most: where the target carries more than the
    /// message a step the padding may write, what it carried past that waits
    /// for the frame, which takes it, so the frame does not hold the padding
    /// back over the steps after it. A pause (a pending queue, a full pipe)
    /// brings it back to [`METER_MESSAGES`] ([`Beside::pad`]), so it saves up
    /// no burst of padding. It owes a pipe at most, so the stream's bytes past
    /// the target are paid back in the rounds after theirs, and not without
    /// end. Without the carry, a meter that started each round empty let the
    /// padding write past the target by whatever the stream wrote past it in
    /// the round before, and where a round was about a frame interval long,
    /// the frame at its start took the round's whole allowance, no padding
    /// was ever written, and the target never grew (the model at 2 Mbit/s and
    /// 20 ms ended on its deadline at 0.6 of the link). With no room for the
    /// frame, at the 2.3 ms a step a Windows host gives the probe task's
    /// 1 ms tick, a target above 4.2 Mbit/s lost all it carried past each
    /// step's message, each frame's debt held the padding back over half the
    /// steps to the next, and the target stayed under the link (8 Mbit/s and
    /// 80 ms read 0.80 of it on the budget's floor).
    fn meter(&mut self, at: Duration) {
        let span = at.saturating_sub(self.metered_at).as_micros();
        let carried =
            i128::from(self.target).saturating_mul(i128::try_from(span).unwrap_or(i128::MAX));
        let offered = self.offered.saturating_sub(self.metered_offered);
        let holds = (METER_MESSAGES * self.train.msg).saturating_add(self.frame);
        self.credit = self
            .credit
            .saturating_add(carried)
            .saturating_sub(micro(offered))
            .clamp(-micro(self.pipe()), micro(holds));
        self.metered_at = at;
        self.metered_offered = self.offered;
    }

    /// The offered rate of the round in progress at `at`, bytes a second.
    fn round_bps(&self, at: Duration) -> u64 {
        rate(
            self.offered.saturating_sub(self.round_offered),
            at.saturating_sub(self.train.round.at),
        )
    }

    /// FR-148 D97 — a closed round: what it `showed` the link carries, its
    /// bytes less [`start_pipe`]'s two messages over its own span, which only
    /// lifts `shown` ([`Beside::slack`]); and the full-pipe rule, R14's, on
    /// what the association `delivered` over this round and the one before
    /// it and what it `offered` over the same two, bytes a second (the
    /// stream's bytes and the padding's), raw, like against like.
    ///
    /// Two rounds answer what the two before them offered, a round trip
    /// earlier, and what the pipe let through then: the pipe at the two
    /// closes before this one. E is those two pipes over the two the
    /// reading at the last growth answered, and never under 1, since the
    /// pipe never shrinks. Near the link the pipe grows F_max a round at
    /// most and a delivery it holds no faster ([`GRAIN`]), so a growth is a
    /// delivery that reaches D·(1 + max((E − 1)/2, g)), D the delivery at
    /// the last growth and g the grain: half the growth the pipe offered
    /// since, which accumulates round over round, and the grain alone once
    /// the pipe stopped. D then takes the delivery, but never more than D·E,
    /// what the pipe could have delivered, so a reading the noise lifted
    /// moves it no further; except past D·E·(1 + g), which shows D was under
    /// the pipe's delivery (a reading the offer held down), and D takes it.
    /// Short of a growth, where the two rounds it answers offered D within
    /// the grain, the round stalled; after an offer under D it counts for
    /// nothing, since the delivery shows the offer and not the link (BBR's
    /// app-limited round). The first round answers what the stream had in
    /// flight before the probe, so the first reading is over the second and
    /// third rounds, and it is D: the link shows full at the fifth round's
    /// close at the earliest. Read from the first two rounds, D started under
    /// the pipe's delivery and its next growth was capped at D·E, so it
    /// stayed under it, and the link's own rounds read over it as growth
    /// (the model at 250 ms with no N, the stream at 0.9 of the link: D at
    /// 0.965 C where the rounds delivered 0.976 C, shown full at round 5,
    /// growth again at round 6 on 0.998 C, the plateau at round 8).
    fn note_round(&mut self, delivered: Option<u64>, showed: u64, offered: u64) {
        self.shown = self.shown.max(showed);
        let answers = self.closed_pipes[0].saturating_add(self.closed_pipes[1]);
        if let Some(delivered) = delivered {
            let d = self.followed;
            if d == 0 {
                self.followed = delivered;
                self.followed_pipes = answers;
            } else if delivered >= growth_bar(d, answers, self.followed_pipes) {
                let reach = times(d, (answers, self.followed_pipes.max(1)));
                self.followed = if delivered > times(reach, GRAIN) {
                    delivered
                } else {
                    delivered.min(reach)
                };
                self.followed_pipes = answers;
                self.stalled = 0;
            } else if self.round_offer.is_some_and(|o| times(o, GRAIN) >= d) {
                self.stalled += 1;
            }
        }
        self.closed_pipes = [self.closed_pipes[1], self.pipe];
        self.round_offer = Some(offered);
    }

    /// Keeps the largest least delay over the least.
    fn note_queue(&mut self, min: Option<Duration>) {
        if let (Some(m), Some(least)) = (min, self.train.min) {
            let q = m.saturating_sub(least);
            self.queue = Some(self.queue.map_or(q, |old| old.max(q)));
        }
    }

    /// The stop: the reading, kept and answered from now on. `round_offered`
    /// is the ending round's offered rate, bytes a second.
    fn end(
        &mut self,
        ended: Ended,
        at: Duration,
        gauges: &Gauges,
        round_offered: u64,
    ) -> BesideStep {
        let start = self.train.start.unwrap_or(Start {
            at,
            acked: 0,
            fast_retransmits: gauges.fast_retransmits,
            t3_expiries: gauges.t3_expiries,
            ssthresh: gauges.ssthresh,
            first_window: 0,
        });
        let floor_only = !ended.is_push_back();
        // FR-148 D97 (R16): one low edge at every end. At `plateau` the high
        // edge is the full pipe's offer, never under the low; elsewhere the
        // train's, the offer of the round or the run that pushed back, where
        // the path pushed back and it passes the low (P-c).
        let low = self.low();
        let high = match self.plateau.filter(|_| ended == Ended::Stop(Stop::Plateau)) {
            Some(edge) => Some(edge.max(low)),
            None => self.train.high.filter(|&h| !floor_only && h >= low),
        };
        // FR-148 D98: the steps' spacing, and the windows within the probe.
        let mut spacing = self.spacing.clone();
        spacing.sort_unstable();
        let us = |v: Option<&u32>| Duration::from_micros(u64::from(v.copied().unwrap_or(0)));
        let windows_len = self
            .windows
            .iter()
            .map(|&(from, to)| to.min(at).saturating_sub(from))
            .sum();
        let probed = Probed {
            low_bps: low * 8,
            high_bps: high.map(|h| h * 8),
            ended,
            floor_only,
            void: ended == Ended::Event(Event::Carrier),
            unit: Unit::SctpPayloadBps,
            rounds: self.train.rounds,
            padding_bytes: self.train.written,
            wire_bytes: wire_bytes(self.train.written, self.train.msg),
            offered_bytes: self.offered.saturating_sub(self.offered_at_start),
            start_bps: self.start_rate * 8,
            target_bps: self.target * 8,
            pipe_bps: self.carried(self.pipe) * 8,
            judged_bps: self.judged.map(|r| r * 8),
            least: self.least(),
            queue: self.queue,
            round_offered_bps: round_offered * 8,
            lost_at_bps: (ended == Ended::Stop(Stop::Loss)).then_some(round_offered * 8),
            fast_retransmits: gauges
                .fast_retransmits
                .saturating_sub(start.fast_retransmits),
            t3_expiries: gauges.t3_expiries.saturating_sub(start.t3_expiries),
            duration: at.saturating_sub(start.at),
            step_p50: us(spacing.get(spacing.len() / 2)),
            step_max: us(spacing.last()),
            windows: self.opened,
            windows_len,
            refused: self.refused,
        };
        self.stopped = Some(probed.clone());
        BesideStep::Stopped(Box::new(probed))
    }
}

/// A quarter more, at most ([`GROWTH`]).
fn grow(bps: u64) -> u64 {
    bps.saturating_mul(GROWTH.0) / GROWTH.1
}

/// `bytes` in the meter's millionths of a byte.
fn micro(bytes: u64) -> i128 {
    i128::from(bytes) * 1_000_000
}

/// D95's F for a sample that stood `s`, as `(numerator, denominator)`: the
/// least and [`STANDING`] over `s` ([`Beside::judge`]), never more than
/// [`GROWTH`], and under 1 for a sample that stood STANDING or more over the
/// least, which still proves what it carried.
fn factor_of(least: Duration, s: Duration) -> (u64, u64) {
    let num = (least + STANDING).as_micros();
    let den = s.as_micros().max(1);
    if num * u128::from(GROWTH.1) >= den * u128::from(GROWTH.0) {
        GROWTH
    } else {
        (
            u64::try_from(num).unwrap_or(u64::MAX),
            u64::try_from(den).unwrap_or(u64::MAX),
        )
    }
}

/// `bytes` times `num` over `den`.
fn times(bytes: u64, (num, den): (u64, u64)) -> u64 {
    let v = u128::from(bytes) * u128::from(num) / u128::from(den.max(1));
    u64::try_from(v).unwrap_or(u64::MAX)
}

/// FR-148 D97 (R14) — the delivery a growth reaches, from `d`, the
/// delivery at the last growth: d·(1 + max((E − 1)/2, g)), E the pipes the
/// reading answers, summed, `answers`, over those the reading at the last
/// growth answered, `base`, and g the [`GRAIN`] ([`Beside::note_round`]).
fn growth_bar(d: u64, answers: u64, base: u64) -> u64 {
    let base = base.max(1);
    times(d, (answers.saturating_add(base), 2 * base)).max(times(d, GRAIN))
}

/// FR-148 D95 (R1″) — the pipe a probe starts from, bytes: D95's growth
/// ([`Beside::judge`]) applied to what the stream itself delivered,
/// `(B, W)`, the acknowledgement clock's newest figure ([`Given::delivered`]),
/// at the least `least` and messages of `msg` bytes.
///
/// The bytes newly acknowledged over W crossed the bottleneck in a window W
/// long, but for the message the bottleneck began before it and the one the
/// receiver held unacknowledged at a reading: B − 2·msg ≤ C·W, C the link's
/// payload rate. So J₀ = (B − 2·msg)·L/W ≤ C·L, and with F₀ = (L +
/// [`STANDING`])/L ([`factor_of`] at s = L, at most [`GROWTH`]) the pipe, a
/// message and F₀·J₀, stands at most C·(L + STANDING) and a message: the
/// bound every growth keeps, by the same proof, with the same two messages
/// off. It assumes a steady acknowledgement path across W. Where the stream
/// delivers its held rate and L ≥ 4·STANDING, it is that rate's pipe over L
/// and STANDING, one message more, and 2·msg·(L + STANDING)/W less; under
/// 40 ms GROWTH caps F₀ and it is lower; an application-limited stream
/// starts lower. Never under [`CAP_FLOOR_MESSAGES`].
pub fn start_pipe((bytes, over): (u64, Duration), least: Duration, msg: u64) -> u64 {
    let j = u128::from(bytes.saturating_sub(2 * msg)) * least.as_micros() / over.as_micros().max(1);
    let j = u64::try_from(j).unwrap_or(u64::MAX);
    msg.saturating_add(times(j, factor_of(least, least)))
        .max(CAP_FLOOR_MESSAGES * msg)
}

/// FR-148 P3-3 (R2, D95) — the padding a probe beside a stream writes at
/// most, bytes: what each pipe it plans keeps in flight above the stream's
/// own pipe (what it `delivered`, `(B, W)`, at its rate over the least)
/// until that pipe is judged, over the pipes it takes to reach `top` (bytes
/// a second), and the last one's [`PLATEAU_ROUNDS`] full judgements; never
/// more than D38's [`BUDGET`]. The plan is the probe's own growth on a path
/// that carries the top: the first pipe the start's ([`start_pipe`], as
/// [`Beside::new`] starts it), and each after it F above the one before
/// ([`factor_of`]) for a sample that stood a [`PLAN_MESSAGE`]'s serialisation
/// over the least, a pair's second packet on an idle link, at what the pipe
/// before delivers over the least as its best round would read it. A pipe's
/// judgement comes about a least round trip after it filled, so it keeps its
/// surplus in flight about that long: P3's design's per-probe budget (§2.1),
/// the pipes' surplus over their planned judgements. Where F is not above 1
/// (D95 item 7, a slow link), the plan is the start's pipe and its
/// judgements. [`QUEUE_FLOOR`] is the least where none is given.
/// `Schedule::decide` checks the minute's share against the same plan.
pub fn padding_budget(delivered: (u64, Duration), top: u64, least: Duration) -> u64 {
    let least = if least > Duration::ZERO {
        least
    } else {
        QUEUE_FLOOR
    };
    let round = least + STANDING;
    let start = rate(delivered.0, delivered.1);
    let stream = bytes_in(start, least);
    let top_pipe = bytes_in(top, round);
    let mut pipe = start_pipe(delivered, least, PLAN_MESSAGE);
    let mut sum = 0_u64;
    for _ in 0..PLANNED_PIPES {
        sum = sum.saturating_add(pipe.saturating_sub(stream));
        let m = time_of(PLAN_MESSAGE, rate(pipe, least).max(start));
        let f = factor_of(least, least + m);
        if pipe >= top_pipe || f.0 <= f.1 || sum >= BUDGET {
            break;
        }
        pipe = times(pipe, f);
    }
    let plateau = u64::from(PLATEAU_ROUNDS).saturating_mul(pipe.saturating_sub(stream));
    sum.saturating_add(plateau).min(BUDGET)
}

/// How a probe beside a stream ended its hold on the association
/// ([`Exit::step`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exited {
    /// The lowering written: the window it found and the window it left,
    /// never above the one it found. `None` when none was written.
    pub lowered: Option<Lowered>,
    /// Why none was: the association is gone, or the last refusal when
    /// [`RECOVERY_WAIT`] ran out.
    pub refused: Option<RestoreRefusal>,
    /// The tries the association's lock refused, and those fast recovery
    /// refused.
    pub busy: u32,
    pub recovery: u32,
    /// From the exit's first step to the pacer off, and to its end.
    pub paced_off: Duration,
    pub took: Duration,
}

/// FR-148 P3-2 — the end of a probe beside a stream, a step at a time: the
/// congestion window lowered toward the snapshot the probe's first write took
/// (`WindowHandle::try_lower`: never below what is in flight nor one MTU, and
/// never raised), and the pacer off. The window is lowered before the pacer
/// goes off, as the open train's exit orders it (ruling C4): what the pacer
/// held then leaves into the lowered window, clocked by the SACKs.
///
/// A lowering the association's lock refused is tried again at each step, and
/// the pacer goes off after [`LOCK_WAIT`] all the same. One that fast recovery
/// refused (D94's E2) turns the pacer off at once, since recovery's own loss
/// response owns the window and does not grow it, and is tried again at each
/// step until recovery has ended and the try writes it, within
/// [`RECOVERY_WAIT`]. Dropping an `Exit` drops its `Pacing`, so the pacer is
/// off on every path, a panic's included.
#[derive(Debug)]
#[must_use = "dropped, it turns the pacer off and leaves the window as it is"]
pub struct Exit {
    /// The first write's snapshot.
    to: Windows,
    pacing: Option<Pacing>,
    from: Option<Duration>,
    paced_off: Option<Duration>,
    busy: u32,
    recovery: u32,
    done: Option<Exited>,
}

impl Exit {
    /// The exit of a probe whose first write took `to`, holding the pacer it
    /// turns off.
    pub fn new(to: Windows, pacing: Pacing) -> Self {
        Self {
            to,
            pacing: Some(pacing),
            from: None,
            paced_off: None,
            busy: 0,
            recovery: 0,
            done: None,
        }
    }

    /// Whether it still holds the pacer on.
    pub fn is_pacing(&self) -> bool {
        self.pacing.is_some()
    }

    /// One step at `at`: one try of `lower`, the association's
    /// `WindowHandle::try_lower`, at the snapshot. `Some` once the exit is
    /// over, the same answer at every step after; `None` while it waits for
    /// the lock or for fast recovery to end.
    pub fn step(
        &mut self,
        at: Duration,
        lower: impl FnOnce(&Windows) -> Result<Lowered, RestoreRefusal>,
    ) -> Option<Exited> {
        if let Some(done) = self.done {
            return Some(done);
        }
        let from = *self.from.get_or_insert(at);
        let waited = at.saturating_sub(from);
        let answer = lower(&self.to);
        match answer {
            Ok(lowered) => return Some(self.finish(at, Some(lowered), None)),
            Err(RestoreRefusal::Busy) => {
                self.busy += 1;
                if waited >= LOCK_WAIT {
                    self.off(at);
                }
            }
            Err(RestoreRefusal::FastRecovery) => {
                self.recovery += 1;
                self.off(at);
            }
            Err(refusal) => return Some(self.finish(at, None, Some(refusal))),
        }
        if waited >= RECOVERY_WAIT {
            return Some(self.finish(at, None, answer.err()));
        }
        None
    }

    /// The pacer off, once.
    fn off(&mut self, at: Duration) {
        if self.pacing.take().is_some() {
            let from = self.from.unwrap_or(at);
            self.paced_off = Some(at.saturating_sub(from));
        }
    }

    fn finish(
        &mut self,
        at: Duration,
        lowered: Option<Lowered>,
        refused: Option<RestoreRefusal>,
    ) -> Exited {
        self.off(at);
        let from = self.from.unwrap_or(at);
        let exited = Exited {
            lowered,
            refused,
            busy: self.busy,
            recovery: self.recovery,
            paced_off: self.paced_off.unwrap_or_default(),
            took: at.saturating_sub(from),
        };
        self.done = Some(exited);
        exited
    }
}

#[cfg(test)]
mod machine;

#[cfg(test)]
mod cells;
