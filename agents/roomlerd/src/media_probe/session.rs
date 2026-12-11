// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-148 P3-3 (D94): when a probe runs in a session, a pure scheduler.
//!
//! Under `path_probe=session` the probe task goes on after the first frame
//! (`media_probe::run_session`). At each of its idle ticks it reads what the
//! pump last published ([`Terms`]) and asks [`Schedule::decide`] whether a
//! probe starts. Two predicates must hold (P3's design §2.1):
//! - **a want** ([`wants`]): the plan would use a rate the model has not shown
//!   the path carries. Each want names the most the plan would use, its top,
//!   and counts only while the top passes the low edge (the floor where there
//!   is none) by 15 %; a fresh high edge bounds every top but W-stale's.
//! - **room** ([`room`]): the stream has room to spare, R1 to R8, each term
//!   read from what the pump published, the "lately" terms over [`QUIET`].
//!
//! Then R9, the task's own: one closed sample of room ([`ROOM_HOLD`]), two
//! unfenced viewer windows since the last span ([`CLEAR_WINDOWS`]), the
//! interval since the last probe's end ([`INTERVAL_MIN`] doubling to
//! [`INTERVAL_MAX`] while probes leave the edges where they were, back to the
//! least on a new want, or a change of the pair, the association or the
//! least), and the minute's byte budget ([`MINUTE_SHARE_PCT`] of what the
//! association delivered in the last [`MINUTE`]; the first W-open probe is
//! exempt once). Nothing here reads a clock, a lock or the pump: the cells
//! drive it with values.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

use bytes::Bytes;

use super::{
    End, Handles, Lifetime, LineContext, Link, ProbeState, ProbeWriter, Reach, SPAN, TICK,
    Unopened, WindowCalls,
};
use crate::media_train::beside::{
    Beside, BesideStep, Ended, Event, Events, Exit, Exited, Given, Noise, Probed, Seen,
    judged_span, padding_budget,
};
use crate::media_train::{Pacing, Stop};

/// The interval's least, from a probe's end to the next start (D94).
pub const INTERVAL_MIN: Duration = Duration::from_secs(4);
/// The interval's most: it doubles up to this while probes leave the edges
/// where they were (D94).
pub const INTERVAL_MAX: Duration = Duration::from_secs(64);
/// The "lately" of the room terms R3 to R5 and R7, and the quiet after a
/// probe that a viewer, a loss, a stall or a carrier move ended (§2.1).
pub const QUIET: Duration = Duration::from_secs(10);
/// Room holds for one closed delivery sample before a probe starts
/// (`media_delivery::SAMPLE_MIN`).
pub const ROOM_HOLD: Duration = crate::media_delivery::SAMPLE_MIN;
/// Unfenced viewer windows between one span's end and the next span's start:
/// the shadow model keeps reading the stream (§4, D86's fences).
pub const CLEAR_WINDOWS: u32 = 2;
/// The minute's byte budget: this share of the bytes the association
/// delivered over [`MINUTE`] (D41: a constant, no knob).
pub const MINUTE_SHARE_PCT: u64 = 3;
pub const MINUTE: Duration = Duration::from_secs(60);
/// A want counts while its top passes the low edge by this, percent: the
/// scheduler never probes for a 5 % gain.
const WANT_OVER_PCT: u64 = 115;
/// An edge within this share of where it was has not moved, percent.
const HELD_PCT: u64 = 5;
/// The least moved: by more than this share, percent.
const LEAST_MOVED_PCT: u64 = 20;
/// R2: a queue over the least under this is no queue (the train's
/// `QUEUED`, 10 ms).
pub const NO_QUEUE: Duration = Duration::from_millis(10);
/// R6: a key frame handed within the least and this is too recent (S).
pub const KEY_FRAME_AFTER: Duration = crate::media_inflight::SLACK;
/// W-stale: the high edge has passed three quarters of its TTL.
pub const STALE_AFTER: Duration = Duration::from_secs(45);

/// A want: why the plan would use more than the model has shown (§2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// No measured reading on this association yet.
    Open,
    /// The encoder pinned at a ceiling that is no measurement.
    Rate,
    /// The frame-rate grant refused a viewer's ask for want of rate.
    Fps,
    /// The geometry below native for want of rate.
    Dims,
    /// The slow-link profile in force.
    Profile,
    /// The high edge near its TTL, under the content's bound, the encoder
    /// pinned under it.
    Stale,
}

impl Want {
    pub const ALL: [Want; 6] = [
        Want::Open,
        Want::Rate,
        Want::Fps,
        Want::Dims,
        Want::Profile,
        Want::Stale,
    ];

    pub fn word(self) -> &'static str {
        match self {
            Want::Open => "open",
            Want::Rate => "rate",
            Want::Fps => "fps",
            Want::Dims => "dims",
            Want::Profile => "profile",
            Want::Stale => "stale",
        }
    }

    fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

/// The wants that stand, as bits of [`Want`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WantSet(u8);

impl WantSet {
    pub fn has(self, w: Want) -> bool {
        self.0 & w.bit() != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// A want stands now that did not before.
    pub fn gained(self, before: WantSet) -> bool {
        self.0 & !before.0 != 0
    }

    /// The first want that stands, for the line.
    pub fn first(self) -> Option<Want> {
        Want::ALL.into_iter().find(|&w| self.has(w))
    }

    fn add(&mut self, w: Want) {
        self.0 |= w.bit();
    }
}

/// What the pump publishes at each heartbeat for the probe task (§2.1: the
/// pump computes, the task decides; neither waits for the other). Rates are
/// bits a second of SCTP payload (D42).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Terms {
    /// The in-flight budget's switch as the pump read it: `off` runs no probe
    /// (D94's E6, `budget_off`).
    pub budget_on: bool,
    /// W-open: a closed sample or a probe's reading on this association.
    pub measured: bool,
    /// W-open's top: the plan's opening ceiling.
    pub opening_bps: Option<u64>,
    /// W-rate: the encoder is pinned at the resolved ceiling (two windows
    /// at 90 % or more of it), the ceiling, and the content's bound.
    pub pinned: bool,
    pub ceiling_bps: Option<u64>,
    pub content_bps: Option<u64>,
    /// W-fps, W-dims, W-profile: each one's top where it stands.
    pub fps_top: Option<u64>,
    pub dims_top: Option<u64>,
    pub profile_top: Option<u64>,
    /// The bracket's low edge, or the floor where there is none.
    pub low_bps: Option<u64>,
    /// The bracket's high edge while it is fresh, and its age.
    pub high: Option<(u64, Duration)>,
    /// R1: the last closed sample was application-limited.
    pub app_limited: bool,
    /// R2: the last closed sample's least delay over the session's least;
    /// `None` where it did not count, which shows no queue.
    pub queue: Option<Duration>,
    /// R3: the budget held lately, or stood in a still span since the last
    /// heartbeat (R6's latch); and the last heartbeat that read one.
    pub held_lately: bool,
    pub stalled: bool,
    pub still_at: Option<Instant>,
    /// R4: the last change of SCTP's loss counts.
    pub loss_at: Option<Instant>,
    /// R5: the viewer's last key-frame ask or struggling bit.
    pub viewer_at: Option<Instant>,
    /// R6: the last key frame handed, and one requested or due.
    pub key_frame_at: Option<Instant>,
    pub key_frame_pending: bool,
    /// R7: the last change of the pair or the association, and a transport
    /// flip pending.
    pub carrier_at: Option<Instant>,
    pub flip_pending: bool,
    /// Counts each change of the pair or the association: a change resets
    /// the interval.
    pub carrier_gen: u64,
    /// The session's least acknowledgement delay (the budget's).
    pub least: Option<Duration>,
    /// The stream's rate (the budget's), and its next frame at its recent
    /// size, bytes.
    pub rate_bps: Option<u64>,
    pub frame: u64,
    /// FR-148 D95 (R1″) — the acknowledgement clock's newest figure (the
    /// budget's, `media_inflight::Budget::newest`): the bytes the stream's
    /// acknowledgements delivered over the budget's last window, and the
    /// window. A probe's pipe starts from it; none before a whole window.
    pub newest: Option<(u64, Duration)>,
    /// Viewer windows closed unfenced since the last span's end, the
    /// open-time train's or a probe's; `u32::MAX` before any span.
    pub clear_windows: u32,
    /// The bytes the association delivered over the last [`MINUTE`], from
    /// the sampler's closed samples: the minute's budget is its share.
    pub delivered: u64,
}

/// `a` at least `pct` percent of `b`.
fn at_least(a: u64, pct: u64, b: u64) -> bool {
    u128::from(a) * 100 >= u128::from(b) * u128::from(pct)
}

/// The wants that stand and their top, the most of their tops (§2.1).
pub fn wants(t: &Terms) -> (WantSet, Option<u64>) {
    let fresh_high = t.high.map(|(bps, _)| bps);
    let counts = |top: u64| {
        top > 0
            && t.low_bps
                .is_none_or(|low| at_least(top, WANT_OVER_PCT, low))
    };
    let bounded = |top: u64| fresh_high.map_or(top, |high| top.min(high));
    let mut set = WantSet::default();
    let mut most: Option<u64> = None;
    let mut stand = |w: Want, top: Option<u64>, bound: bool| {
        if let Some(top) = top.map(|top| if bound { bounded(top) } else { top })
            && counts(top)
        {
            set.add(w);
            most = Some(most.map_or(top, |m| m.max(top)));
        }
    };
    stand(
        Want::Open,
        (!t.measured).then_some(t.opening_bps).flatten(),
        true,
    );
    let rate_top = match (t.pinned, t.ceiling_bps, t.content_bps) {
        (true, Some(ceiling), Some(content))
            if at_least(content, WANT_OVER_PCT, ceiling)
                && fresh_high
                    .is_none_or(|high| !at_least(ceiling, 100, high * 100 / WANT_OVER_PCT)) =>
        {
            Some(content.min(ceiling.saturating_mul(2)))
        }
        _ => None,
    };
    stand(Want::Rate, rate_top, true);
    stand(Want::Fps, t.fps_top, true);
    stand(Want::Dims, t.dims_top, true);
    stand(Want::Profile, t.profile_top, true);
    let stale_top = match (t.high, t.content_bps, t.ceiling_bps) {
        (Some((high, age)), Some(content), Some(ceiling))
            if age >= STALE_AFTER && high < content && t.pinned && ceiling <= high =>
        {
            Some(content.min(high.saturating_mul(3) / 2))
        }
        _ => None,
    };
    stand(Want::Stale, stale_top, false);
    (set, most)
}

/// Why no probe runs, the first that holds (the `path probe` line's `why`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// `inflight_budget=off`: the budget's readings do not exist (E6).
    BudgetOff,
    R1AppLimited,
    R2Queue,
    R3Held,
    R3Stalled,
    R3Still,
    R4Loss,
    R5Viewer,
    R6KeyFrame,
    R7Carrier,
    R7Flip,
    R8Control,
    /// Room has not held for one closed sample yet.
    RoomHold,
    /// A probe that a viewer, a loss, a stall or a carrier move ended, lately.
    Quiet,
    /// Two unfenced viewer windows have not closed since the last span.
    Fenced,
    /// `rc-probe` or the association's handles were not there to probe on.
    NoChannel,
    /// The last probe's reading has not reached the model yet.
    Folding,
    /// The interval since the last probe has not passed.
    Interval,
    /// The minute's byte budget has no room for a probe.
    MinuteBudget,
    /// No rate to start from, no least, or no figure of what the stream
    /// delivered (D95): the budget has not read the association yet, or not
    /// over a whole window.
    NoRate,
    /// The leader's skip at the session's open (D40, D92, `budget_on` aside):
    /// the task never started. Its word is the train line's.
    Entry(&'static str),
}

impl Why {
    pub fn word(self) -> &'static str {
        match self {
            Why::BudgetOff => "budget_off",
            Why::R1AppLimited => "backlogged",
            Why::R2Queue => "queue",
            Why::R3Held => "held",
            Why::R3Stalled => "stalled",
            Why::R3Still => "still",
            Why::R4Loss => "loss",
            Why::R5Viewer => "viewer",
            Why::R6KeyFrame => "key_frame",
            Why::R7Carrier => "carrier",
            Why::R7Flip => "flip",
            Why::R8Control => "control",
            Why::RoomHold => "room_hold",
            Why::Quiet => "quiet",
            Why::Fenced => "fenced",
            Why::NoChannel => "no_channel",
            Why::Folding => "folding",
            Why::Interval => "interval",
            Why::MinuteBudget => "minute_budget",
            Why::NoRate => "no_rate",
            Why::Entry(word) => word,
        }
    }
}

/// Whether `at` lies within `d` before `now`.
fn within(at: Option<Instant>, d: Duration, now: Instant) -> bool {
    at.is_some_and(|at| now.saturating_duration_since(at) < d)
}

/// The room terms R1 to R8 (§2.1), the first that fails; `Ok` when the
/// stream has room to spare. `control_idle` is the task's own read of the
/// control channel (R8).
pub fn room(t: &Terms, now: Instant, control_idle: bool) -> Result<(), Why> {
    let least = t.least.unwrap_or_default();
    let checks = [
        (!t.app_limited, Why::R1AppLimited),
        (t.queue.is_some_and(|q| q >= NO_QUEUE), Why::R2Queue),
        (t.held_lately, Why::R3Held),
        (t.stalled, Why::R3Stalled),
        (within(t.still_at, QUIET, now), Why::R3Still),
        (within(t.loss_at, QUIET, now), Why::R4Loss),
        (within(t.viewer_at, QUIET, now), Why::R5Viewer),
        (
            t.key_frame_pending || within(t.key_frame_at, least + KEY_FRAME_AFTER, now),
            Why::R6KeyFrame,
        ),
        (within(t.carrier_at, QUIET, now), Why::R7Carrier),
        (t.flip_pending, Why::R7Flip),
        (!control_idle, Why::R8Control),
    ];
    match checks.into_iter().find(|&(fails, _)| fails) {
        Some((_, why)) => Err(why),
        None => Ok(()),
    }
}

/// How a probe's reading moved the bracket, as the sampler that folded it
/// read the edges before and after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moved {
    /// An edge rose by more than 5 %, appeared, or a high edge was cleared:
    /// the interval goes back to its least.
    Raised,
    /// Both edges within 5 % of where they were: the interval doubles.
    Held,
    /// An edge fell by more than 5 %: the interval stays.
    Lowered,
    /// The reading reached no model (void, or folded nothing): the interval
    /// stays.
    None,
}

impl Moved {
    pub fn word(self) -> &'static str {
        match self {
            Moved::Raised => "raised",
            Moved::Held => "held",
            Moved::Lowered => "lowered",
            Moved::None => "none",
        }
    }

    /// The verdict of edges `before` and `after`: `(low, high)` each.
    pub fn of(before: (Option<u64>, Option<u64>), after: (Option<u64>, Option<u64>)) -> Self {
        let edge = |b: Option<u64>, a: Option<u64>| match (b, a) {
            (None, None) => 0,
            (None, Some(_)) => 1,
            (Some(_), None) => -1,
            (Some(b), Some(a)) if a.abs_diff(b) * 100 <= b * HELD_PCT => 0,
            (Some(b), Some(a)) if a > b => 1,
            _ => -1,
        };
        let low = edge(before.0, after.0);
        // A cleared high edge was refuted by a delivery over it: the path
        // carried more, as a raised edge says.
        let high = match (before.1, after.1) {
            (Some(_), None) => 1,
            (b, a) => edge(b, a),
        };
        match (low, high) {
            (0, 0) => Moved::Held,
            (l, h) if l > 0 || h > 0 => Moved::Raised,
            _ => Moved::Lowered,
        }
    }
}

/// What [`Schedule::decide`] answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// No want stands: nothing to say.
    Idle,
    /// A want stands and no probe runs, and why.
    Skip(Why, WantSet),
    /// Start a probe from `given`, for these wants.
    Probe(Given, WantSet),
}

/// R9 and the rest of the task's own state between probes (§2.1).
#[derive(Debug, Clone)]
pub struct Schedule {
    interval: Duration,
    last_end: Option<Instant>,
    /// The wants at the last decision, for a new want's reset.
    wants: WantSet,
    carrier_gen: u64,
    /// The least when the interval was last set.
    least: Option<Duration>,
    room_since: Option<Instant>,
    quiet_until: Option<Instant>,
    /// Padding written by each probe, and when: the minute's share.
    padding: VecDeque<(Instant, u64)>,
    /// The first W-open probe is exempt from the minute's budget once.
    open_spent: bool,
    /// The last probe's reading has not reached the model yet.
    folding: bool,
}

impl Default for Schedule {
    fn default() -> Self {
        Self::new()
    }
}

impl Schedule {
    pub fn new() -> Self {
        Self {
            interval: INTERVAL_MIN,
            last_end: None,
            wants: WantSet::default(),
            carrier_gen: 0,
            least: None,
            room_since: None,
            quiet_until: None,
            padding: VecDeque::new(),
            open_spent: false,
            folding: false,
        }
    }

    /// The interval now.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// The padding the probes wrote over the minute to `now`.
    pub fn padding_in_minute(&mut self, now: Instant) -> u64 {
        while self
            .padding
            .front()
            .is_some_and(|&(at, _)| now.saturating_duration_since(at) >= MINUTE)
        {
            self.padding.pop_front();
        }
        self.padding.iter().map(|&(_, b)| b).sum()
    }

    /// The decision at `now`, from what the pump published, the task's read
    /// of control, and what the association delivered over the last minute,
    /// bytes. A reset of the interval (a new want, a new pair or association,
    /// the least moved by more than 20 %) is applied here, before the
    /// interval is read.
    pub fn decide(
        &mut self,
        now: Instant,
        t: &Terms,
        control_idle: bool,
        delivered_in_minute: u64,
    ) -> Decision {
        let (set, top) = wants(t);
        let gained = set.gained(self.wants);
        self.wants = set;
        if gained {
            self.interval = INTERVAL_MIN;
        }
        if t.carrier_gen != self.carrier_gen {
            self.carrier_gen = t.carrier_gen;
            self.interval = INTERVAL_MIN;
        }
        if let (Some(was), Some(least)) = (self.least, t.least)
            && least.abs_diff(was).as_micros() * 100 > was.as_micros() * u128::from(LEAST_MOVED_PCT)
        {
            self.interval = INTERVAL_MIN;
            self.least = Some(least);
        }
        if self.least.is_none() {
            self.least = t.least;
        }
        let room = room(t, now, control_idle);
        if room.is_ok() {
            self.room_since.get_or_insert(now);
        } else {
            self.room_since = None;
        }
        let Some(top) = top.filter(|_| !set.is_empty()) else {
            return Decision::Idle;
        };
        let skip = |why| Decision::Skip(why, set);
        if !t.budget_on {
            return skip(Why::BudgetOff);
        }
        if let Err(why) = room {
            return skip(why);
        }
        if self
            .room_since
            .is_some_and(|since| now.saturating_duration_since(since) < ROOM_HOLD)
        {
            return skip(Why::RoomHold);
        }
        if self.quiet_until.is_some_and(|until| now < until) {
            return skip(Why::Quiet);
        }
        if self.folding {
            return skip(Why::Folding);
        }
        if t.clear_windows < CLEAR_WINDOWS {
            return skip(Why::Fenced);
        }
        if self
            .last_end
            .is_some_and(|end| now.saturating_duration_since(end) < self.interval)
        {
            return skip(Why::Interval);
        }
        let (Some(rate_bps), Some(least), Some(delivered)) = (t.rate_bps, t.least, t.newest) else {
            return skip(Why::NoRate);
        };
        let given = Given {
            rate_bps,
            least,
            top_bps: top,
            delivered,
            // FR-148 D96: the task's own read at rest ([`RestNoise`]),
            // which it sets before the probe starts ([`run`]).
            noise: None,
        };
        let exempt = set.has(Want::Open) && !self.open_spent;
        // R2 under D95: the plan the probe itself makes (`Beside::new`),
        // from the same start pipe.
        let cost = padding_budget(delivered, top / 8, least);
        let spent = self.padding_in_minute(now);
        let share = delivered_in_minute.saturating_mul(MINUTE_SHARE_PCT) / 100;
        if !exempt && spent.saturating_add(cost) > share {
            return skip(Why::MinuteBudget);
        }
        if set.has(Want::Open) {
            self.open_spent = true;
        }
        Decision::Probe(given, set)
    }

    /// A probe ended at `at`, having written `padding` bytes; `quiet` when a
    /// viewer, a loss, a stall or a carrier move ended it. Its reading goes
    /// to the model next: no probe starts before [`Self::folded`].
    pub fn ended(&mut self, at: Instant, padding: u64, quiet: bool) {
        self.last_end = Some(at);
        self.padding.push_back((at, padding));
        if quiet {
            self.quiet_until = Some(at + QUIET);
        }
        self.room_since = None;
        self.folding = true;
    }

    /// The last reading reached the model, and moved it so: a raise brings
    /// the interval back to its least, edges held double it up to its most,
    /// and anything else leaves it.
    pub fn folded(&mut self, moved: Moved) {
        self.folding = false;
        match moved {
            Moved::Raised => self.interval = INTERVAL_MIN,
            Moved::Held => self.interval = (self.interval * 2).min(INTERVAL_MAX),
            Moved::Lowered | Moved::None => {}
        }
    }
}

/// FR-148 D96 — the spans at rest the path's noise is the median of: the
/// last this many.
pub const NOISE_SPANS: usize = 64;
/// FR-148 D96 — the fewest spans at rest the path's noise is read from:
/// under this many a probe has none, and the slack of one message.
pub const NOISE_SPANS_MIN: usize = 16;

/// FR-148 D96 — the path's noise, N, as the task reads it at rest: the
/// least sample of each span of [`judged_span`] over the least, the median
/// over the last [`NOISE_SPANS`]. At rest a span holds the stream's frames
/// alone, and its least sample is a frame's first pair or a lone packet,
/// which waited in no queue of the probe's: what it stands over the least
/// is the path's own noise.
///
/// FR-148 D96: a span's least is one take of the gauges' span word
/// (`GaugeReader::take_span`), the least sample of every SACK since the take
/// before. The task takes it at each span's end, and that take opens the
/// next span, so it wakes once a span at rest. The word is its own: the
/// delivery sampler's take stays the one take of the gauges' least (FR-148
/// P0), and the probe's takes are of that least, not this word. A probe cuts
/// the span it finds open, and the first take after it opens a span and
/// counts nothing: the word then holds the probe's samples and its drain's.
/// A carrier move forgets every span. Plain values in, so the cells drive
/// it.
#[derive(Debug, Default, Clone)]
pub struct RestNoise {
    /// The span being read: its start and its length; `None` before the
    /// first take, and after a probe or a carrier move.
    open: Option<(Instant, Duration)>,
    /// The least sample of each closed span, oldest first.
    spans: VecDeque<Duration>,
    carrier_gen: u64,
}

impl RestNoise {
    /// When the task takes the span's word next: the open span's end; `None`
    /// with none open, where the next take opens one.
    pub fn due(&self) -> Option<Instant> {
        self.open.map(|(start, length)| start + length)
    }

    /// A take of the span's word at `now`: `sample`, its least sample since
    /// the take before, `None` where no SACK gave one; and the session's
    /// least, which sets the next span's length (no span before it). At the
    /// open span's end the take is that span's least, and a span with no
    /// sample, a still screen's, is no span; a take with none open, or
    /// before its end, counts nothing. The next span opens at `now`.
    pub fn took(&mut self, now: Instant, sample: Option<Duration>, least: Option<Duration>) {
        if let (Some(due), Some(sample)) = (self.due(), sample)
            && now >= due
        {
            if self.spans.len() == NOISE_SPANS {
                self.spans.pop_front();
            }
            self.spans.push_back(sample);
        }
        self.open = least.map(|least| (now, judged_span(least)));
    }

    /// A probe starts: the span open is cut, and the first take after the
    /// probe only opens one.
    pub fn cut(&mut self) {
        self.open = None;
    }

    /// The carrier as the terms count its moves: a move forgets every span.
    pub fn carrier(&mut self, carrier_gen: u64) {
        if carrier_gen != self.carrier_gen {
            self.carrier_gen = carrier_gen;
            self.spans.clear();
            self.cut();
        }
    }

    /// The spans read so far, at most [`NOISE_SPANS`].
    pub fn spans(&self) -> usize {
        self.spans.len()
    }

    /// N: the median of the spans' least samples over `least`, the probe's,
    /// the lower of the two middle ones; `None` under [`NOISE_SPANS_MIN`]
    /// spans.
    pub fn noise(&self, least: Duration) -> Option<Duration> {
        if self.spans.len() < NOISE_SPANS_MIN {
            return None;
        }
        let mut over: Vec<Duration> = self.spans.iter().map(|s| s.saturating_sub(least)).collect();
        over.sort_unstable();
        Some(over[(over.len() - 1) / 2])
    }
}

/// FR-148 P3-3 — what the pump knows at its heartbeat that its sampler does
/// not (§2.1's sources): the transport its plan reads, the resolved ceiling
/// it last applied, the slow-link profile, a key frame requested or a rebuild
/// due, and a transport flip seen and not yet settled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Plan {
    pub constrained: bool,
    pub ceiling_bps: u32,
    pub profile: bool,
    pub key_frame_pending: bool,
    pub flip_pending: bool,
}

/// The windows the governor closed and its last close, and the last close at
/// which the viewer said it struggles (`RateGovernor::viewer_windows`).
pub type WindowCount = (u64, Instant, Option<Instant>);

/// FR-148 P3-3 — the sampler's side of the terms: the facts it keeps between
/// heartbeats, read into [`Terms`] at each. Plain values in, plain values
/// out, so the cells drive it with numbers.
#[derive(Debug, Default)]
pub struct Watch {
    plan: Plan,
    key_frame_at: Option<Instant>,
    /// The last closed sample: application-limited, and its standing queue.
    sample: Option<(bool, Option<Duration>)>,
    /// The bytes each closed sample delivered, for the minute's budget.
    minute: VecDeque<(Instant, u64)>,
    carrier_at: Option<Instant>,
    carrier_gen: u64,
    /// The loss count and the asks as first read, then when each last
    /// changed: the first read is no change.
    loss: Option<(u64, Option<Instant>)>,
    still_at: Option<Instant>,
    asks: Option<(u32, Option<Instant>)>,
    pinned: u8,
    /// The span end the clear windows count from, the windows closed at the
    /// first look after it, and whether the window it ended in had closed.
    clear_from: Option<(Instant, u64, bool)>,
}

/// What the budget said at a heartbeat, as plain values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BudgetRead {
    pub rate_bps: Option<u64>,
    /// D95 (R1″): the newest figure, bytes over the window.
    pub newest: Option<(u64, Duration)>,
    pub least: Option<Duration>,
    pub held_lately: bool,
    /// R6: a still span since the last heartbeat (`Budget::take_stalled`),
    /// not only at the last step.
    pub stalled: bool,
    pub loss: Option<u64>,
}

/// The rest of a heartbeat's read, beside the budget's.
#[derive(Debug, Clone, Copy, Default)]
pub struct Beat {
    pub budget_on: bool,
    /// A closed sample counted on this association, or a reading folded.
    pub measured: bool,
    pub applied_bps: u32,
    /// The bracket's edges and the floor, as the governor's view has them;
    /// the high edge with its age.
    pub low_bps: Option<u64>,
    pub high: Option<(u64, Duration)>,
    pub floor_bps: Option<u64>,
    pub windows: Option<WindowCount>,
    /// The viewer's key-frame asks so far (`SessionCounters::keyframe_asks`).
    pub asks: u32,
    /// The latest span's end, `Some(None)` while it is open.
    pub span_end: Option<Option<Instant>>,
    pub frame: u64,
}

impl Plan {
    /// The pump's facts, in the order the pumps hand them: the transport, the
    /// resolved ceiling (`u32::MAX`, the VP9-444 pump's direct cap, is none),
    /// the slow-link profile, a key frame pending, a flip pending.
    pub fn of(
        constrained: bool,
        ceiling_bps: u32,
        profile: bool,
        key_frame: bool,
        flip: bool,
    ) -> Self {
        Self {
            constrained,
            ceiling_bps: if ceiling_bps == u32::MAX {
                0
            } else {
                ceiling_bps
            },
            profile,
            key_frame_pending: key_frame,
            flip_pending: flip,
        }
    }
}

impl Watch {
    pub fn note_plan(&mut self, plan: Plan) {
        self.plan = plan;
    }

    pub fn note_key_frame(&mut self, at: Instant) {
        self.key_frame_at = Some(at);
    }

    /// A closed sample at `at`: whether it ran the queue empty, its standing
    /// queue where it counted, and the bytes it delivered.
    pub fn note_sample(
        &mut self,
        at: Instant,
        app_limited: bool,
        standing: Option<Duration>,
        bytes: u64,
    ) {
        self.sample = Some((app_limited, standing));
        self.minute.push_back((at, bytes));
    }

    /// A new selected pair or a new association: the carrier moved.
    pub fn note_carrier(&mut self, at: Instant) {
        self.carrier_at = Some(at);
        self.carrier_gen = self.carrier_gen.wrapping_add(1);
        self.sample = None;
    }

    /// The terms at `now`, from what the heartbeat read.
    pub fn terms(&mut self, now: Instant, b: BudgetRead, beat: Beat) -> Terms {
        while self
            .minute
            .front()
            .is_some_and(|&(at, _)| now.saturating_duration_since(at) >= MINUTE)
        {
            self.minute.pop_front();
        }
        if let Some(count) = b.loss {
            self.loss = Some(changed(self.loss, count, now));
        }
        if b.stalled {
            self.still_at = Some(now);
        }
        self.asks = Some(changed(self.asks, beat.asks, now));
        let ceiling = u64::from(self.plan.ceiling_bps);
        let pinned_now = ceiling > 0 && u64::from(beat.applied_bps) * 100 >= ceiling * 90;
        self.pinned = if pinned_now {
            self.pinned.saturating_add(1)
        } else {
            0
        };
        let (clear_windows, struggling_at) = self.clear(&beat);
        let viewer_at = match (self.asks.and_then(|(_, at)| at), struggling_at) {
            (Some(a), Some(s)) => Some(a.max(s)),
            (a, s) => a.or(s),
        };
        let content = if self.plan.constrained {
            u64::from(crate::encode::relay_max_hi_bps()).max(ceiling)
        } else {
            ceiling
        };
        Terms {
            budget_on: beat.budget_on,
            measured: beat.measured,
            opening_bps: (ceiling > 0).then_some(ceiling),
            pinned: self.pinned >= 2,
            ceiling_bps: (ceiling > 0).then_some(ceiling),
            content_bps: (ceiling > 0).then_some(content),
            fps_top: None,
            dims_top: None,
            profile_top: self
                .plan
                .profile
                .then(|| u64::from(crate::encode::rate_profile::slow_link_profile_bps())),
            low_bps: beat.low_bps.or(beat.floor_bps),
            high: beat.high,
            app_limited: self.sample.is_some_and(|(app, _)| app),
            queue: self.sample.and_then(|(_, q)| q),
            held_lately: b.held_lately,
            stalled: b.stalled,
            still_at: self.still_at,
            loss_at: self.loss.and_then(|(_, at)| at),
            viewer_at,
            key_frame_at: self.key_frame_at,
            key_frame_pending: self.plan.key_frame_pending,
            carrier_at: self.carrier_at,
            flip_pending: self.plan.flip_pending,
            carrier_gen: self.carrier_gen,
            least: b.least,
            rate_bps: b.rate_bps,
            frame: beat.frame,
            newest: b.newest,
            clear_windows,
            delivered: self.minute.iter().map(|&(_, bytes)| bytes).sum(),
        }
    }

    /// The unfenced windows closed since the latest span's end, and the last
    /// struggling close. Before any span: as many as a probe needs.
    fn clear(&mut self, beat: &Beat) -> (u32, Option<Instant>) {
        let Some((count, last_close, struggling_at)) = beat.windows else {
            return (0, None);
        };
        let n = match beat.span_end {
            None => u32::MAX,
            Some(None) => 0,
            Some(Some(end)) => {
                let from = match self.clear_from {
                    Some(from) if from.0 == end => from,
                    _ => *self.clear_from.insert((end, count, last_close >= end)),
                };
                let closed = count.saturating_sub(from.1);
                let clear = if from.2 {
                    closed
                } else {
                    closed.saturating_sub(1)
                };
                u32::try_from(clear).unwrap_or(u32::MAX)
            }
        };
        (n, struggling_at)
    }
}

/// A count as first read, then when it last changed: the first read is no
/// change.
fn changed<T: PartialEq>(
    was: Option<(T, Option<Instant>)>,
    now_count: T,
    now: Instant,
) -> (T, Option<Instant>) {
    match was {
        None => (now_count, None),
        Some((count, at)) if count == now_count => (count, at),
        Some(_) => (now_count, Some(now)),
    }
}

/// The latest probe's span, as [`super::ProbeState::fence`] answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub(crate) start: Instant,
    pub(crate) end: Option<Instant>,
    /// The target the span lends the in-flight budget while it is open (D94's
    /// lending rule): the probe's latest round's.
    pub(crate) lent_bps: u64,
}

/// What the probe task and the pump's sampler share, under the probe state's
/// one lock: the terms the sampler published, the latest span, a reading the
/// sampler has not folded yet, and its verdict on the last it folded.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    pub(crate) terms: Option<Terms>,
    pub(crate) span: Option<Span>,
    pub(crate) reading: Option<Probed>,
    pub(crate) moved: Option<Moved>,
}

/// How often the task reads the terms while no probe runs.
pub const IDLE_TICK: Duration = Duration::from_millis(250);
/// A skip line at most this often: 360 a session hour at most.
pub const SKIP_EVERY: Duration = crate::media_delivery::LINE_EVERY;
/// The line's message, which a field read greps for.
pub const LINE: &str = "path probe (FR-148 P3-3)";

/// One `path probe` line: a probe that ran, or a want that stands with no
/// probe, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeLine {
    pub session_id: bson::oid::ObjectId,
    pub pump: crate::media_delivery::Pump,
    pub wants: WantSet,
    pub interval: Duration,
    pub form: LineForm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineForm {
    Skipped(Why),
    Ran(Ran),
}

/// What a probe that ran wrote and read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub stop: &'static str,
    pub start_bps: u64,
    pub target_bps: u64,
    /// D95 — the pipe's rate at the stop ([`Probed::pipe_bps`]).
    pub pipe_bps: u64,
    pub low_bps: u64,
    pub high_bps: Option<u64>,
    /// The edges' verdict, once the sampler folded the reading.
    pub moved: Option<Moved>,
    /// The most the span lent the budget.
    pub lent_bps: u64,
    /// The padding written, and the SCTP packets that carried it: more on the
    /// wire than written is retransmission.
    pub written: u64,
    pub wire_bytes: u64,
    pub rounds: u32,
    /// FR-148 D96 — the path's noise the probe was given.
    pub noise: Noise,
    pub duration_ms: u64,
    /// FR-148 D98 — the spacing of the probe's steps, the median and the
    /// most, µs: a lab read tells a coarse step by it.
    pub step_us: (u64, u64),
    /// FR-148 D98 — the windows the acknowledgement clock's gaps opened, and
    /// their length within the probe, ms.
    pub windows: (u32, u64),
    /// FR-148 D98 — the samples the windows refused.
    pub refused: u32,
}

/// FR-148 D98 — the steps' spacing as the line writes it, `step_ms`: the
/// median and the most, ms to a tenth (`2.3/9.8`).
struct StepMs((u64, u64));

impl std::fmt::Display for StepMs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tenth = |us: u64| us % 1_000 / 100;
        let (a, b) = self.0;
        write!(f, "{}.{}/{}.{}", a / 1_000, tenth(a), b / 1_000, tenth(b))
    }
}

/// FR-148 D98 — the windows as the line writes them, `windows`: how many,
/// and their ms (`1/142`).
struct GapWindows((u32, u64));

impl std::fmt::Display for GapWindows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.0.0, self.0.1)
    }
}

/// A duration in whole µs.
fn whole_us(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// The wants as the line names them: `open+rate`, or `none`.
struct Shown(WantSet);

impl std::fmt::Display for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            return f.write_str("none");
        }
        let mut sep = "";
        for w in Want::ALL.into_iter().filter(|&w| self.0.has(w)) {
            write!(f, "{sep}{}", w.word())?;
            sep = "+";
        }
        Ok(())
    }
}

pub fn emit(line: &ProbeLine) {
    let session_id = line.session_id;
    let pump = line.pump.word();
    let wants = Shown(line.wants);
    let interval_s = line.interval.as_secs();
    match &line.form {
        LineForm::Skipped(why) => tracing::info!(
            %session_id,
            pump = %pump,
            ran = false,
            wants = %wants,
            why = %why.word(),
            interval_s,
            "{LINE}"
        ),
        LineForm::Ran(r) => tracing::info!(
            %session_id,
            pump = %pump,
            ran = true,
            wants = %wants,
            stop = %r.stop,
            provenance = %super::PROVENANCE,
            start_bps = r.start_bps,
            target_bps = r.target_bps,
            pipe_bps = r.pipe_bps,
            low_bps = r.low_bps,
            high_bps = %super::OrNone(r.high_bps),
            moved = %super::OrNone(r.moved.map(Moved::word)),
            lent_bps = r.lent_bps,
            written = r.written,
            wire_bytes = r.wire_bytes,
            rounds = r.rounds,
            noise = %r.noise,
            duration_ms = r.duration_ms,
            interval_s,
            step_ms = %StepMs(r.step_us),
            windows = %GapWindows(r.windows),
            refused = r.refused,
            "{LINE}"
        ),
    }
}

/// The task's read of the control channel (R8): idle when nothing is queued
/// on it, or the session has none yet; a read that does not answer within
/// [`super::PAIR_READ`] is not idle.
async fn control_idle<L: Link>(link: &L) -> bool {
    let Some(control) = link.control().and_then(|weak| weak.upgrade()) else {
        return true;
    };
    tokio::select! {
        biased;
        n = control.buffered() => n == 0,
        () = tokio::time::sleep(super::PAIR_READ) => false,
    }
}

/// FR-148 D96 — the task's wait between two reads of the
/// terms, [`IDLE_TICK`]: while the association's handles are ready and the
/// session's least is known, a take of the span's word ([`RestNoise`]) at
/// each span's end, and one at once where no span is open, which opens one.
/// It wakes at a span's end and at the tick, nowhere else. `Err` once the
/// session ended.
async fn rest<L: Link>(
    link: &L,
    life: &Lifetime,
    noise: &mut RestNoise,
    least: Option<Duration>,
) -> Result<(), End> {
    let meters = match (link.handles(), least) {
        (Reach::Ready(handles), Some(_)) => Some(handles.meters),
        _ => None,
    };
    let until = Instant::now() + IDLE_TICK;
    loop {
        let now = Instant::now();
        if let Some(meters) = &meters
            && noise.due().is_none_or(|due| now >= due)
        {
            noise.took(now, meters.take_span().map(|s| s.delay), least);
        }
        if now >= until {
            return Ok(());
        }
        let wake = match (&meters, noise.due()) {
            (Some(_), Some(due)) => due.min(until),
            _ => until,
        };
        tokio::select! {
            biased;
            end = life.cancelled() => return Err(end),
            () = tokio::time::sleep_until(wake) => {}
        }
    }
}

/// FR-148 P3-3 — the session's probe task after the open: at each
/// [`IDLE_TICK`] it reads the terms the sampler published and asks the
/// [`Schedule`]; a probe runs beside the stream ([`beside`]), and its reading
/// waits in the state for the sampler, whose verdict sets the interval and
/// completes the probe's line. It ends with the session (its `life`), or when
/// the connection is gone. `writer` is the open-time train's `rc-probe`, where
/// one opened; the VP9-444 pump's task opens its own at its first probe.
pub(super) async fn run<L: Link>(
    link: &L,
    state: &ProbeState,
    life: &Lifetime,
    ctx: &LineContext,
    mut writer: Option<L::Writer>,
) -> End {
    let mut schedule = Schedule::new();
    let mut said: Option<Instant> = None;
    let mut owed: Option<ProbeLine> = None;
    let mut noise = RestNoise::default();
    let mut least = None;
    let end = loop {
        if let Err(end) = rest(link, life, &mut noise, least).await {
            break end;
        }
        if !link.alive() {
            break End::Gone;
        }
        if let Some(moved) = state.take_moved() {
            schedule.folded(moved);
            if let Some(mut line) = owed.take() {
                if let LineForm::Ran(r) = &mut line.form {
                    r.moved = Some(moved);
                }
                emit(&line);
            }
        }
        let Some(terms) = state.terms() else {
            continue;
        };
        least = terms.least;
        noise.carrier(terms.carrier_gen);
        let now = Instant::now();
        let control_idle = control_idle(link).await;
        let line = |wants, interval, form| ProbeLine {
            session_id: ctx.session_id,
            pump: ctx.pump,
            wants,
            interval,
            form,
        };
        match schedule.decide(now, &terms, control_idle, terms.delivered) {
            Decision::Idle => {}
            Decision::Skip(why, wants) => {
                if said.is_none_or(|at| now.saturating_duration_since(at) >= SKIP_EVERY) {
                    said = Some(now);
                    emit(&line(wants, schedule.interval(), LineForm::Skipped(why)));
                }
            }
            Decision::Probe(given, wants) => {
                // FR-148 D96: N from the spans read at rest, fixed for
                // the probe's life; the span open is cut.
                let given = Given {
                    noise: noise.noise(given.least),
                    ..given
                };
                noise.cut();
                match beside(link, state, life, &mut writer, given, &terms).await {
                    Err(end) => break end,
                    Ok(None) => {
                        schedule.ended(Instant::now(), 0, false);
                        schedule.folded(Moved::None);
                        emit(&line(
                            wants,
                            schedule.interval(),
                            LineForm::Skipped(Why::NoChannel),
                        ));
                    }
                    Ok(Some((probed, lent_bps, took))) => {
                        let quiet = matches!(
                            probed.ended,
                            Ended::Event(Event::Viewer | Event::Carrier)
                                | Ended::Stop(Stop::Loss | Stop::Stall)
                        );
                        schedule.ended(Instant::now(), probed.padding_bytes, quiet);
                        owed = Some(line(
                            wants,
                            schedule.interval(),
                            LineForm::Ran(Ran {
                                stop: probed.ended.as_str(),
                                start_bps: probed.start_bps,
                                target_bps: probed.target_bps,
                                pipe_bps: probed.pipe_bps,
                                low_bps: probed.low_bps,
                                high_bps: probed.high_bps,
                                moved: None,
                                lent_bps,
                                written: probed.padding_bytes,
                                wire_bytes: probed.wire_bytes,
                                rounds: probed.rounds,
                                noise: Noise::of(given.noise),
                                duration_ms: super::whole_ms(took),
                                step_us: (whole_us(probed.step_p50), whole_us(probed.step_max)),
                                windows: (probed.windows, super::whole_ms(probed.windows_len)),
                                refused: probed.refused,
                            }),
                        ));
                        state.note_session_reading(probed);
                    }
                }
            }
        }
    };
    if let Some(line) = owed.take() {
        emit(&line);
    }
    end
}

/// One probe beside the stream: the association's handles, `rc-probe` (opened
/// here at the first probe where no train opened it), the window's snapshot,
/// the pacer on, then a step of [`Beside`] each [`TICK`] until it stops; then
/// its [`exit_probe`], on every path, and the span until what it was offered
/// up to its last step, its padding among it, is acknowledged (R4,
/// [`span_drained`]), or its bound. `Ok(None)`: no handles or no channel,
/// nothing written. The reading, the most the span lent, and how long it
/// took.
async fn beside<L: Link>(
    link: &L,
    state: &ProbeState,
    life: &Lifetime,
    writer: &mut Option<L::Writer>,
    given: Given,
    at_start: &Terms,
) -> Result<Option<(Probed, u64, Duration)>, End> {
    let Handles {
        meters,
        pacer,
        windows,
    } = match link.handles() {
        Reach::Ready(handles) => handles,
        Reach::Gone => return Err(End::Gone),
        Reach::NotYet => return Ok(None),
    };
    if writer.is_none() {
        let opened = tokio::select! {
            biased;
            end = life.cancelled() => return Err(end),
            opened = link.open_probe() => opened,
            () = tokio::time::sleep(super::NO_CHANNEL) => return Ok(None),
        };
        match opened {
            Ok(w) => *writer = Some(w),
            Err(Unopened::Gone) => return Err(End::Gone),
            Err(Unopened::Refused) => return Ok(None),
        }
    }
    let Some(out) = writer.as_ref() else {
        return Ok(None);
    };
    let snapshot = tokio::select! {
        biased;
        end = life.cancelled() => return Err(end),
        snapped = windows.snapshot() => match snapped {
            Some(snapshot) => snapshot,
            None => return Err(End::Gone),
        },
        () = tokio::time::sleep(super::NO_SNAPSHOT) => return Ok(None),
    };
    let mut machine = Beside::new(meters.peek().max_payload, given);
    let message = Bytes::from(vec![0x7e; machine.message_len()]);
    let t0 = Instant::now();
    let pacing = Pacing::on(pacer.clone());
    let (mut first_write, mut lent, mut channel) = (None, 0_u64, false);
    let mut cancelled = None;
    let probed = loop {
        let terms = state.terms().unwrap_or(*at_start);
        let gauges = meters.take();
        let events = Events {
            viewer: terms.viewer_at != at_start.viewer_at,
            carrier: terms.carrier_gen != at_start.carrier_gen || terms.flip_pending,
            key_frame: terms.key_frame_pending || terms.key_frame_at != at_start.key_frame_at,
            no_room: frame_waits(&machine, &gauges),
            channel,
        };
        let seen = Seen {
            frame: terms.frame,
            events,
        };
        match machine.step(t0.elapsed(), &meters.delivery(), &gauges, seen) {
            BesideStep::Stopped(probed) => break Some(*probed),
            BesideStep::Write(0) => {}
            BesideStep::Write(_) => {
                let at = Instant::now();
                if first_write.is_none() {
                    first_write = Some(at);
                    state.open_session_span(at, machine.target_bps());
                }
                channel = out.send_within(&message, super::YIELD_AFTER).await.is_err();
            }
        }
        lent = lent.max(machine.target_bps());
        state.lend_session_span(machine.target_bps());
        pacing.follow(machine.pace());
        tokio::select! {
            biased;
            end = life.cancelled() => {
                cancelled = Some(end);
                break None;
            }
            () = tokio::time::sleep(TICK) => {}
        }
    };
    exit_probe(&windows, Exit::new(snapshot, pacing), life, t0).await;
    if let Some(start) = first_write {
        let bound = start + SPAN;
        let floor = at_start.frame.max(message.len() as u64);
        let through = machine.written_through();
        loop {
            let now = Instant::now();
            if span_drained(
                through,
                meters.delivery().acked_bytes,
                &meters.peek(),
                floor,
            ) || now >= bound
                || life.ended().is_some()
            {
                state.close_session_span(now);
                break;
            }
            tokio::time::sleep(TICK).await;
        }
    }
    if let Some(end) = cancelled.or_else(|| life.ended()) {
        return Err(end);
    }
    Ok(probed.map(|p| (p, lent, t0.elapsed())))
}

/// FR-148 P3-3 (R4) — whether a probe's span has drained: the association
/// acknowledged `acked` bytes in all, and `through` is where everything it
/// was offered up to the probe's last step, its padding among it, is
/// acknowledged ([`Beside::written_through`]), the exact cumulative count.
/// Only where the probe never stepped is it the floor that came before:
/// nothing pending, and in flight within `floor` (a frame, or a message).
/// Beside a stream whose own pipe is more than a frame, that floor never
/// held, and every span stood to its bound, [`SPAN`].
fn span_drained(
    through: Option<u64>,
    acked: u64,
    g: &webrtc::sctp::association::gauges::Gauges,
    floor: u64,
) -> bool {
    match through {
        Some(w) => acked >= w,
        None => g.pending_bytes == 0 && g.inflight_bytes <= floor,
    }
}

/// P3-2's room rule as its model reads it (`media_train/beside/machine.rs`,
/// `frame_waits`): a frame of the stream waits in SCTP's pending queue while
/// what is in flight stands at the probe's cap. The padding waits there one
/// message at most (rule 6), so more pending than that is the stream's; a
/// wait under the cap is SCTP's own window, not the probe's. Asked of the
/// next frame against what is in flight at every step, the rule would count
/// the frame already in flight against the next one's room, and stop each
/// probe in its first round, as every probe did in the session harness's
/// first run.
fn frame_waits(machine: &Beside, g: &webrtc::sctp::association::gauges::Gauges) -> bool {
    let msg = machine.message_len() as u64;
    machine
        .pace()
        .and_then(|p| p.cap)
        .is_some_and(|cap| g.pending_bytes > msg && g.inflight_bytes.saturating_add(msg) > cap)
}

/// The probe's one exit (D94's E1, ruling C4 as the train's): the window
/// lowered toward the snapshot, then the pacer off, on every path. A
/// session's end has still tried once: the token ends the waits after the
/// first try. Dropping the [`Exit`] turns the pacer off where its steps had
/// not.
pub(super) async fn exit_probe<W: WindowCalls>(
    windows: &W,
    mut exit: Exit,
    life: &Lifetime,
    t0: Instant,
) -> Option<Exited> {
    let done = loop {
        if let Some(done) = exit.step(t0.elapsed(), |to| windows.try_lower(to)) {
            break Some(done);
        }
        if life.ended().is_some() {
            break None;
        }
        tokio::select! {
            biased;
            _ = life.cancelled() => {}
            () = tokio::time::sleep(TICK) => {}
        }
    };
    drop(exit);
    done
}

#[cfg(test)]
mod cells;
#[cfg(test)]
mod harness;
