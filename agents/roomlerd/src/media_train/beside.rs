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
//! - It starts from the stream's rate, the in-flight budget's, not from the
//!   window: the first round's target is a quarter above it ([`Given`]).
//! - It counts the association's bytes, acknowledged, in flight and pending,
//!   the stream's and its own together. It writes padding only to top a
//!   round's offered bytes up to the round's target, so the stream's bytes
//!   count first, and a round whose stream bytes alone pass the target writes
//!   no padding and is judged all the same.
//! - Its target grows by a quarter a round at most, from what the association
//!   offered over the two rounds before (D43's gentler growth: doubling
//!   overflows a queue shorter than half the pipe, and here a stream lives
//!   behind it).
//! - It judges rounds against the session's least acknowledgement delay from
//!   the first round ([`Given::least`]): O29's case, a stall before the first
//!   SACK inflating the least, does not arise.
//! - The stream is variable. The in-flight cap leaves room above the target's
//!   pipe for the stream's next frame ([`Seen::frame`]); padding goes only
//!   into an empty pending queue, a message a step, so a frame written during
//!   a probe waits behind one padding message at most; and an event the writer
//!   saw ([`Events`]) stops the probe at its next step.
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
//! (`Train::judge`): beside a stream the cap is the target's from the first
//! step, so no round is held at a cap and `close_round` judges delay alone.

use std::time::Duration;

use webrtc::sctp::association::delivery::Delivery;
use webrtc::sctp::association::gauges::Gauges;
use webrtc::sctp::association::pacer::WHOLE;
use webrtc::sctp::association::windows::{Lowered, RestoreRefusal, Windows};

use super::{
    BUDGET, CAP_FLOOR_MESSAGES, DEADLINE, DEADLINE_LEAD, DELAYED_ACK, Pace, Pacing, QUEUE_FLOOR,
    Round, STANDING, Start, Stop, Train, Unit, bytes_in, rate, wire_bytes,
};

/// A round's target over the round before's, at most: five quarters (D43's
/// gentler growth, P3's design §2.4).
const GROWTH: (u64, u64) = (5, 4);

/// The most rounds [`padding_budget`] counts: a quarter a round passes any
/// top within them.
const PLANNED_ROUNDS: u32 = 64;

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
    /// budget's (`media_inflight::Budget::rate_bps`). The first round's target
    /// is a quarter above it.
    pub rate_bps: u64,
    /// The session's least acknowledgement delay (`media_inflight::Budget::least`):
    /// every round is judged against it from the first, and a lower sample
    /// lowers it. Zero is none: the probe's own samples set it.
    pub least: Duration,
    /// The most the plan would use if the path carried it, bits a second of
    /// SCTP payload: the want's `top` (P3's design §2.1). The padding budget
    /// is what the targets add above `rate_bps` over the rounds they take to
    /// reach it ([`padding_budget`]).
    pub top_bps: u64,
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
    /// The best whole round's delivery rate, or the run's that stopped it on
    /// `delay`, as the train's (`Reading::low_bps`).
    pub low_bps: u64,
    /// The offered rate of the round that pushed back with a standing queue
    /// and delivered less than it was offered; `None` otherwise, on a floor,
    /// and where it would be below the low edge (P-c).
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
}

/// What the writer does after a step of a probe beside a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BesideStep {
    /// Write this many bytes of padding now, as one message of
    /// [`Beside::message_len`] bytes; 0 writes nothing.
    Write(u64),
    /// The probe is over: write nothing more, and run its [`Exit`].
    Stopped(Probed),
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
    /// When the round before this one began, and what was offered then;
    /// `None` in the first round.
    last_round: Option<(Duration, u64)>,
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
}

impl Beside {
    /// A probe whose padding messages each fill one DATA chunk of
    /// `max_payload` bytes (the gauges' `max_payload`), starting from `given`.
    pub fn new(max_payload: u32, given: Given) -> Self {
        let mut train = Train::new(max_payload);
        train.min = (given.least > Duration::ZERO).then_some(given.least);
        let round = given.least.max(QUEUE_FLOOR) + STANDING;
        // At least a message a round, so that a stream too thin to have a
        // rate still gives the target something to grow from.
        let start_rate = (given.rate_bps / 8).max(rate(train.msg, round));
        let first_target = grow(start_rate);
        let budget = padding_budget(start_rate, given.top_bps / 8, given.least);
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

    /// The in-flight cap: the target's pipe ([`Beside::pipe`]), and room above
    /// it for the stream's next frame at the size the last step was told.
    pub fn cap(&self) -> u64 {
        self.pipe().saturating_add(self.frame)
    }

    /// Whether a frame of `len` bytes, written with `inflight` bytes in
    /// flight, fits under the cap: one that does not is [`Event::NoRoom`].
    pub fn fits(&self, len: u64, inflight: u64) -> bool {
        self.stopped.is_some() || inflight.saturating_add(len) <= self.cap()
    }

    /// The target's pipe: what the round's target carries in the least round
    /// trip and [`STANDING`] (P3's design §4, the T3 row), never under
    /// [`CAP_FLOOR_MESSAGES`]. Padding keeps what is in flight within it.
    fn pipe(&self) -> u64 {
        bytes_in(self.target, self.least() + STANDING).max(CAP_FLOOR_MESSAGES * self.train.msg)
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
            return BesideStep::Stopped(p.clone());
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
        if self.train.sends.last().is_none_or(|&(_, s)| sent > s) {
            self.train.sends.push((at, sent));
        }
        self.meter(at);
        let step_acked = acked.saturating_sub(self.train.last_acked);
        // A SACK of one message is a lone packet's, and may have waited for
        // the receiver's delayed acknowledgement: it is not a sample.
        let mut ran = false;
        if step_acked > msg
            && let Some(s) = gauges.ack_delay_min
        {
            self.train.sample(s);
            ran = self.train.extend_run(s, at, acked, sent);
        }
        if step_acked > 0 {
            self.train.last_acked = acked;
            self.train.last_ack_at = Some(at);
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
            let (from_at, from_offered) = self.last_round.unwrap_or((round.at, self.round_offered));
            let offered_over_two = rate(
                offered.saturating_sub(from_offered),
                at.saturating_sub(from_at),
            );
            self.note_queue(round.min);
            let stop = self.train.close_round(at, acked, sent);
            self.last_round = Some((round.at, self.round_offered));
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
        let last = self.train.last_ack_at.unwrap_or(start.at);
        if gauges.inflight_bytes > 0 && at.saturating_sub(last) > 2 * (DELAYED_ACK + self.least()) {
            let bps = self.round_bps(at);
            return self.end(Ended::Stop(Stop::Stall), at, gauges, bps);
        }
        self.pad(at, gauges)
    }

    /// The padding of one step. Only into an empty pending queue, one message
    /// at most: a frame written next waits behind one padding message at
    /// most, and the pacer never holds padding a frame could queue behind.
    /// Only while what is in flight leaves room for it within the target's
    /// pipe: the cap's room above the pipe stays the frame's. And only while
    /// the meter holds a message: the stream's bytes count first.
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
        let low_bps = self.train.best * 8;
        let high_bps = self
            .train
            .high
            .map(|h| h * 8)
            .filter(|&h| !floor_only && h >= low_bps);
        let probed = Probed {
            low_bps,
            high_bps,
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
            least: self.least(),
            queue: self.queue,
            round_offered_bps: round_offered * 8,
            lost_at_bps: (ended == Ended::Stop(Stop::Loss)).then_some(round_offered * 8),
            fast_retransmits: gauges
                .fast_retransmits
                .saturating_sub(start.fast_retransmits),
            t3_expiries: gauges.t3_expiries.saturating_sub(start.t3_expiries),
            duration: at.saturating_sub(start.at),
        };
        self.stopped = Some(probed.clone());
        BesideStep::Stopped(probed)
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

/// FR-148 P3-2 — the padding a probe beside a stream writes at most, bytes:
/// what its targets add above the stream's `start` (bytes a second) over the
/// rounds they take to reach `top` (bytes a second), a quarter more a round,
/// each round the least round trip and [`STANDING`] long ([`QUEUE_FLOOR`]
/// where no least is given); never more than D38's [`BUDGET`]. It is P3's
/// design's per-probe budget (§2.1), "the target curve's surplus over its
/// planned rounds", counted to the round whose target reaches the top: from
/// 2 Mbit/s to three times that at 100 ms, 145 kB; from 0.4 Mbit/s to twice
/// that at 250 ms, 42 kB (the design wrote 130 and 22, counting the rounds
/// to the round before).
pub fn padding_budget(start: u64, top: u64, least: Duration) -> u64 {
    let round = if least > Duration::ZERO {
        least
    } else {
        QUEUE_FLOOR
    } + STANDING;
    let (mut target, mut sum) = (start, 0_u64);
    for _ in 0..PLANNED_ROUNDS {
        target = grow(target);
        sum = sum.saturating_add(bytes_in(target.saturating_sub(start), round));
        if target >= top || sum >= BUDGET {
            break;
        }
    }
    sum.min(BUDGET)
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
