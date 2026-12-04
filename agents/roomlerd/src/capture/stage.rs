// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R4b (§6.2) — the capture stage: the FFmpeg DataChannel pump's capture
//! on a thread of its own, behind the `capture_stage` media path.
//!
//! On the pump's own clock a frame costs its capture and then its encode:
//! 1/(c+e) frames a second, 39 at c = 8.16 ms and e = 17.23 ms (§3.2). On a
//! stage the capture runs beside the encode and the pump takes the newest
//! frame, 1/max(c,e): 58.
//!
//! - [`FrameCadence`] is the one pacer: the stage asks its capture at each tick
//!   and admits the first frame at or after it, so it reads back no frame the
//!   cadence would drop.
//! - [`LatestSlot`] holds one frame. A frame the pump has not taken yet is
//!   replaced, and its motion passes on to its replacement, whose damage then
//!   reads unknown: nothing on the pump reads a staged frame's damage.
//! - [`CaptureEvent`] names what an ask came back with: the pump read one
//!   `Ok(None)` six ways (§2.4).
//! - A lost capture is reopened on the stage: the old one is dropped first, then
//!   the open, then one line and, when the backend changed, one ladder step
//!   (§6.9). A reopen that finds no capture stops the stage with its reason.
//! - [`StagedCapture`] is the pump's end, a [`ScreenCapture`], so every call the
//!   pump makes stays the call it was; [`Stage`] carries what the trait cannot.
//!
//! The stage wraps today's [`ScreenCapture::next_frame`] (`Handle::block_on` on
//! its thread), so no backend changes. It is off by default, and a device turns
//! it on with `rc_media_canary=capture_wait,capture_stage` ([`dc_capture_stage`]).
//!
//! S16 (§8.2), the first test below, measured what a recycled readback buffer
//! would save: about 1.4 to 1.7 ms a frame at 2880×1800 on the dev box. R4b adds
//! no pool of its own. Since R17's PR 2, the SYSTEM-context DXGI arm's COPY-queue
//! readback fills buffers from a pool of its own (`capture/cpu_pool.rs`). They
//! come back when their frame drops, on this thread too for a frame the pump
//! never took, which `publish` hands back. `Map`, scrap, GDI and WGC still
//! allocate a buffer for each frame.

#![cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use super::{
    CaptureArm, CaptureUnavailable, CaptureUnavailableCode, Damage, Frame, ReopenBackoff,
    ScreenCapture, WaitFor,
};
use crate::encode::rate_profile::{IdleRefine, RefineFlip};
use crate::media_paths::{MediaPath, MediaPaths};

/// How long the pump's ask waits for the stage's next frame before it reads as
/// an empty: the paced DXGI acquire's own wait, so a still screen is asked as
/// often as on the pump's clock.
pub const TAKE_WAIT: Duration = Duration::from_millis(16);

/// A capture that has produced nothing this long after it opened is waiting
/// for its first frame (FR-34's bound), not idle.
const FIRST_FRAME_WITHIN: Duration = Duration::from_secs(2);

/// How long dropping the pump's end waits for the stage to end. An ask or an
/// open in flight is cancelled at once; one whose call holds the stage's
/// thread finishes first, and nothing bounds that: a capture's own wait is
/// 16 ms and a paced open's seat wait 200 ms, but a Windows open (the
/// SYSTEM-context worker's desktop and seat retries, its device) or a portal
/// ask whose helper has exited can run past this. The drop then returns with
/// one WARN, and the stage drops the capture on its own thread when the call
/// comes back. The pump's own clock waited out the same open inline, on a
/// runtime worker.
const STOP_WAIT: Duration = Duration::from_secs(1);

/// How often the stage writes its window line.
const LINE_EVERY: Duration = Duration::from_secs(30);

/// The most captures one staged frame stands for in its motion: a pump that
/// takes nothing for four seconds at 60 frames a second. `idle_refine` keeps no
/// more than that in its window either.
const MAX_MOTION: usize = 240;

/// FR-135 R4b — does this session's FFmpeg DataChannel pump run its capture on
/// a stage? Read once, where the capture opens, from the session's media paths
/// (legacy beats canary beats the default; the default is off).
///
/// `pace_capture` is R4a's switch for the same session
/// ([`super::pace::dc_capture_wait`]): the stage stands on it (`capture_stage`
/// requires `capture_wait`). It is false for a session R4a holds back, a Mac or
/// one on GPU frames that do not land (`pace::lands`): these keep the pump's clock.
pub fn dc_capture_stage(paths: &MediaPaths, pace_capture: bool) -> bool {
    pace_capture && paths.is_new(MediaPath::CaptureStage)
}

/// The one pacer (§6.2): a grid of ticks one interval apart. The stage asks its
/// capture at or after a tick, and the first frame at or after the tick is
/// admitted.
///
/// The grid advances by exactly one interval per admitted frame, so a frame
/// that comes late does not move it and the long-run rate is the cadence's.
/// A frame that comes a whole interval past the next tick, which a capture
/// slower than the cadence does or a stall, puts the next tick at itself: the
/// capture is asked again at once (its own rate, 1/c), and a stall banks no
/// burst of the ticks it missed.
#[derive(Clone, Debug)]
pub struct FrameCadence {
    interval: Duration,
    next: Option<Instant>,
    /// When the last frame was admitted.
    last: Option<Instant>,
}

impl FrameCadence {
    pub fn new(fps: u32) -> Self {
        Self {
            interval: interval_of(fps),
            next: None,
            last: None,
        }
    }

    /// A new rate. A rise pulls the next tick in to one new interval after the
    /// last frame admitted, so a pace lifted is met at once, not after the old
    /// interval (#4782's second review, A8); a fall, or the same rate, takes
    /// effect from the next tick on.
    pub fn set_fps(&mut self, fps: u32) {
        let interval = interval_of(fps);
        if interval < self.interval
            && let (Some(next), Some(last)) = (self.next, self.last)
        {
            self.next = Some(next.min(last + interval));
        }
        self.interval = interval;
    }

    /// Start the grid again: the next frame is admitted whenever it comes, and
    /// the ticks run on from it. After a hold the stage asks at once, so the
    /// pump's first frame is a fresh one, and no stall rule asks twice.
    pub fn restart(&mut self) {
        self.next = None;
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// When the stage may next ask; `None` before the first frame (at once).
    pub fn next_tick(&self) -> Option<Instant> {
        self.next
    }

    /// The next tick is at `tick`, and the grid runs on from it: a paced
    /// pump's take, met ([`Align`]).
    pub fn align_to(&mut self, tick: Instant) {
        self.next = Some(tick);
    }

    /// Whether a frame that came at `now` is admitted: the first frame at or
    /// after the tick is, and moves the grid on by one interval.
    pub fn admit(&mut self, now: Instant) -> bool {
        let Some(tick) = self.next else {
            self.next = Some(now + self.interval);
            self.last = Some(now);
            return true;
        };
        if now < tick {
            return false;
        }
        let i = self.interval;
        self.next = Some(if now < tick + i * 2 { tick + i } else { now });
        self.last = Some(now);
        true
    }
}

fn interval_of(fps: u32) -> Duration {
    Duration::from_secs(1) / fps.max(1)
}

/// How long before a paced pump's take the stage's frame is due, past the
/// time the stage's own ask takes.
const ALIGN_MARGIN: Duration = Duration::from_millis(2);

/// A paced pump's take, met (#4782's second review, A1). The pump paces its
/// takes on a grid of its own, from its last take (`pace_due`). The stage's
/// grid runs from its own frames, so the two drift apart, and a frame waits in
/// the slot for up to a paced interval. While the pump's pace sets the
/// cadence's rate it hands the stage its next take's due time, and the stage
/// puts its next ask that long before it: its ask time, measured, and
/// [`ALIGN_MARGIN`].
///
/// Each due is met once and in order, so the stage reads back one frame a
/// take, and a due heard before the stage asked for the one before it waits
/// for that ask ([`Align::follow`]). With no ask measured yet, or an ask as
/// long as the interval (a capture slower than the pace), the grid runs on as
/// it was; and after a restart (the gate's release) the stage asks at once,
/// and the due is met from the next frame on.
#[derive(Debug, Default)]
pub struct Align {
    /// The pump's due the cadence was put before last.
    to: Option<Instant>,
    /// How long an ask that brought a frame takes, smoothed over the last
    /// eight or so.
    ask: Option<Duration>,
    /// The cadence was put before `to`, and the stage has not asked since.
    pending: bool,
}

impl Align {
    /// An ask brought a frame, after `took`.
    pub fn note_ask(&mut self, took: Duration) {
        self.ask = Some(match self.ask {
            Some(avg) => (avg * 7 + took) / 8,
            None => took,
        });
    }

    /// How long before the pump's take the stage asks: `None` until an ask
    /// has brought a frame.
    pub fn lead(&self) -> Option<Duration> {
        self.ask.map(|ask| ask + ALIGN_MARGIN)
    }

    /// The stage asked its capture: the due it aimed at is met.
    pub fn asked(&mut self) {
        self.pending = false;
    }

    /// The pump's next take is due at `due`, `None` while its pace does not
    /// set the cadence's rate: a new due puts the cadence's next tick its
    /// lead before it. The pump hands over its next due before its take, so
    /// where both waits end on one timer tick the next due can come before
    /// the stage asked for this one: it waits until the stage has asked,
    /// or this take would find nothing.
    pub fn follow(&mut self, cadence: &mut FrameCadence, due: Option<Instant>) {
        let Some(due) = due else {
            self.to = None;
            self.pending = false;
            return;
        };
        if self.to == Some(due) || self.pending || cadence.next_tick().is_none() {
            return;
        }
        self.to = Some(due);
        if let Some(lead) = self.lead()
            && lead < cadence.interval()
            && let Some(tick) = due.checked_sub(lead)
        {
            cadence.align_to(tick);
            self.pending = true;
        }
    }
}

/// One value, the newest (§6.2). The writer never waits for the reader: a
/// value the reader has not taken yet is replaced. The mutex is held for the
/// swap only, and the reader waits on the notify.
pub struct LatestSlot<T> {
    value: Mutex<Kept<T>>,
    wake: tokio::sync::Notify,
    closed: AtomicBool,
}

/// The slot's value, and whether the reader may take it.
struct Kept<T> {
    value: Option<T>,
    /// Kept back from the reader ([`LatestSlot::withhold`]) until the writer
    /// replaces it or hands it over ([`LatestSlot::refresh`]).
    withheld: bool,
}

impl<T> Default for LatestSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestSlot<T> {
    pub fn new() -> Self {
        Self {
            value: Mutex::new(Kept {
                value: None,
                withheld: false,
            }),
            wake: tokio::sync::Notify::new(),
            closed: AtomicBool::new(false),
        }
    }

    /// Put `value` in the slot, and hand back the value it replaced: one the
    /// reader never took.
    pub fn publish(&self, value: T) -> Option<T> {
        self.publish_with(value, |_, old| old)
    }

    /// [`Self::publish`], with the replaced value folded into the new one under
    /// the same hold of the lock, so no reader takes the new value without what
    /// the old one carried. Hands back what `fold` made of the old one. A
    /// withheld value is replaced like any other, and the new one is not.
    pub fn publish_with<R>(&self, mut value: T, fold: impl FnOnce(&mut T, T) -> R) -> Option<R> {
        let replaced = {
            let mut kept = lock(&self.value);
            let replaced = kept.value.take().map(|old| fold(&mut value, old));
            *kept = Kept {
                value: Some(value),
                withheld: false,
            };
            replaced
        };
        self.wake.notify_one();
        replaced
    }

    /// The value, if one is waiting and not withheld.
    pub fn try_take(&self) -> Option<T> {
        let mut kept = lock(&self.value);
        if kept.withheld {
            return None;
        }
        kept.value.take()
    }

    /// Keep the value now in the slot back from the reader, until the writer
    /// replaces it or hands it over. Whether there was one.
    pub fn withhold(&self) -> bool {
        let mut kept = lock(&self.value);
        kept.withheld = kept.value.is_some();
        kept.withheld
    }

    /// Hand a withheld value over after all, `renew` run on it first. Whether
    /// there was one.
    pub fn refresh(&self, renew: impl FnOnce(&mut T)) -> bool {
        let renewed = {
            let mut guard = lock(&self.value);
            let kept = &mut *guard;
            if kept.withheld
                && let Some(value) = kept.value.as_mut()
            {
                renew(value);
                kept.withheld = false;
                true
            } else {
                false
            }
        };
        if renewed {
            self.wake.notify_one();
        }
        renewed
    }

    /// The value, withheld or not: the writer's last word, so it is freed on
    /// the writer's side.
    pub fn drain(&self) -> Option<T> {
        let mut kept = lock(&self.value);
        kept.withheld = false;
        kept.value.take()
    }

    /// The value, waiting for one until `deadline`: the pump's take.
    pub async fn take_until_async(&self, deadline: Instant) -> Option<T> {
        loop {
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if let Some(value) = self.try_take() {
                return Some(value);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            let until = tokio::time::Instant::from_std(deadline);
            if tokio::time::timeout_at(until, woken).await.is_err() {
                return self.try_take();
            }
        }
    }

    /// No value will come again: every reader stops waiting. A reader enables
    /// its wake before it reads `closed`, so it either reads it set or is woken.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.wake.notify_waiters();
        self.wake.notify_one();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// One capture's motion: when the stage took it, and its damaged area in
/// permille of the frame, `None` when the backend tracked no damage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Motion {
    pub at: Instant,
    pub area_pm: Option<u32>,
}

/// A frame on the slot, with what the pump reads beside it.
pub struct Staged {
    pub frame: Frame,
    /// When the stage's capture returned it.
    pub captured_at: Instant,
    /// Every capture this frame stands for, oldest first: the frames it
    /// replaced on the slot, then its own.
    pub motion: Vec<Motion>,
}

impl Staged {
    /// A frame as the stage captured it, its motion judged now (§6.2: damage
    /// is judged on the stage), as the pump's area leg judges it: on the frame
    /// as captured, before any downscale.
    pub fn new(frame: Frame, captured_at: Instant) -> Self {
        let area_pm = frame
            .damage
            .area_permille(frame.width as u64 * frame.height as u64);
        Self {
            frame,
            captured_at,
            motion: vec![Motion {
                at: captured_at,
                area_pm,
            }],
        }
    }

    /// Take on what `older`, a frame the pump never took, stood for: its motion
    /// before this frame's own. This frame's damage then reads unknown, the
    /// answer that over-counts: it no longer says all that changed since the
    /// frame the pump took last. Nothing on the pump reads it: the staged
    /// branch judges the motion ([`Took::judge`]), and the encoders read none.
    pub fn absorb(&mut self, older: &mut Staged) {
        self.frame.damage = Damage::Unknown;
        let mut motion = std::mem::take(&mut older.motion);
        motion.append(&mut self.motion);
        if motion.len() > MAX_MOTION {
            motion.drain(..motion.len() - MAX_MOTION);
        }
        self.motion = motion;
    }
}

/// The pump's area leg of `idle_refine` (P8a), over every capture a staged
/// frame stands for, oldest first and each at its own capture instant: the
/// leg the pump runs once per frame it captured itself, run once per capture,
/// so a slow encode reads the motion a fast one does. A capture with no
/// tracked damage is the bytes leg's, after the encode, as before. Returns
/// whether any capture was major motion.
///
/// The bytes leg notes at its encode's end, which can come after the next
/// staged frame's captures where tracked and untracked frames take turns (the
/// SYSTEM-context capture's fall to GDI and its climb back): a capture is
/// noted no earlier than the refine's last note, so its window stays oldest
/// first, as its prune reads it (#4782's second review, A9).
pub fn replay_motion(
    refine: &mut IdleRefine,
    motion: &[Motion],
    mut on_flip: impl FnMut(RefineFlip, u32),
) -> bool {
    let mut significant = false;
    for m in motion {
        if let Some(area_pm) = m.area_pm
            && refine.area_major(area_pm)
        {
            significant = true;
            let at = refine.last_real().map_or(m.at, |last| m.at.max(last));
            if let Some(flip) = refine.note_real_frame_area(at, area_pm) {
                on_flip(flip, area_pm);
            }
        }
    }
    significant
}

/// What one ask of the capture came back with (§6.2). The pump read all but
/// the first and the last as `Ok(None)`.
pub enum CaptureEvent {
    /// New pixels.
    Frame(Frame),
    /// Nothing new, and the capture waited to say so.
    Idle(IdleWhy),
    /// Nothing yet, and something has to happen first.
    Waiting(WaitWhy),
    /// The capture failed. The stage reopens it.
    Lost(anyhow::Error),
    /// The stage ends, and the pump with it, and the viewer is told why.
    Stopped(StopWhy),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleWhy {
    /// The screen did not change while the capture waited for a frame: the
    /// paced DXGI acquire's timeout, X11's and DRM's waits, the portal's.
    Unchanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitWhy {
    /// The capture came straight back with nothing: a pacing gate not due
    /// (scrap, the paced GDI arm), a rebind after a lost device or a desktop
    /// mismatch, a pointer-only update. Rests the floor (R4a's `EMPTY_FLOOR`).
    AtOnce,
    /// No frame since the capture opened, two seconds on: a capture that is
    /// stuck reads as idle otherwise.
    NoFirstFrame,
    /// Waits for the person at the screen, or for the display (FR-93).
    Parked(WaitFor),
}

#[derive(Debug)]
pub enum StopWhy {
    /// A reopen found no capture, for this reason (FR-80).
    Unavailable(CaptureUnavailable),
    /// The person at the screen stopped the share (FR-93 P6c): the pump's own
    /// rule for it runs, so the original error goes to the pump.
    AtScreen(anyhow::Error),
    /// The stage's thread ended without a reason: it panicked.
    Ended(String),
}

/// Name what one ask came back with. `took` is how long the ask took,
/// `waits_for` the capture's own answer after it, and `no_frame_for` how long
/// since the capture opened, while it has not produced a frame.
pub fn classify(
    got: Result<Option<Frame>>,
    took: Duration,
    waits_for: Option<WaitFor>,
    no_frame_for: Option<Duration>,
) -> CaptureEvent {
    match got {
        Ok(Some(frame)) => CaptureEvent::Frame(frame),
        Ok(None) => CaptureEvent::Waiting(if let Some(why) = waits_for {
            WaitWhy::Parked(why)
        } else if no_frame_for.is_some_and(|d| d >= FIRST_FRAME_WITHIN) {
            WaitWhy::NoFirstFrame
        } else if took < super::pace::EMPTY_FLOOR {
            WaitWhy::AtOnce
        } else {
            return CaptureEvent::Idle(IdleWhy::Unchanged);
        }),
        Err(e) if super::stopped_at_screen(&e) => CaptureEvent::Stopped(StopWhy::AtScreen(e)),
        Err(e) => CaptureEvent::Lost(e),
    }
}

/// The error the pump's ask returns once the stage has stopped: a capture is
/// unavailable, for this reason.
#[derive(Debug)]
pub struct StageStopped(pub CaptureUnavailable);

impl std::fmt::Display for StageStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the capture stage stopped: {}: {}",
            self.0.code.wire(),
            self.0.detail
        )
    }
}

impl std::error::Error for StageStopped {}

/// A rung's family (§6.9): the DXGI-direct arm's name moves to `-fp16` when
/// HDR or ACM is turned on, and back, a pixel-format change in place that is
/// no rung (#4782's second review, A7).
fn rung_family(rung: &str) -> &str {
    rung.strip_suffix("-fp16").unwrap_or(rung)
}

/// What a pump tells its viewers when its staged capture stopped: the stage's
/// reason, or the error's own words.
pub fn stopped_reason(e: &anyhow::Error) -> CaptureUnavailable {
    match e.downcast_ref::<StageStopped>() {
        Some(stopped) => stopped.0.clone(),
        None => CaptureUnavailable::new(CaptureUnavailableCode::BackendError, e.to_string()),
    }
}

/// How the stage opens a capture again: the pump's own open, built where the
/// pump builds its opens (#3918: each with the hook that clears the pipeline's
/// published capture), at the frame rate it is given.
pub type Opener =
    Box<dyn FnMut(u32) -> Pin<Box<dyn Future<Output = Box<dyn ScreenCapture>> + Send>> + Send>;

/// Where the stage writes a capture rung (§6.9): from, to, and why.
pub type Ladder = Box<dyn Fn(&'static str, &'static str, &str) + Send>;

/// What the pump read of the frame it took last.
#[derive(Debug)]
pub struct Took {
    pub captured_at: Instant,
    pub motion: Vec<Motion>,
}

impl Took {
    /// The pump's staged branch, for the frame it took: the instant its age
    /// starts at (N7), whether the area leg of `idle_refine` judged it (the
    /// bytes leg skips a frame it judged), and whether any capture it stands
    /// for was major motion. `on_flip` is the pump's line for a flip.
    ///
    /// The area leg judged it when it judged every capture it stands for: each
    /// one tracked its damage. A staged frame stands for one capture or more
    /// ([`Staged::new`]), so its motion is never empty, and its own damage,
    /// unknown once it replaced a frame, is not read: the bytes leg would then
    /// count the same captures again.
    pub fn judge(
        &self,
        refine: &mut IdleRefine,
        on_flip: impl FnMut(RefineFlip, u32),
    ) -> (Option<Instant>, bool, bool) {
        let area_judged = self.motion.iter().all(|m| m.area_pm.is_some());
        let significant = replay_motion(refine, &self.motion, on_flip);
        (Some(self.captured_at), area_judged, significant)
    }
}

/// What the pump asks of its capture between frames, newest kept. A reopen
/// carries its rate, so the rate and the reopen keep the order they came in:
/// a reopen spends a rate asked before it, and a rate asked after it is the
/// one it opens at (#4782's second review, A2).
#[derive(Default)]
struct Commands {
    fps: Option<u32>,
    cap: Option<Option<(u32, u32)>>,
    reopen: Option<u32>,
}

/// What the pump reads of the capture without asking the stage, in two kinds.
///
/// What an open fixes is read once an open, at [`start`] and at the end of a
/// reopen: the backend, the display's refresh rate (every backend reads it at
/// its open), the Linux arm, and the monitor count, which scrap and WGC answer
/// by enumerating the displays (an X connection, a DXGI factory). What moves
/// while a capture runs is read after each ask: every backend answers those
/// from a field or an atomic.
#[derive(Clone, Copy)]
struct Facts {
    backend: &'static str,
    refresh_hz: Option<u16>,
    arm: Option<CaptureArm>,
    monitor_count: u8,
    waits_for: Option<WaitFor>,
    readback_totals: Option<(u64, u64)>,
    frames_unchanged: u64,
}

impl Facts {
    /// All of them, when a capture opens.
    fn of(capture: &dyn ScreenCapture) -> Self {
        let mut facts = Self {
            backend: capture.backend(),
            refresh_hz: capture.refresh_hz(),
            arm: capture.arm(),
            monitor_count: capture.monitor_count(),
            waits_for: None,
            readback_totals: None,
            frames_unchanged: 0,
        };
        facts.moved(capture);
        facts
    }

    /// What moves, after an ask.
    fn moved(&mut self, capture: &dyn ScreenCapture) {
        self.waits_for = capture.waits_for();
        self.readback_totals = capture.readback_totals();
        self.frames_unchanged = capture.frames_unchanged();
    }
}

struct Shared {
    slot: LatestSlot<Staged>,
    stop: CancellationToken,
    commands: Mutex<Commands>,
    commanded: tokio::sync::Notify,
    facts: Mutex<Facts>,
    stopped: Mutex<Option<StopWhy>>,
    took: Mutex<Option<Took>>,
    rungs: AtomicU32,
    /// The pump's gate holds: the stage asks nothing ([`Stage::hold`]).
    held: AtomicBool,
    /// The pump's pace, 0 while it keeps up ([`Stage::pace`]).
    paced: AtomicU32,
    /// How many times the gate opened again.
    releases: AtomicU32,
    /// The paced pump's next take ([`Stage::due`]).
    due: Mutex<Option<Instant>>,
    /// Reopens that landed since the pump last asked ([`Stage::take_reopens`]).
    reopens: AtomicU32,
    ended: Mutex<bool>,
    ended_cv: Condvar,
}

impl Shared {
    fn command(&self, change: impl FnOnce(&mut Commands)) {
        change(&mut lock(&self.commands));
        self.commanded.notify_one();
    }

    fn facts(&self) -> Facts {
        *lock(&self.facts)
    }

    fn wait_ended(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        let mut ended = lock(&self.ended);
        while !*ended {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            ended = match self.ended_cv.wait_timeout(ended, deadline - now) {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        true
    }
}

/// Runs last on the stage's thread, on every way out of it: the capture is
/// gone by then (the loop owned it), and the pump's end hears that the stage
/// ended, and why when nobody asked it to.
struct EndGuard(Arc<Shared>);

impl Drop for EndGuard {
    fn drop(&mut self) {
        let shared = &self.0;
        {
            let mut stopped = lock(&shared.stopped);
            if stopped.is_none() && !shared.stop.is_cancelled() {
                *stopped = Some(StopWhy::Ended(
                    if std::thread::panicking() {
                        "the capture stage panicked"
                    } else {
                        "the capture stage ended"
                    }
                    .to_string(),
                ));
            }
        }
        drop(shared.slot.drain());
        shared.slot.close();
        *lock(&shared.ended) = true;
        shared.ended_cv.notify_all();
    }
}

/// The pump's handle on its stage, beside the [`StagedCapture`] it reads
/// frames from: what the capture trait has no word for.
pub struct Stage {
    shared: Arc<Shared>,
}

impl Stage {
    /// What the frame the pump took last stands for: when the stage captured
    /// it, and the motion of every capture since the frame before.
    pub fn took(&self) -> Option<Took> {
        lock(&self.shared.took).take()
    }

    /// Open the capture again at `fps`, on the stage's thread: the old one is
    /// dropped first. The transport flip's reopen. It carries its rate, so a
    /// rate asked before it is spent.
    pub fn reopen_at(&self, fps: u32) {
        self.shared.command(|c| {
            c.reopen = Some(fps);
            c.fps = None;
        });
    }

    /// The capture rungs (§6.9) since the last call.
    pub fn take_rungs(&self) -> u32 {
        self.shared.rungs.swap(0, Ordering::Relaxed)
    }

    /// The reopens that landed since the last call: each one's new capture
    /// has its facts written, its arm among them.
    pub fn take_reopens(&self) -> u32 {
        self.shared.reopens.swap(0, Ordering::AcqRel)
    }

    /// The paced pump's next take is due at `due` (its `pace_due`, `None`
    /// while it keeps up), handed over once its pace has slept: while the pace
    /// sets the cadence's rate, the stage asks just before it ([`Align`]).
    /// The stage hears a change only.
    pub fn due(&self, due: Option<Instant>) {
        let moved = std::mem::replace(&mut *lock(&self.shared.due), due) != due;
        if moved {
            self.shared.commanded.notify_one();
        }
    }

    /// The pump passed its gate, and takes frames at `paced` (`FpsPace`'s
    /// rate, `None` while it keeps up): the cadence asks at the lower of it and
    /// the capture's own rate (§6.2), and a hold ends. Called on every pass;
    /// the stage hears a change only.
    ///
    /// When a hold ends, the frame the stage kept through it was captured
    /// before the gate opened, so the pump does not take it as it is: it is
    /// withheld here, before the pump's next take, and the stage asks at once.
    /// Its next frame takes the kept one's motion in; or, when the capture
    /// says nothing changed, the kept frame is the screen now, and goes to the
    /// pump stamped then.
    pub fn pace(&self, paced: Option<u32>) {
        let shared = &self.shared;
        let released = shared.held.swap(false, Ordering::AcqRel);
        if released {
            shared.slot.withhold();
            shared.releases.fetch_add(1, Ordering::AcqRel);
        }
        let paced = paced.map_or(0, |p| p.max(1));
        let moved = shared.paced.swap(paced, Ordering::AcqRel) != paced;
        if released || moved {
            shared.commanded.notify_one();
        }
    }

    /// The pump's gate holds (its link or a follower is congested): the stage
    /// asks nothing until the next [`Self::pace`], so it reads back no frame
    /// the pump would not take. An ask already in flight finishes.
    pub fn hold(&self) {
        self.shared.held.store(true, Ordering::Release);
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.shared.stop.cancel();
    }
}

/// The pump's end of the stage: a [`ScreenCapture`] whose asks take the
/// newest frame from the slot and whose setters reach the capture on the
/// stage. Dropping it ends the stage, and waits a bounded time for the
/// capture to be gone.
pub struct StagedCapture {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    unavailable: Option<CaptureUnavailable>,
}

impl StagedCapture {
    fn stopped(&mut self) -> anyhow::Error {
        let why = lock(&self.shared.stopped).take();
        match why {
            Some(StopWhy::AtScreen(e)) => e,
            Some(StopWhy::Unavailable(reason)) => {
                self.unavailable = Some(reason.clone());
                StageStopped(reason).into()
            }
            Some(StopWhy::Ended(why)) => StageStopped(CaptureUnavailable::new(
                CaptureUnavailableCode::BackendError,
                why,
            ))
            .into(),
            None => StageStopped(CaptureUnavailable::new(
                CaptureUnavailableCode::BackendError,
                "the capture stage ended",
            ))
            .into(),
        }
    }
}

#[async_trait::async_trait]
impl ScreenCapture for StagedCapture {
    async fn next_frame(&mut self) -> Result<Option<Frame>> {
        let deadline = Instant::now() + TAKE_WAIT;
        match self.shared.slot.take_until_async(deadline).await {
            Some(staged) => {
                *lock(&self.shared.took) = Some(Took {
                    captured_at: staged.captured_at,
                    motion: staged.motion,
                });
                Ok(Some(staged.frame))
            }
            None if self.shared.slot.is_closed() => Err(self.stopped()),
            None => Ok(None),
        }
    }

    fn monitor_count(&self) -> u8 {
        self.shared.facts().monitor_count
    }

    fn set_output_cap(&mut self, target: Option<(u32, u32)>) {
        self.shared.command(|c| c.cap = Some(target));
    }

    /// A reopen still waiting opens at this rate.
    fn set_target_fps(&mut self, fps: u32) {
        self.shared.command(|c| {
            c.fps = Some(fps);
            if let Some(reopen) = c.reopen.as_mut() {
                *reopen = fps;
            }
        });
    }

    fn backend(&self) -> &'static str {
        self.shared.facts().backend
    }

    fn refresh_hz(&self) -> Option<u16> {
        self.shared.facts().refresh_hz
    }

    fn frames_unchanged(&self) -> u64 {
        self.shared.facts().frames_unchanged
    }

    fn readback_totals(&self) -> Option<(u64, u64)> {
        self.shared.facts().readback_totals
    }

    fn waits_for(&self) -> Option<WaitFor> {
        self.shared.facts().waits_for
    }

    fn unavailable(&self) -> Option<&CaptureUnavailable> {
        self.unavailable.as_ref()
    }

    fn arm(&self) -> Option<CaptureArm> {
        self.shared.facts().arm
    }
}

impl Drop for StagedCapture {
    fn drop(&mut self) {
        self.shared.stop.cancel();
        let ended = self.shared.wait_ended(STOP_WAIT);
        if let Some(thread) = self.thread.take() {
            if ended {
                let _ = thread.join();
            } else {
                tracing::warn!(
                    "FR-135 R4b: the capture stage is still in its capture's call; it ends when the call returns"
                );
            }
        }
    }
}

/// FR-135 R4b — move an opened `capturer` onto a stage of its own: a thread
/// named `rc-cap-<label>` that asks it at `fps` and reopens it through
/// `opener`. Hands back the pump's end and its handle. Without a runtime, or
/// when the thread cannot be spawned, the capture comes back as it was and the
/// session stays on the pump's clock.
pub fn start(
    capturer: Box<dyn ScreenCapture>,
    fps: u32,
    label: &str,
    opener: Opener,
    ladder: Ladder,
) -> (Box<dyn ScreenCapture>, Option<Stage>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return (capturer, None);
    };
    let facts = Facts::of(&*capturer);
    let rung = capturer.rung();
    let shared = Arc::new(Shared {
        slot: LatestSlot::new(),
        stop: CancellationToken::new(),
        commands: Mutex::new(Commands::default()),
        commanded: tokio::sync::Notify::new(),
        facts: Mutex::new(facts),
        stopped: Mutex::new(None),
        took: Mutex::new(None),
        rungs: AtomicU32::new(0),
        held: AtomicBool::new(false),
        paced: AtomicU32::new(0),
        releases: AtomicU32::new(0),
        due: Mutex::new(None),
        reopens: AtomicU32::new(0),
        ended: Mutex::new(false),
        ended_cv: Condvar::new(),
    });
    let backend = capturer.backend();
    // Handed over once the thread runs, so a spawn that fails gives it back.
    let handoff = Arc::new(Mutex::new(Some(capturer)));
    let spawned = {
        let (shared, handoff, label) = (shared.clone(), handoff.clone(), label.to_string());
        std::thread::Builder::new()
            .name(format!("rc-cap-{label}"))
            .spawn(move || {
                let _end = EndGuard(shared.clone());
                let Some(capturer) = lock(&handoff).take() else {
                    return;
                };
                let stage = Run {
                    shared,
                    opener,
                    ladder,
                    cadence: FrameCadence::new(fps),
                    fps,
                    fps_asked: false,
                    cap: None,
                    facts,
                    rung,
                    releases: 0,
                    released_at: None,
                    align: Align::default(),
                    label,
                };
                runtime.block_on(stage.run(capturer));
            })
    };
    match spawned {
        Ok(thread) => {
            tracing::info!(
                session = label,
                backend,
                fps,
                "FR-135 R4b: this session's capture runs on a stage of its own"
            );
            let capture = StagedCapture {
                shared: shared.clone(),
                thread: Some(thread),
                unavailable: None,
            };
            (Box::new(capture), Some(Stage { shared }))
        }
        Err(e) => {
            tracing::warn!(%e, "FR-135 R4b: the capture stage did not start; the pump captures on its own clock");
            let capturer = lock(&handoff)
                .take()
                .expect("a stage that never ran leaves its capture");
            (capturer, None)
        }
    }
}

/// What the stage counts between its window lines.
#[derive(Default)]
struct Counts {
    asks: u32,
    frames: u32,
    replaced: u32,
    early: u32,
    idle: u32,
    waiting: u32,
    lost: u32,
    ask_us: u64,
}

/// The stage's loop and what it keeps.
struct Run {
    shared: Arc<Shared>,
    opener: Opener,
    ladder: Ladder,
    cadence: FrameCadence,
    fps: u32,
    /// Whether the pump set a rate since the open, which a reopen applies again.
    fps_asked: bool,
    /// The output cap the pump set last, which a reopen applies again.
    cap: Option<Option<(u32, u32)>>,
    /// The capture's facts as the stage read them last; the pump reads a copy.
    facts: Facts,
    /// The capture's rung on §6.9's ladder as the stage read it last: its
    /// backend, or the arm inside it (the SYSTEM-context capture's DXGI or GDI).
    rung: &'static str,
    /// The gate's releases the stage has seen.
    releases: u32,
    /// When the gate last opened, until the capture says what it sees now.
    released_at: Option<Instant>,
    /// A paced pump's take, met.
    align: Align,
    label: String,
}

impl Run {
    /// Hand the pump the facts as they stand.
    fn publish_facts(&self) {
        *lock(&self.shared.facts) = self.facts;
    }

    /// The cadence's rate: the capture's own, or the pump's pace below it.
    fn rate(&self) -> u32 {
        match self.shared.paced.load(Ordering::Acquire) {
            0 => self.fps,
            paced => paced.min(self.fps),
        }
    }

    /// The paced pump's next take, while its pace sets the cadence's rate: a
    /// pace above the capture's own rate leaves the grid to the capture.
    fn paced_due(&self) -> Option<Instant> {
        match self.shared.paced.load(Ordering::Acquire) {
            0 => None,
            paced if paced > self.fps => None,
            _ => *lock(&self.shared.due),
        }
    }

    /// One ladder step and one rung (§6.9, #3272), and the rung moves on.
    fn step(&mut self, to: &'static str, why: &str) {
        let from = std::mem::replace(&mut self.rung, to);
        self.shared.rungs.fetch_add(1, Ordering::Relaxed);
        (self.ladder)(from, to, why);
    }

    /// The capture says the screen is as it was: a frame withheld when the
    /// gate opened is the screen now, and goes to the pump stamped now.
    fn hand_over_withheld(&mut self) {
        self.released_at = None;
        let now = Instant::now();
        self.shared.slot.refresh(|staged| staged.captured_at = now);
    }

    async fn run(mut self, mut capturer: Box<dyn ScreenCapture>) {
        let stop = self.shared.stop.clone();
        let mut backoff = ReopenBackoff::new();
        let mut opened_at = Instant::now();
        let mut first_frame = false;
        let mut told_no_frame = false;
        let mut counts = Counts::default();
        let mut line_at = Instant::now();
        loop {
            let commands = std::mem::take(&mut *lock(&self.shared.commands));
            if let Some(fps) = commands.fps {
                capturer.set_target_fps(fps);
                self.cadence.set_fps(fps);
                (self.fps, self.fps_asked) = (fps, true);
            }
            if let Some(cap) = commands.cap {
                capturer.set_output_cap(cap);
                self.cap = Some(cap);
            }
            if let Some(fps) = commands.reopen {
                self.cadence.set_fps(fps);
                self.fps = fps;
                match self.reopen(capturer, "the transport flipped", None).await {
                    Some(fresh) => capturer = fresh,
                    None => return,
                }
                (opened_at, first_frame, told_no_frame) = (Instant::now(), false, false);
            }

            // The pump's gate (§6.2): while it holds the stage asks nothing,
            // and once it opens the stage asks at once, so the first frame the
            // pump takes was captured after it opened.
            let releases = self.shared.releases.load(Ordering::Acquire);
            if releases != self.releases {
                self.releases = releases;
                self.released_at = Some(Instant::now());
                self.cadence.restart();
            }
            if self.shared.held.load(Ordering::Acquire) {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    _ = self.shared.commanded.notified() => continue,
                }
            }
            self.cadence.set_fps(self.rate());
            let due = self.paced_due();
            self.align.follow(&mut self.cadence, due);

            // The tick: the stage asks no sooner, so it reads back no frame the
            // cadence would not admit.
            if let Some(tick) = self.cadence.next_tick()
                && tick > Instant::now()
            {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    _ = self.shared.commanded.notified() => continue,
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(tick)) => {}
                }
            }
            if stop.is_cancelled() {
                return;
            }
            // A hold that came while the stage waited for its tick.
            if self.shared.held.load(Ordering::Acquire) {
                continue;
            }

            let asked = Instant::now();
            let got = tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                got = capturer.next_frame() => got,
            };
            let took = asked.elapsed();
            self.align.asked();
            self.facts.moved(&*capturer);
            self.publish_facts();
            // A capture that moved to another arm inside itself, as the
            // SYSTEM-context capture falls from DXGI to GDI and climbs back.
            // A pixel-format change in place (HDR or ACM turned on or off) is
            // a line of its own and no rung.
            let rung = capturer.rung();
            if rung != self.rung {
                if rung_family(rung) == rung_family(self.rung) {
                    tracing::info!(
                        session = self.label.as_str(),
                        from = self.rung,
                        to = rung,
                        "FR-135 R4b: the capture's pixel format changed in place"
                    );
                    self.rung = rung;
                } else {
                    tracing::info!(
                        session = self.label.as_str(),
                        from = self.rung,
                        to = rung,
                        "FR-135 R4b: the capture moved to another arm in place"
                    );
                    self.step(rung, "in place");
                }
            }
            counts.asks += 1;
            counts.ask_us += took.as_micros() as u64;
            let no_frame_for = (!first_frame).then(|| opened_at.elapsed());
            match classify(got, took, self.facts.waits_for, no_frame_for) {
                CaptureEvent::Frame(frame) => {
                    first_frame = true;
                    self.align.note_ask(took);
                    let now = Instant::now();
                    // The cadence admits the first frame at or after its tick,
                    // and moves its grid on. The stage asks no sooner than its
                    // tick, so no frame comes before it; one that did would go
                    // to the slot all the same, its motion with it.
                    if self.cadence.admit(now) {
                        counts.frames += 1;
                    } else {
                        counts.early += 1;
                    }
                    // A withheld frame is replaced like any other.
                    self.released_at = None;
                    let replaced =
                        self.shared
                            .slot
                            .publish_with(Staged::new(frame, now), |new, mut old| {
                                new.absorb(&mut old);
                                old
                            });
                    // Freed here, on the stage's thread, not the pump's.
                    if let Some(old) = replaced {
                        counts.replaced += 1;
                        drop(old);
                    }
                }
                CaptureEvent::Idle(IdleWhy::Unchanged) => {
                    counts.idle += 1;
                    self.hand_over_withheld();
                }
                CaptureEvent::Waiting(why) => {
                    counts.waiting += 1;
                    // A capture that says "unchanged" at once (scrap's acquire
                    // of 0) never says Idle: a frame withheld at the gate is
                    // the screen now once a cadence interval has passed with no
                    // fresh one. A parked capture keeps it until it wakes.
                    if why == WaitWhy::AtOnce
                        && self
                            .released_at
                            .is_some_and(|at| at.elapsed() >= self.cadence.interval())
                    {
                        self.hand_over_withheld();
                    }
                    if why == WaitWhy::NoFirstFrame && !told_no_frame {
                        told_no_frame = true;
                        tracing::info!(
                            session = self.label.as_str(),
                            backend = capturer.backend(),
                            "FR-135 R4b: the capture has produced no frame in the 2 s since it opened"
                        );
                    }
                    let rest = super::pace::floor_remaining(took);
                    if !rest.is_zero() {
                        tokio::select! {
                            biased;
                            _ = stop.cancelled() => return,
                            _ = tokio::time::sleep(rest) => {}
                        }
                    }
                }
                CaptureEvent::Lost(e) => {
                    counts.lost += 1;
                    tracing::warn!(
                        session = self.label.as_str(),
                        backend = capturer.backend(),
                        %e,
                        "FR-135 R4b: capture error — the stage reopens the capture"
                    );
                    match self
                        .reopen(capturer, &e.to_string(), Some(&mut backoff))
                        .await
                    {
                        Some(fresh) => capturer = fresh,
                        None => return,
                    }
                    (opened_at, first_frame, told_no_frame) = (Instant::now(), false, false);
                }
                CaptureEvent::Stopped(why) => {
                    *lock(&self.shared.stopped) = Some(why);
                    return;
                }
            }

            if line_at.elapsed() >= LINE_EVERY {
                tracing::info!(
                    session = self.label.as_str(),
                    backend = capturer.backend(),
                    fps = self.fps,
                    asks = counts.asks,
                    frames = counts.frames,
                    replaced = counts.replaced,
                    early = counts.early,
                    idle = counts.idle,
                    waiting = counts.waiting,
                    lost = counts.lost,
                    avg_ask_ms = counts.ask_us as f64 / counts.asks.max(1) as f64 / 1000.0,
                    "FR-135 R4b: capture stage window"
                );
                counts = Counts::default();
                line_at = Instant::now();
            }
        }
    }

    /// Release `old`, then open, then say so once (§6.2, #3272). `None` when
    /// the stage ends instead: the pump dropped it, or the open found no
    /// capture, which stops the stage with its reason and the ladder's last
    /// step to `none`.
    async fn reopen(
        &mut self,
        old: Box<dyn ScreenCapture>,
        why: &str,
        backoff: Option<&mut ReopenBackoff>,
    ) -> Option<Box<dyn ScreenCapture>> {
        let from = self.rung;
        // #3918 — from the old capture's drop until the new one's facts are
        // written, the pump reads no arm: a pump that publishes its video
        // info meanwhile never names the arm the pipeline just cleared.
        self.facts.arm = None;
        self.publish_facts();
        // From here on nothing the old capture produced reaches the pump: the
        // slot is drained, a frame withheld at the gate or not, as the pump's
        // own clock, whose reopen is inline, leaves no older frame to take. A
        // withheld frame is handed over only on its own capture's word that
        // the screen is as it was, which the new capture cannot give. The
        // stage's thread runs an ask and a reopen one after the other, so no
        // ask of the old capture publishes after this, and every route into a
        // reopen comes here: a lost capture, again after a reopen too, and
        // the transport flip's `reopen_at`.
        self.released_at = None;
        drop(self.shared.slot.drain());
        drop(old);
        let stop = self.shared.stop.clone();
        if let Some(backoff) = backoff {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return None,
                _ = tokio::time::sleep(backoff.delay()) => {}
            }
        }
        let open = (self.opener)(self.fps);
        let mut fresh = tokio::select! {
            biased;
            _ = stop.cancelled() => return None,
            fresh = open => fresh,
        };
        if stop.is_cancelled() {
            return None;
        }
        // A capture with no pixels: the open's own reason, or for a frameless
        // capture that gives none (`NoopCapture::new`), one in its place. On
        // the pump's clock either parked the pump for an hour (§2.4).
        let no_capture = match fresh.unavailable() {
            Some(reason) => Some(reason.clone()),
            None if fresh.backend() == "none" => Some(CaptureUnavailable::new(
                CaptureUnavailableCode::BackendError,
                "the reopen found no capture",
            )),
            None => None,
        };
        if let Some(reason) = no_capture {
            tracing::warn!(
                session = self.label.as_str(),
                from,
                code = reason.code.wire(),
                detail = reason.detail.as_str(),
                "FR-135 R4b: the reopen found no capture — the stage stops"
            );
            self.step("none", &reason.detail);
            *lock(&self.shared.stopped) = Some(StopWhy::Unavailable(reason));
            return None;
        }
        // What the pump set on the old capture holds on the new one: its rate,
        // and its output cap (peer:S27, on this path).
        if self.fps_asked {
            fresh.set_target_fps(self.fps);
        }
        if let Some(cap) = self.cap {
            fresh.set_output_cap(cap);
        }
        let to = fresh.rung();
        tracing::info!(
            session = self.label.as_str(),
            from,
            to,
            why,
            "FR-135 R4b: the stage reopened the capture"
        );
        // The line above names both forms of a pixel-format change.
        if rung_family(to) != rung_family(from) {
            self.step(to, why);
        } else {
            self.rung = to;
        }
        self.facts = Facts::of(&*fresh);
        self.publish_facts();
        // Once the new facts are written: the pump sends `rc:video-info`
        // again, with the new capture's arm (#3918).
        self.shared.reopens.fetch_add(1, Ordering::AcqRel);
        Some(fresh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{DirtyRect, FrameData, NoopCapture, PixelFormat, StoppedAtScreen};
    use crate::media_paths::{parse, resolve};
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn frame_of(w: u32, h: u32, damage: Damage) -> Frame {
        Frame {
            width: w,
            height: h,
            stride: w * 4,
            pixel_format: PixelFormat::Bgra,
            data: FrameData::Cpu(Vec::new()),
            monotonic_us: 0,
            monitor: 0,
            damage,
            source: None,
        }
    }

    /// A 1000×1000 frame whose damage is `area_pm` permille of it.
    fn frame_moving(area_pm: u32) -> Frame {
        let rect = DirtyRect {
            x: 0,
            y: 0,
            w: 1000,
            h: area_pm,
        };
        frame_of(1000, 1000, Damage::Tracked(vec![rect]))
    }

    /// Mean, p50 and p95 of a set of samples, in ms.
    fn summary(samples: &mut [Duration]) -> (f64, f64, f64) {
        samples.sort_unstable();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let mean = samples.iter().map(|d| ms(*d)).sum::<f64>() / samples.len() as f64;
        let at = |q: f64| {
            ms(samples[((q * samples.len() as f64).ceil() as usize).clamp(1, samples.len()) - 1])
        };
        (mean, at(0.50), at(0.95))
    }

    /// FR-135 S16 (§8.2) — does a recycled CPU buffer save 0.5 ms or more of a
    /// 2880×1800 readback?
    ///
    /// The copy is the DXGI-direct CPU path's (`system_context/dxgi_direct.rs`,
    /// the BGRA arm of `capture_frame`): a `vec![0u8; stride * h]` per frame,
    /// then one `copy_nonoverlapping` per row from the mapped staging texture,
    /// whose rows lie `RowPitch` apart. Here the mapped texture is a heap buffer
    /// with a padded pitch, touched before the first frame as a mapped texture
    /// is. Arm (a) allocates per frame as the backend does, and then drops the
    /// frame, which the pump does on its own thread later; arm (b) copies into a
    /// buffer it keeps. The arms take turns, 600 frames each after a warm-up, on
    /// this one thread. What it does not time: the `CopyResource` and the `Map`,
    /// the same on both arms.
    #[test]
    #[ignore = "a measurement for a person to read (FR-135 S16), not a CI gate"]
    fn s16_a_recycled_readback_buffer_against_a_fresh_one() {
        const W: usize = 2880;
        const H: usize = 1800;
        const STRIDE: usize = W * 4;
        // `RowPitch` as a driver that pads a row to 512 bytes gives it.
        const PITCH: usize = 11_776;
        const FRAMES: usize = 600;
        const WARM: usize = 20;

        let mapped = vec![0x5Au8; PITCH * H];
        let copy_rows = |dst: &mut [u8]| {
            assert!(dst.len() >= STRIDE * H);
            // SAFETY: `mapped` holds PITCH * H bytes and `dst` STRIDE * H, and
            // each row copies STRIDE <= PITCH bytes, as the backend's does.
            unsafe {
                for y in 0..H {
                    std::ptr::copy_nonoverlapping(
                        mapped.as_ptr().add(y * PITCH),
                        dst.as_mut_ptr().add(y * STRIDE),
                        STRIDE,
                    );
                }
            }
        };
        let mut kept = vec![0u8; STRIDE * H];

        let (mut fresh, mut fresh_drop, mut recycled) = (Vec::new(), Vec::new(), Vec::new());
        let started = Instant::now();
        for i in 0..2 * (WARM + FRAMES) {
            let record = i >= 2 * WARM;
            if i % 2 == 0 {
                let t = Instant::now();
                let mut bytes = vec![0u8; STRIDE * H];
                copy_rows(&mut bytes);
                let frame = std::hint::black_box(bytes);
                let copied = t.elapsed();
                let t = Instant::now();
                drop(frame);
                let dropped = t.elapsed();
                if record {
                    fresh.push(copied);
                    fresh_drop.push(dropped);
                }
            } else {
                let t = Instant::now();
                copy_rows(&mut kept);
                std::hint::black_box(&kept);
                if record {
                    recycled.push(t.elapsed());
                }
            }
        }
        let took = started.elapsed();

        let (fm, f50, f95) = summary(&mut fresh);
        let (dm, d50, d95) = summary(&mut fresh_drop);
        let (rm, r50, r95) = summary(&mut recycled);
        println!(
            "S16 os={} frames_per_arm={FRAMES} pitch={PITCH} took_s={:.1}",
            std::env::consts::OS,
            took.as_secs_f64()
        );
        println!("S16 fresh    alloc+copy mean={fm:.3} p50={f50:.3} p95={f95:.3} ms");
        println!("S16 fresh    drop       mean={dm:.3} p50={d50:.3} p95={d95:.3} ms");
        println!("S16 recycled copy       mean={rm:.3} p50={r50:.3} p95={r95:.3} ms");
        println!(
            "S16 saved on the capture thread: mean={:.3} p50={:.3} ms; with the drop: mean={:.3} ms",
            fm - rm,
            f50 - r50,
            fm + dm - rm
        );
    }

    // ── The cadence ─────────────────────────────────────────────────────────

    #[test]
    fn a_late_frame_does_not_move_the_grid() {
        let t0 = Instant::now();
        let i = ms(10);
        let mut cadence = FrameCadence::new(100);
        assert!(cadence.admit(t0), "the first frame starts the grid");
        assert_eq!(cadence.next_tick(), Some(t0 + i));
        assert!(cadence.admit(t0 + i + ms(7)), "7 ms late");
        assert_eq!(
            cadence.next_tick(),
            Some(t0 + 2 * i),
            "the grid did not move"
        );
        assert!(
            cadence.admit(t0 + 2 * i + ms(15)),
            "an interval and a half late"
        );
        assert_eq!(cadence.next_tick(), Some(t0 + 3 * i), "nor this time");
        assert!(cadence.admit(t0 + 3 * i));
        assert_eq!(cadence.next_tick(), Some(t0 + 4 * i));
    }

    #[test]
    fn the_long_run_rate_is_the_cadence_s_exactly() {
        let t0 = Instant::now();
        let mut cadence = FrameCadence::new(60);
        let i = cadence.interval();
        assert!(cadence.admit(t0));
        // Each frame up to just under an interval late, in a spread that
        // repeats every 7 frames.
        for n in 1..=600u32 {
            let tick = cadence.next_tick().expect("a tick");
            let late = i * (n % 7) / 7;
            assert!(cadence.admit(tick + late), "frame {n}");
        }
        assert_eq!(
            cadence.next_tick(),
            Some(t0 + i * 601),
            "600 frames, 600 intervals"
        );
    }

    #[test]
    fn a_frame_is_never_held_for_its_tick() {
        let t0 = Instant::now();
        let mut cadence = FrameCadence::new(60);
        assert!(cadence.admit(t0));
        let tick = cadence.next_tick().expect("a tick");
        assert!(
            !cadence.admit(tick - Duration::from_micros(1)),
            "before its tick a frame is not admitted, and the stage does not ask for one"
        );
        assert!(cadence.admit(tick), "at its tick it is, at once");
        let tick = cadence.next_tick().expect("a tick");
        assert!(cadence.admit(tick + ms(3)), "and after it, at once");
    }

    #[test]
    fn a_stall_banks_no_burst() {
        let t0 = Instant::now();
        let mut cadence = FrameCadence::new(100);
        assert!(cadence.admit(t0));
        // Nothing for a second, then a capture that answers at once.
        let back = t0 + ms(1000);
        assert!(cadence.admit(back));
        let mut at_once = 0;
        while cadence.admit(back) {
            at_once += 1;
            assert!(at_once < 10, "a burst");
        }
        assert!(
            at_once <= 1,
            "one frame owed at most, not a second's worth: {at_once}"
        );
        assert!(cadence.next_tick().expect("a tick") > back);
    }

    /// #4782's second review, A8 — a rate that rises does not wait out the
    /// tick the old rate put down: the next tick comes in to one new interval
    /// after the last frame. A rate that falls, or stays, leaves it.
    #[test]
    fn a_rate_that_rises_pulls_the_next_tick_in() {
        let t0 = Instant::now();
        let mut cadence = FrameCadence::new(2);
        assert!(cadence.admit(t0));
        assert_eq!(cadence.next_tick(), Some(t0 + ms(500)));
        cadence.set_fps(2);
        assert_eq!(cadence.next_tick(), Some(t0 + ms(500)), "the same rate");
        cadence.set_fps(1);
        assert_eq!(
            cadence.next_tick(),
            Some(t0 + ms(500)),
            "a fall: from the next tick on"
        );
        cadence.set_fps(50);
        assert_eq!(
            cadence.next_tick(),
            Some(t0 + ms(20)),
            "a rise: one new interval after the last frame"
        );
        cadence.set_fps(50);
        assert_eq!(cadence.next_tick(), Some(t0 + ms(20)), "once");
    }

    /// #4782's second review, A1 — while the pump is paced the stage puts its
    /// next ask before the pump's next take, by its ask's measured time and
    /// [`ALIGN_MARGIN`], once for each due the pump hands it. With no ask
    /// measured yet, with no pace, or with an ask as long as the interval, the
    /// grid runs on as it was.
    #[test]
    fn the_stage_meets_the_pump_s_due_only_with_an_ask_measured_and_room_for_it() {
        let t0 = Instant::now();
        let mut cadence = FrameCadence::new(20);
        assert!(cadence.admit(t0));
        let grid = cadence.next_tick();
        let mut align = Align::default();
        align.follow(&mut cadence, Some(t0 + ms(70)));
        assert_eq!(cadence.next_tick(), grid, "no ask measured yet: the grid");
        align.note_ask(ms(8));
        align.follow(&mut cadence, Some(t0 + ms(70)));
        assert_eq!(
            cadence.next_tick(),
            grid,
            "a due already heard is not met again"
        );
        align.follow(&mut cadence, Some(t0 + ms(120)));
        assert_eq!(
            cadence.next_tick(),
            Some(t0 + ms(110)),
            "the next due, less the ask and the margin"
        );
        // The pump hands over its next due before its take, so where both
        // waits end on one timer tick the next due can come before the stage
        // asked for this one: it waits its turn, or this take finds nothing.
        align.follow(&mut cadence, Some(t0 + ms(170)));
        assert_eq!(
            cadence.next_tick(),
            Some(t0 + ms(110)),
            "the due before it is met first"
        );
        align.asked();
        align.follow(&mut cadence, Some(t0 + ms(170)));
        assert_eq!(cadence.next_tick(), Some(t0 + ms(160)), "then this one");
        align.follow(&mut cadence, None);
        assert_eq!(
            cadence.next_tick(),
            Some(t0 + ms(160)),
            "no pace: the grid runs on"
        );
        let mut slow = Align::default();
        slow.note_ask(ms(49));
        slow.follow(&mut cadence, Some(t0 + ms(220)));
        assert_eq!(
            cadence.next_tick(),
            Some(t0 + ms(160)),
            "an ask as long as the interval: capture-bound, the grid"
        );
        // After a restart (the gate's release) the stage asks at once: a due
        // heard then is met from the next frame on.
        cadence.restart();
        align.follow(&mut cadence, Some(t0 + ms(220)));
        assert_eq!(cadence.next_tick(), None, "after a release: at once");
        assert!(cadence.admit(t0 + ms(150)));
        align.follow(&mut cadence, Some(t0 + ms(220)));
        assert_eq!(cadence.next_tick(), Some(t0 + ms(210)), "then the due, met");
    }

    /// The frames a second a pump encodes over `secs` of a test clock, with a
    /// capture that takes `c` and an encode that takes `e`, on a stage: it
    /// asks at each tick of a `fps` cadence and publishes to a slot, and the
    /// pump takes the newest frame whenever its encoder is free.
    fn staged_fps(c: Duration, e: Duration, fps: u32, secs: u64) -> f64 {
        let t0 = Instant::now();
        let end = t0 + Duration::from_secs(secs);
        let mut encoded = 0u32;
        let slot = LatestSlot::new();
        let mut cadence = FrameCadence::new(fps);
        let mut present_at = t0 + c;
        let mut pump_at = t0;
        while present_at.min(pump_at) <= end {
            if present_at <= pump_at {
                if cadence.admit(present_at) {
                    slot.publish(Staged::new(frame_moving(1), present_at));
                }
                let ask = cadence
                    .next_tick()
                    .map_or(present_at, |t| t.max(present_at));
                present_at = ask + c;
            } else if slot.try_take().is_some() {
                pump_at += e;
                if pump_at <= end {
                    encoded += 1;
                }
            } else {
                pump_at = present_at;
            }
        }
        encoded as f64 / secs as f64
    }

    /// §3.2's model on a test clock, through the real cadence and slot (the
    /// stage's own thread is `the_pump_encodes_at_one_over_the_slower_of_its_
    /// capture_and_its_encode`): 1/max(c, e), where the pump's own clock gives
    /// 1/(c + e), and the cadence's rate when it is the slowest.
    #[test]
    fn the_cadence_and_the_slot_give_one_over_the_slower_on_a_test_clock() {
        let near = |got: f64, want: f64| (got - want).abs() / want < 0.02;
        let (c, e) = (Duration::from_micros(8_160), Duration::from_micros(17_230));
        let staged = staged_fps(c, e, 60, 10);
        assert!(near(staged, 1.0 / e.as_secs_f64()), "staged {staged}");

        // A capture slower than the encode: the stage asks again at once, so
        // the pump gets the capture's own rate.
        let (c, e) = (ms(25), ms(10));
        let staged = staged_fps(c, e, 60, 10);
        assert!(near(staged, 1.0 / c.as_secs_f64()), "staged {staged}");

        // Both faster than the cadence: the cadence's rate, no more.
        let staged = staged_fps(ms(5), ms(5), 30, 10);
        assert!(near(staged, 30.0), "staged {staged}");
    }

    /// A paced pump over `secs` of a test clock, through the real cadence,
    /// slot and [`Align`]: the stage asks at a cadence of `fps`, the pump's
    /// pace, with an ask that takes `c`; the pump takes on its own grid, each
    /// due one interval after its last take (`peer.rs`'s `pace_due`), and
    /// wakes 0 to 4 ms late. Each pass hands the stage the pump's next due
    /// ([`Stage::due`]), which the stage hears at once while it waits for its
    /// tick, and after its ask while it asks. Hands back the mean age of a
    /// taken frame at its take (take − `captured_at`), in ms, the asks, and
    /// the takes.
    fn paced_takes(c: Duration, fps: u32, secs: u64) -> (f64, u32, u32) {
        let t0 = Instant::now();
        let end = t0 + Duration::from_secs(secs);
        let interval = interval_of(fps);
        let slot = LatestSlot::new();
        let mut cadence = FrameCadence::new(fps);
        let mut align = Align::default();
        let mut due = None;
        // The stage asks at once; the pump takes half an interval in.
        let (mut ask_ends, mut free_at) = (Some(t0 + c), t0);
        let mut take_at = t0 + interval / 2;
        let (mut asks, mut takes, mut late) = (1u32, 0u32, 0u32);
        let mut age = Duration::ZERO;
        loop {
            let stage_at =
                ask_ends.unwrap_or_else(|| cadence.next_tick().map_or(free_at, |t| t.max(free_at)));
            if stage_at.min(take_at) > end {
                break;
            }
            if stage_at <= take_at {
                if let Some(at) = ask_ends.take() {
                    align.asked();
                    align.note_ask(c);
                    cadence.admit(at);
                    slot.publish_with(Staged::new(frame_moving(1), at), |new, mut old| {
                        new.absorb(&mut old)
                    });
                    align.follow(&mut cadence, due);
                    free_at = at;
                } else {
                    asks += 1;
                    ask_ends = Some(stage_at + c);
                }
            } else {
                let next = take_at + interval;
                due = Some(next);
                if ask_ends.is_none() {
                    align.follow(&mut cadence, due);
                }
                if let Some(taken) = slot.try_take() {
                    age += take_at - taken.captured_at;
                    takes += 1;
                }
                late = (late + 1) % 5;
                take_at = next + ms(late.into());
            }
        }
        let mean = age.as_secs_f64() * 1000.0 / f64::from(takes.max(1));
        (mean, asks, takes)
    }

    /// #4782's second review, A1 — under the pump's pace the frame it takes
    /// is as old as the stage's ask and its margin: the stage asks just
    /// before the pump's next take. On its own grid the stage's frame waited
    /// for the take half a paced interval on average, 25 ms at a pace of 20.
    /// The stage reads back one frame a take, and a capture slower than the
    /// pace stays capture-bound, as it was.
    #[test]
    fn a_paced_take_finds_a_frame_captured_just_before_it_on_a_test_clock() {
        let c = ms(8);
        let (mean, asks, takes) = paced_takes(c, 20, 10);
        let bound = (c + ALIGN_MARGIN).as_secs_f64() * 1000.0;
        assert!(
            mean <= bound,
            "a mean age of {mean:.1} ms at a pace of 20, against {bound:.1}"
        );
        assert!(asks <= takes + 2, "{asks} asks for {takes} takes");

        let slow = ms(60);
        let (_, asks, _) = paced_takes(slow, 20, 10);
        let own = 10_000 / 60;
        assert!(
            asks.abs_diff(own) <= 3,
            "{asks} asks in 10 s of a 60 ms capture: its own rate, {own}"
        );
    }

    /// The same on the stage's own thread: a capture that answers in 1 ms,
    /// and a pump on its own 50 ms grid that starts half an interval into
    /// the stage's. A taken frame is younger than 15 ms on average; on its
    /// own grid the stage's frame waited about half an interval. A timer
    /// wait on Windows ends on its 15.6 ms tick, which the band allows.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paced_pump_takes_a_frame_captured_just_before_its_take() {
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[], Ask::Blocking(ms(1)), &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test22",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Blocking(ms(1)), s)),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        stage.pace(Some(20));
        tokio::time::sleep(ms(150)).await;
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        let newest = stage.took().expect("what it stands for").captured_at;
        tokio::time::sleep_until(tokio::time::Instant::from_std(newest + ms(25))).await;
        let (mut ages, mut due, mut passes) = (Vec::new(), None::<Instant>, 0usize);
        let from = Instant::now();
        while from.elapsed() < ms(1500) {
            if let Some(at) = due {
                tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
            }
            let next = Instant::now() + ms(50);
            stage.due(Some(next));
            due = Some(next);
            passes += 1;
            if let Ok(Some(_)) = capture.next_frame().await {
                let took = stage.took().expect("what it stands for");
                ages.push(took.captured_at.elapsed());
            }
        }
        let empty = passes - ages.len();
        assert!(ages.len() >= 15, "{} takes in 1.5 s at 20", ages.len());
        let (mean, p50, p95) = summary(&mut ages);
        println!(
            "A1 paced takes: {} of {passes} passes in 1.5 s, age mean {mean:.1} p50 {p50:.1} p95 {p95:.1} ms",
            passes - empty
        );
        // The first pass moves the stage's grid onto the pump's (its frame
        // was taken before the loop), so its take finds nothing.
        assert!(
            empty <= 2,
            "{empty} of {passes} paced takes found no frame: each due is met"
        );
        assert!(
            mean < 15.0,
            "a mean age of {mean:.1} ms (p50 {p50:.1}, p95 {p95:.1}) at a pace of 20"
        );
        drop((capture, stage));
    }

    // ── The slot ────────────────────────────────────────────────────────────

    #[test]
    fn the_newest_value_wins_and_publish_hands_back_the_one_it_replaced() {
        let slot = LatestSlot::new();
        assert_eq!(slot.publish(1), None);
        assert_eq!(slot.publish(2), Some(1), "the reader never took 1");
        assert_eq!(slot.publish(3), Some(2));
        assert_eq!(slot.try_take(), Some(3), "the newest");
        assert_eq!(slot.try_take(), None, "and only once");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_async_take_keeps_its_deadline_and_wakes_on_a_publish() {
        let slot = Arc::new(LatestSlot::<u32>::new());
        let asked = Instant::now();
        assert_eq!(slot.take_until_async(asked + ms(30)).await, None);
        let waited = asked.elapsed();
        assert!(waited >= ms(30), "came back early: {waited:?}");
        assert!(waited < ms(1000), "came back late: {waited:?}");

        // A value that comes while it waits is taken at once.
        let writer = {
            let slot = slot.clone();
            std::thread::spawn(move || {
                std::thread::sleep(ms(20));
                slot.publish(9);
            })
        };
        let asked = Instant::now();
        assert_eq!(slot.take_until_async(asked + ms(5000)).await, Some(9));
        assert!(asked.elapsed() < ms(2000));
        writer.join().unwrap();

        // A close wakes a reader that waits, and a closed slot answers at once.
        let closer = {
            let slot = slot.clone();
            std::thread::spawn(move || {
                std::thread::sleep(ms(20));
                slot.close();
            })
        };
        let asked = Instant::now();
        assert_eq!(slot.take_until_async(asked + ms(5000)).await, None);
        assert!(asked.elapsed() < ms(1000), "the close woke it");
        closer.join().unwrap();
        let asked = Instant::now();
        assert_eq!(slot.take_until_async(asked + ms(5000)).await, None);
        assert!(asked.elapsed() < ms(1000), "closed: at once");
    }

    /// A frame the pump never took passes its motion to its replacement, and
    /// the replacement's damage reads unknown: nothing on this pump reads a
    /// staged frame's damage (the motion is judged per capture), and unknown
    /// is the answer that over-counts (#4782's second review, A5). A frame
    /// that replaced none keeps its own.
    #[test]
    fn a_replaced_frame_passes_its_motion_to_its_replacement() {
        let slot = LatestSlot::new();
        let t0 = Instant::now();
        let rect = |y| DirtyRect {
            x: 0,
            y,
            w: 1000,
            h: 100,
        };
        let staged = |y, at| Staged::new(frame_of(1000, 1000, Damage::Tracked(vec![rect(y)])), at);
        let fold = |new: &mut Staged, mut old: Staged| {
            new.absorb(&mut old);
            old
        };
        slot.publish_with(staged(0, t0), fold);
        assert_eq!(
            slot.try_take().expect("a frame").frame.damage.rects(),
            &[rect(0)],
            "its own"
        );
        slot.publish_with(staged(0, t0), fold);
        slot.publish_with(staged(100, t0 + ms(16)), fold);
        slot.publish_with(staged(200, t0 + ms(33)), fold);
        let taken = slot.try_take().expect("a frame");
        assert!(
            matches!(taken.frame.damage, Damage::Unknown),
            "no union is kept: unknown"
        );
        let motion: Vec<_> = taken.motion.iter().map(|m| (m.at, m.area_pm)).collect();
        assert_eq!(
            motion,
            vec![
                (t0, Some(100)),
                (t0 + ms(16), Some(100)),
                (t0 + ms(33), Some(100))
            ],
            "each capture's motion, oldest first"
        );
        assert_eq!(taken.captured_at, t0 + ms(33));
    }

    // ── Motion ──────────────────────────────────────────────────────────────

    /// An `idle_refine` at the cap's lifted rung, so that motion restores it
    /// (a `Down`), 40 % of the frame its major area.
    fn lifted(t0: Instant) -> IdleRefine {
        let mut refine = IdleRefine::new(true, 0, 400, ms(500), ms(1500));
        refine.on_keepalive(true, false, t0);
        assert!(refine.refined(), "a still start lifts the cap");
        refine
    }

    /// FR-135 §6.2 — the area leg reads the same motion whether the pump takes
    /// every capture or a slow encode lets the slot replace two of every three:
    /// one note per capture, at the capture's own instant, as the stage counted
    /// it.
    #[test]
    fn idle_refine_reads_the_same_motion_with_a_slow_encode_as_the_stage_counted() {
        let t0 = Instant::now();
        let captures: Vec<(Instant, u32)> = (0..30u64)
            .map(|n| {
                (
                    t0 + ms(100) + ms(16) * n as u32,
                    if n % 4 == 3 { 100 } else { 500 },
                )
            })
            .collect();
        let counted = captures.iter().filter(|(_, a)| *a >= 400).count();

        // The pump's staged branch, as the pump runs it (`Took::judge`).
        let took = |s: &Staged| Took {
            captured_at: s.captured_at,
            motion: s.motion.clone(),
        };
        let mut fast = lifted(t0);
        let mut fast_flips = Vec::new();
        let mut fast_major = 0;
        for (at, area) in &captures {
            let staged = Staged::new(frame_moving(*area), *at);
            let (_, judged, major) =
                took(&staged).judge(&mut fast, |flip, _| fast_flips.push((*at, flip)));
            assert!(judged, "a tracked capture is the area leg's");
            if major {
                fast_major += 1;
            }
        }

        let slot = LatestSlot::new();
        let mut slow = lifted(t0);
        let mut slow_flips = Vec::new();
        let mut slow_notes = 0;
        for (n, (at, area)) in captures.iter().enumerate() {
            slot.publish_with(Staged::new(frame_moving(*area), *at), |new, mut old| {
                new.absorb(&mut old);
            });
            if n % 3 == 2 {
                let taken = slot.try_take().expect("a frame");
                slow_notes += taken
                    .motion
                    .iter()
                    .filter(|m| m.area_pm.is_some_and(|a| a >= 400))
                    .count();
                let (at, judged, _) = took(&taken).judge(&mut slow, |flip, _| {
                    slow_flips.push((taken.captured_at, flip));
                });
                assert_eq!(at, Some(taken.captured_at));
                assert!(judged, "three tracked captures are the area leg's");
            }
        }
        assert_eq!(fast_major, counted);
        assert_eq!(slow_notes, counted, "every major capture reached the leg");
        assert!(!fast_flips.is_empty(), "the motion restores the cap");
        assert_eq!(
            fast_flips.iter().map(|(_, f)| *f).collect::<Vec<_>>(),
            slow_flips.iter().map(|(_, f)| *f).collect::<Vec<_>>()
        );
        assert_eq!(fast.refined(), slow.refined());
    }

    /// Finding 6 of #4782's review — the area leg judges each capture a staged
    /// frame stands for, so the bytes leg skips the frame exactly when every
    /// capture was tracked: a replacement too, across a size change here,
    /// whose own damage reads unknown but whose captures each were judged. One
    /// untracked capture leaves the frame to the bytes leg, as on the pump's
    /// own clock.
    #[test]
    fn a_staged_frame_is_judged_on_each_capture_it_stands_for() {
        let t0 = Instant::now();
        let half = |w: u32, h: u32, at| {
            let rect = DirtyRect {
                x: 0,
                y: 0,
                w,
                h: h / 2,
            };
            Staged::new(frame_of(w, h, Damage::Tracked(vec![rect])), at)
        };
        let took = |s: &Staged| Took {
            captured_at: s.captured_at,
            motion: s.motion.clone(),
        };
        let mut newer = half(1000, 1000, t0 + ms(16));
        newer.absorb(&mut half(800, 600, t0));
        assert!(
            matches!(newer.frame.damage, Damage::Unknown),
            "a replacement's damage: unknown"
        );
        let (at, judged, major) = took(&newer).judge(&mut lifted(t0), |_, _| {});
        assert_eq!(at, Some(t0 + ms(16)));
        assert!(judged, "each capture was judged: the bytes leg skips it");
        assert!(major, "half the frame, twice");

        let mut newer = half(1000, 1000, t0 + ms(16));
        newer.absorb(&mut Staged::new(frame_of(1000, 1000, Damage::Unknown), t0));
        let (_, judged, _) = took(&newer).judge(&mut lifted(t0), |_, _| {});
        assert!(!judged, "an untracked capture is the bytes leg's");
    }

    /// #4782's second review, A9 — a capture replayed at its own instant never
    /// goes in behind a note the bytes leg made at its encode, after that
    /// capture: the window stays oldest first, as its prune reads it.
    #[test]
    fn a_replayed_capture_never_goes_in_behind_the_refine_s_last_note() {
        let t0 = Instant::now();
        let mut refine = lifted(t0);
        // An untracked frame's encode, noted by the bytes leg at t0 + 10 ms.
        let _ = refine.note_real_frame(t0 + ms(10), 1, 0);
        // The next staged frame's tracked capture, taken at t0 + 5 ms.
        let motion = [Motion {
            at: t0 + ms(5),
            area_pm: Some(500),
        }];
        assert!(replay_motion(&mut refine, &motion, |_, _| {}), "major");
        assert!(refine.window_in_order(), "the window, oldest first");
        assert_eq!(
            refine.last_real(),
            Some(t0 + ms(10)),
            "no note behind the last"
        );
    }

    // ── What an ask comes back with ─────────────────────────────────────────

    #[test]
    fn every_empty_says_what_it_is_and_an_error_is_lost_or_stopped() {
        let waited = ms(16);
        let instant = Duration::from_micros(100);
        assert!(matches!(
            classify(Ok(Some(frame_moving(1))), waited, None, None),
            CaptureEvent::Frame(_)
        ));
        assert!(matches!(
            classify(Ok(None), waited, None, None),
            CaptureEvent::Idle(IdleWhy::Unchanged)
        ));
        assert!(matches!(
            classify(Ok(None), instant, None, None),
            CaptureEvent::Waiting(WaitWhy::AtOnce)
        ));
        assert!(matches!(
            classify(Ok(None), waited, None, Some(ms(2500))),
            CaptureEvent::Waiting(WaitWhy::NoFirstFrame)
        ));
        assert!(matches!(
            classify(Ok(None), waited, None, Some(ms(500))),
            CaptureEvent::Idle(IdleWhy::Unchanged)
        ));
        assert!(matches!(
            classify(Ok(None), instant, Some(WaitFor::DisplayWake), None),
            CaptureEvent::Waiting(WaitWhy::Parked(WaitFor::DisplayWake))
        ));
        assert!(matches!(
            classify(Err(anyhow::anyhow!("device removed")), waited, None, None),
            CaptureEvent::Lost(_)
        ));
        assert!(matches!(
            classify(Err(StoppedAtScreen.into()), waited, None, None),
            CaptureEvent::Stopped(StopWhy::AtScreen(_))
        ));
    }

    // ── A stage on a thread, with fakes ─────────────────────────────────────

    /// What a fake capture does when asked.
    #[derive(Clone, Copy, Debug)]
    enum Ask {
        Frame,
        Empty,
        Fail,
        StopAtScreen,
        /// A frame, after holding the stage's thread this long: a readback, or
        /// a call that blocks (a Windows open's waits, a portal ask's reap).
        Blocking(Duration),
        Panic,
        /// Nothing new, at once: scrap's acquire of 0 on a still screen.
        AtOnce,
    }

    /// What the fakes saw, shared with the test.
    #[derive(Default)]
    struct Seen {
        live: AtomicUsize,
        asks: AtomicUsize,
        /// When each ask began.
        asked_at: Mutex<Vec<Instant>>,
        /// `monitor_count` calls: scrap and WGC enumerate the displays for it.
        monitor_counts: AtomicUsize,
        /// What every fake answers from now on, in place of its script.
        next: Mutex<Option<Ask>>,
        /// The thread each ask ran on.
        asked_on: Mutex<Vec<String>>,
        /// The thread each fake was dropped on.
        dropped_on: Mutex<Vec<String>>,
        /// How many fakes were live when each open ran.
        live_at_open: Mutex<Vec<usize>>,
        ladder: Mutex<Vec<(String, String)>>,
        fps: Mutex<Vec<u32>>,
        caps: Mutex<Vec<Option<(u32, u32)>>>,
    }

    struct Fake {
        name: &'static str,
        script: VecDeque<Ask>,
        then: Ask,
        seen: Arc<Seen>,
        /// The arm it names as its rung, when the test moves it; else its name.
        rung: Option<Arc<Mutex<&'static str>>>,
        arm: Option<CaptureArm>,
    }

    impl Fake {
        fn new(name: &'static str, script: &[Ask], then: Ask, seen: &Arc<Seen>) -> Box<Self> {
            seen.live.fetch_add(1, Ordering::SeqCst);
            Box::new(Self {
                name,
                script: script.iter().copied().collect(),
                then,
                seen: seen.clone(),
                rung: None,
                arm: None,
            })
        }

        /// A fake whose rung the test holds.
        fn on_arm(
            name: &'static str,
            arm: &Arc<Mutex<&'static str>>,
            script: &[Ask],
            then: Ask,
            seen: &Arc<Seen>,
        ) -> Box<Self> {
            let mut fake = Self::new(name, script, then, seen);
            fake.rung = Some(arm.clone());
            fake
        }
    }

    type Opening = Pin<Box<dyn Future<Output = Box<dyn ScreenCapture>> + Send>>;

    fn thread_name() -> String {
        std::thread::current().name().unwrap_or("").to_string()
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            lock(&self.seen.dropped_on).push(thread_name());
            self.seen.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl ScreenCapture for Fake {
        async fn next_frame(&mut self) -> Result<Option<Frame>> {
            lock(&self.seen.asked_at).push(Instant::now());
            let n = self.seen.asks.fetch_add(1, Ordering::SeqCst) + 1;
            lock(&self.seen.asked_on).push(thread_name());
            let scripted = self.script.pop_front().unwrap_or(self.then);
            let ask = (*lock(&self.seen.next)).unwrap_or(scripted);
            match ask {
                Ask::Blocking(held) => std::thread::sleep(held),
                Ask::AtOnce => {}
                _ => tokio::time::sleep(ms(1)).await,
            }
            match ask {
                Ask::Frame | Ask::Blocking(_) => {
                    let mut frame = frame_moving(10);
                    // Which fake made it, and on which ask, for a test that
                    // tells frames apart.
                    frame.monitor = self.name.len() as u8;
                    frame.monotonic_us = n as u64;
                    Ok(Some(frame))
                }
                Ask::Empty => {
                    tokio::time::sleep(ms(15)).await;
                    Ok(None)
                }
                Ask::AtOnce => Ok(None),
                Ask::Fail => Err(anyhow::anyhow!("the fake's device is gone")),
                Ask::StopAtScreen => Err(StoppedAtScreen.into()),
                Ask::Panic => panic!("the fake capture panicked"),
            }
        }
        fn monitor_count(&self) -> u8 {
            self.seen.monitor_counts.fetch_add(1, Ordering::SeqCst);
            1
        }
        fn refresh_hz(&self) -> Option<u16> {
            Some(60)
        }
        fn backend(&self) -> &'static str {
            self.name
        }
        fn rung(&self) -> &'static str {
            self.rung.as_ref().map_or(self.name, |arm| *lock(arm))
        }
        fn arm(&self) -> Option<CaptureArm> {
            self.arm
        }
        /// Every ask counts, so a test sees the facts that move follow it.
        fn frames_unchanged(&self) -> u64 {
            self.seen.asks.load(Ordering::SeqCst) as u64
        }
        fn set_target_fps(&mut self, fps: u32) {
            lock(&self.seen.fps).push(fps);
        }
        fn set_output_cap(&mut self, target: Option<(u32, u32)>) {
            lock(&self.seen.caps).push(target);
        }
    }

    /// An opener that records how many fakes were live when it ran, and opens
    /// what `next` makes.
    fn opener(
        seen: &Arc<Seen>,
        next: impl Fn(&Arc<Seen>) -> Box<dyn ScreenCapture> + Send + 'static,
    ) -> Opener {
        let seen = seen.clone();
        Box::new(move |_fps| {
            lock(&seen.live_at_open).push(seen.live.load(Ordering::SeqCst));
            let fresh = next(&seen);
            Box::pin(async move { fresh })
        })
    }

    fn ladder(seen: &Arc<Seen>) -> Ladder {
        let seen = seen.clone();
        Box::new(move |from, to, _why| {
            lock(&seen.ladder).push((from.to_string(), to.to_string()));
        })
    }

    /// Ask until `want` says yes, or `within` passes.
    async fn ask_until(
        capture: &mut Box<dyn ScreenCapture>,
        within: Duration,
        want: impl Fn(&Result<Option<Frame>>) -> bool,
    ) -> Result<Option<Frame>> {
        let deadline = Instant::now() + within;
        loop {
            let got = capture.next_frame().await;
            if want(&got) || Instant::now() >= deadline {
                return got;
            }
        }
    }

    async fn until(within: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + within;
        while !done() {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(ms(5)).await;
        }
        true
    }

    /// How many asks the fakes take over the next `d`.
    async fn asks_in(seen: &Seen, d: Duration) -> usize {
        let from = seen.asks.load(Ordering::SeqCst);
        tokio::time::sleep(d).await;
        seen.asks.load(Ordering::SeqCst) - from
    }

    /// Whether the fakes take `n` more asks within 2 s.
    async fn asks_past(seen: &Seen, n: usize) -> bool {
        let from = seen.asks.load(Ordering::SeqCst);
        until(ms(2000), || seen.asks.load(Ordering::SeqCst) >= from + n).await
    }

    fn is_frame(got: &Result<Option<Frame>>) -> bool {
        matches!(got, Ok(Some(_)))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_stage_asks_on_its_own_thread_at_the_cadence_and_hands_over_the_newest() {
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[], Ask::Frame, &seen);
        let (mut capture, stage) = start(
            first,
            50,
            "test01",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let stage = stage.expect("on a runtime, the capture moves onto a stage");
        let got = ask_until(&mut capture, ms(2000), |g| matches!(g, Ok(Some(_)))).await;
        assert!(matches!(got, Ok(Some(_))), "a frame through the slot");
        let took = stage.took().expect("what the frame stands for");
        assert!(!took.motion.is_empty());
        assert!(
            lock(&seen.asked_on).iter().all(|t| t == "rc-cap-test01"),
            "asked on the stage's own thread: {:?}",
            lock(&seen.asked_on)
        );

        // A capture that always has a frame is asked once a tick, not as often
        // as it answers: 50 a second.
        let asks = seen.asks.load(Ordering::SeqCst);
        tokio::time::sleep(ms(400)).await;
        let asked = seen.asks.load(Ordering::SeqCst) - asks;
        assert!(
            (10..=26).contains(&asked),
            "{asked} asks in 400 ms at 50 a second"
        );

        // The pump took nothing for those 400 ms: its next ask is the frame of
        // the stage's last ask, the newest through the thread, and it stands
        // for every capture since the frame before.
        let asked = seen.asks.load(Ordering::SeqCst) as u64;
        let Ok(Some(newest)) = capture.next_frame().await else {
            panic!("a frame on the slot");
        };
        assert!(
            newest.monotonic_us + 1 >= asked,
            "the newest: ask {} of {asked}",
            newest.monotonic_us
        );
        let took = stage.took().expect("what it stands for");
        assert!(
            took.motion.len() >= 5,
            "it stands for {} captures",
            took.motion.len()
        );

        // The pump's setters reach the capture on the stage.
        capture.set_target_fps(30);
        capture.set_output_cap(Some((1280, 720)));
        assert!(until(ms(2000), || !lock(&seen.caps).is_empty()).await);
        assert_eq!(*lock(&seen.fps), vec![30]);
        assert_eq!(*lock(&seen.caps), vec![Some((1280, 720))]);
        assert_eq!(capture.backend(), "fake");
        assert_eq!(capture.refresh_hz(), Some(60));
        drop((capture, stage));
    }

    /// #3272 — 15 of 16 reopens fell to GDI because the open ran while the old
    /// capture still held the seat. On the stage the old one goes first, then
    /// the open, then one notice: a ladder step, as its backend changed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_releases_the_old_capture_before_it_opens_the_new() {
        let seen = Arc::new(Seen::default());
        // A frame, then twenty empties (time for the pump's cap to land on
        // this capture), then the device is lost.
        let mut script = vec![Ask::Frame];
        script.extend([Ask::Empty; 20]);
        script.push(Ask::Fail);
        let first = Fake::new("fake", &script, Ask::Empty, &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test02",
            opener(&seen, |s| Fake::new("other", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        capture.set_output_cap(Some((1920, 1080)));
        assert!(
            until(ms(2000), || !lock(&seen.caps).is_empty()).await,
            "the cap reached the first capture"
        );
        assert!(lock(&seen.live_at_open).is_empty(), "before the loss");
        let reopened = until(ms(5000), || capture.backend() == "other").await;
        assert!(reopened, "the stage reopened its lost capture");
        assert_eq!(
            *lock(&seen.live_at_open),
            vec![0],
            "no capture was live when the open ran"
        );
        let other = "other".len() as u8;
        let got = ask_until(
            &mut capture,
            ms(2000),
            |g| matches!(g, Ok(Some(f)) if f.monitor == other),
        )
        .await;
        assert!(
            matches!(got, Ok(Some(f)) if f.monitor == other),
            "frames again, from the new capture"
        );
        assert_eq!(
            *lock(&seen.ladder),
            vec![("fake".to_string(), "other".to_string())],
            "one step"
        );
        assert_eq!(stage.take_rungs(), 1);
        assert_eq!(stage.take_rungs(), 0, "taken once");
        assert_eq!(
            *lock(&seen.caps),
            vec![Some((1920, 1080)); 2],
            "the pump's cap, on the old capture and again on the new one"
        );
        assert_eq!(seen.live.load(Ordering::SeqCst), 1);
        drop((capture, stage));
    }

    /// §2.4 — a reopen that landed on Noop parked an hour and told nobody. On
    /// the stage it stops, and the pump's next ask says why.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_onto_no_capture_stops_with_its_reason() {
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[Ask::Fail], Ask::Empty, &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test03",
            opener(&seen, |_| {
                Box::new(NoopCapture::unavailable(CaptureUnavailable::new(
                    CaptureUnavailableCode::Permission,
                    "screen recording is not allowed",
                )))
            }),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        let got = ask_until(&mut capture, ms(5000), |g| g.is_err()).await;
        let e = got.err().expect("the stage stopped");
        let reason = stopped_reason(&e);
        assert_eq!(reason.code, CaptureUnavailableCode::Permission);
        assert_eq!(reason.detail, "screen recording is not allowed");
        assert_eq!(
            capture.unavailable().map(|r| r.code),
            Some(CaptureUnavailableCode::Permission)
        );
        assert_eq!(
            *lock(&seen.ladder),
            vec![("fake".to_string(), "none".to_string())]
        );
        assert_eq!(stage.take_rungs(), 1);
        assert_eq!(seen.live.load(Ordering::SeqCst), 0, "and nothing is held");
        drop((capture, stage));
    }

    /// FR-93 P6c — the person at the screen stopped the share: the pump's own
    /// rule runs on the error the capture gave.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopped_at_the_screen_reaches_the_pump_as_the_capture_s_own_error() {
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[Ask::StopAtScreen], Ask::Empty, &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test04",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Empty, s)),
            ladder(&seen),
        );
        assert!(stage.is_some());
        let got = ask_until(&mut capture, ms(5000), |g| g.is_err()).await;
        assert!(crate::capture::stopped_at_screen(
            &got.err().expect("stopped")
        ));
        assert!(lock(&seen.live_at_open).is_empty(), "and nothing reopened");
        drop((capture, stage));
    }

    /// No thread, no capture outlives its session (a SYSTEM daemon on a
    /// fleet): the stage ends and drops its capture, on its own thread, when
    /// the session ends, when the capture stops, and when the pump is aborted,
    /// each within one bounded wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_stage_ends_and_lets_go_of_its_capture_on_every_way_out() {
        // The session ends: the pump's end is dropped.
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[], Ask::Empty, &seen);
        let (capture, stage) = start(
            first,
            60,
            "test05",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Empty, s)),
            ladder(&seen),
        );
        let shared = stage.as_ref().expect("a stage").shared.clone();
        assert!(until(ms(2000), || seen.asks.load(Ordering::SeqCst) > 0).await);
        let dropping = Instant::now();
        drop((capture, stage));
        assert!(dropping.elapsed() < STOP_WAIT + ms(500));
        assert!(
            *lock(&shared.ended),
            "the thread ended before the drop returned"
        );
        assert_eq!(seen.live.load(Ordering::SeqCst), 0);
        assert_eq!(*lock(&seen.dropped_on), vec!["rc-cap-test05".to_string()]);

        // The capture stops: the stage ends by itself, before the pump does.
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[Ask::Fail], Ask::Empty, &seen);
        let (capture, stage) = start(
            first,
            60,
            "test06",
            opener(&seen, |_| {
                Box::new(NoopCapture::unavailable(CaptureUnavailable::new(
                    CaptureUnavailableCode::NoDisplay,
                    "no display",
                )))
            }),
            ladder(&seen),
        );
        let shared = stage.as_ref().expect("a stage").shared.clone();
        assert!(
            until(ms(5000), || *lock(&shared.ended)).await,
            "ended by itself"
        );
        assert_eq!(seen.live.load(Ordering::SeqCst), 0);
        drop((capture, stage));

        // The pump is aborted while it waits for a frame.
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[], Ask::Empty, &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test07",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Empty, s)),
            ladder(&seen),
        );
        let shared = stage.as_ref().expect("a stage").shared.clone();
        let pump = tokio::spawn(async move {
            let _stage = stage;
            loop {
                let _ = capture.next_frame().await;
            }
        });
        assert!(until(ms(2000), || seen.asks.load(Ordering::SeqCst) > 0).await);
        pump.abort();
        assert!(pump.await.unwrap_err().is_cancelled());
        assert!(
            until(STOP_WAIT + ms(500), || *lock(&shared.ended)).await,
            "the stage ended with the aborted pump"
        );
        assert_eq!(seen.live.load(Ordering::SeqCst), 0);

        // The session ends while the capture's own call holds the stage's
        // thread past the drop's wait (a portal ask's reap, a readback): the
        // drop waits its bound, leaves the stage to end, and returns; the
        // stage lets go of the capture on its own thread when the call is back.
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[Ask::Frame], Ask::Blocking(ms(1500)), &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test08",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        assert!(
            until(ms(2000), || seen.asks.load(Ordering::SeqCst) >= 2).await,
            "inside the call that blocks"
        );
        let dropping = Instant::now();
        drop((capture, stage));
        let waited = dropping.elapsed();
        assert!(
            waited >= STOP_WAIT - ms(50) && waited < STOP_WAIT + ms(300),
            "the drop waited its bound and returned: {waited:?}"
        );
        assert!(
            until(ms(3000), || seen.live.load(Ordering::SeqCst) == 0).await,
            "the capture went when its call came back"
        );
        assert_eq!(*lock(&seen.dropped_on), vec!["rc-cap-test08".to_string()]);

        // The same inside a reopen's open that blocks (SystemContext's init
        // retries on Windows run inline): the capture that open hands over
        // after the session ended is dropped at once, on the stage's thread.
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[Ask::Fail], Ask::Empty, &seen);
        let late: Opener = {
            let seen = seen.clone();
            Box::new(move |_fps| {
                let seen = seen.clone();
                Box::pin(async move {
                    // In the open's first poll, which then holds the thread.
                    lock(&seen.live_at_open).push(seen.live.load(Ordering::SeqCst));
                    std::thread::sleep(ms(1500));
                    Fake::new("late", &[], Ask::Frame, &seen) as Box<dyn ScreenCapture>
                }) as Opening
            })
        };
        let (capture, stage) = start(first, 60, "test09", late, ladder(&seen));
        assert!(
            until(ms(3000), || !lock(&seen.live_at_open).is_empty()).await,
            "inside the open that blocks"
        );
        let dropping = Instant::now();
        drop((capture, stage));
        let waited = dropping.elapsed();
        assert!(
            waited >= STOP_WAIT - ms(50) && waited < STOP_WAIT + ms(300),
            "the drop waited its bound and returned: {waited:?}"
        );
        assert!(
            until(ms(3000), || lock(&seen.dropped_on).len() == 2).await,
            "the late capture was dropped"
        );
        assert_eq!(seen.live.load(Ordering::SeqCst), 0);
        assert_eq!(
            *lock(&seen.dropped_on),
            vec!["rc-cap-test09".to_string(); 2]
        );

        // The capture panics: the stage ends and lets go of it on its way out,
        // and the pump's next ask says why.
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[Ask::Frame], Ask::Panic, &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test10",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let got = ask_until(&mut capture, ms(5000), |g| g.is_err()).await;
        let reason = stopped_reason(&got.err().expect("the stage ended"));
        assert_eq!(reason.code, CaptureUnavailableCode::BackendError);
        assert_eq!(reason.detail, "the capture stage panicked");
        assert_eq!(seen.live.load(Ordering::SeqCst), 0);
        assert_eq!(*lock(&seen.dropped_on), vec!["rc-cap-test10".to_string()]);
        drop((capture, stage));
    }

    /// Finding 1 of #4782's review — the open's facts are read when it opens,
    /// and not after every ask: scrap and WGC enumerate the displays for
    /// `monitor_count` (an X connection, a DXGI factory), which an idle screen
    /// would pay 60 times a second. What moves while a capture runs is read
    /// after each ask.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_open_s_facts_are_read_once_an_open_and_what_moves_after_each_ask() {
        let seen = Arc::new(Seen::default());
        let mut script = vec![Ask::Frame; 12];
        script.push(Ask::Fail);
        let first = Fake::new("fake", &script, Ask::Frame, &seen);
        let (capture, stage) = start(
            first,
            60,
            "test11",
            opener(&seen, |s| Fake::new("other", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        assert!(
            until(ms(5000), || capture.backend() == "other").await,
            "reopened"
        );
        let asked = asks_in(&seen, ms(500)).await;
        assert!(asked >= 10, "it went on asking: {asked}");
        assert_eq!(
            seen.monitor_counts.load(Ordering::SeqCst),
            2,
            "once at the start and once at the reopen"
        );
        assert_eq!(capture.monitor_count(), 1);
        let unchanged = capture.frames_unchanged();
        assert!(
            until(ms(2000), || capture.frames_unchanged() > unchanged).await,
            "what moves follows the asks"
        );
        drop((capture, stage));
    }

    /// §6.2 — the cadence follows the pump's pace: a pump `FpsPace` paces
    /// takes fewer frames, and the stage asks at that rate, so it reads back
    /// no frame the pump would not take. The pace is the cadence's alone (the
    /// capture's own rate and its open gate do not move), and the capture's
    /// rate below it wins.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_cadence_follows_the_pump_s_pace_and_the_capture_keeps_its_rate() {
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[], Ask::Frame, &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test12",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        stage.pace(Some(20));
        tokio::time::sleep(ms(150)).await;
        let paced = asks_in(&seen, ms(1000)).await;
        assert!(
            (15..=25).contains(&paced),
            "{paced} asks in 1 s at a pace of 20"
        );
        assert!(lock(&seen.fps).is_empty(), "the capture's rate never moved");
        capture.set_target_fps(10);
        tokio::time::sleep(ms(250)).await;
        let slower = asks_in(&seen, ms(1000)).await;
        assert!((6..=14).contains(&slower), "{slower} asks in 1 s at 10");
        assert_eq!(*lock(&seen.fps), vec![10]);
        capture.set_target_fps(60);
        stage.pace(None);
        tokio::time::sleep(ms(150)).await;
        let free = asks_in(&seen, ms(500)).await;
        assert!(free >= 20, "{free} asks in 500 ms with no pace, at 60");
        drop((capture, stage));
    }

    /// §6.2 — while the pump's gate holds, the stage reads back nothing: no
    /// frame the pump cannot take. It keeps its newest frame, and once the gate
    /// opens it asks at once, so the first frame the pump takes was captured
    /// after the gate opened, with the kept frame's motion folded in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn while_the_gate_holds_the_stage_reads_back_nothing_then_hands_over_a_fresh_frame() {
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[], Ask::Frame, &seen);
        let (mut capture, stage) = start(
            first,
            20,
            "test13",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        let _ = stage.took();
        tokio::time::sleep(ms(120)).await;
        stage.hold();
        tokio::time::sleep(ms(100)).await;
        let held = asks_in(&seen, ms(400)).await;
        assert_eq!(held, 0, "{held} asks while the gate held");
        let opened = Instant::now();
        stage.pace(None);
        let got = ask_until(&mut capture, ms(2000), is_frame).await;
        assert!(is_frame(&got));
        let took = stage.took().expect("what it stands for");
        assert!(took.captured_at >= opened, "captured once the gate opened");
        assert!(
            took.captured_at.elapsed() <= interval_of(20),
            "no older than one cadence interval when taken"
        );
        assert!(
            took.motion.len() >= 2,
            "the kept frame's motion, then the fresh one's: {}",
            took.motion.len()
        );
        let asked = asks_in(&seen, ms(500)).await;
        assert!(asked >= 6, "{asked} asks in 500 ms at 20, after the gate");
        drop((capture, stage));
    }

    /// And when the screen did not change while the gate held, the frame the
    /// stage kept is the screen now: the pump takes it once the gate opens,
    /// stamped when the capture said so, so it is neither freed unseen nor
    /// handed over as old.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_frame_kept_while_the_gate_held_is_the_one_taken_when_nothing_changed() {
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[], Ask::Frame, &seen);
        let (mut capture, stage) = start(
            first,
            20,
            "test14",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        tokio::time::sleep(ms(120)).await;
        stage.hold();
        *lock(&seen.next) = Some(Ask::Empty);
        tokio::time::sleep(ms(100)).await;
        let last = seen.asks.load(Ordering::SeqCst) as u64;
        let opened = Instant::now();
        stage.pace(None);
        let got = ask_until(&mut capture, ms(2000), is_frame).await;
        let Ok(Some(kept)) = got else {
            panic!("the kept frame, once the gate opened");
        };
        assert!(
            kept.monotonic_us <= last,
            "a frame from before the gate: ask {} of {last}",
            kept.monotonic_us
        );
        let took = stage.took().expect("what it stands for");
        assert!(
            took.captured_at >= opened,
            "stamped when the capture said nothing changed"
        );
        drop((capture, stage));
    }

    /// A capture whose "nothing changed" comes at once, as scrap's acquire of 0
    /// does, never says so by waiting: the frame kept through the hold goes to
    /// the pump once a cadence interval has passed with no fresh one, and not
    /// before, stamped then.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_kept_frame_goes_over_a_cadence_interval_on_when_the_capture_answers_at_once() {
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[], Ask::Frame, &seen);
        let (mut capture, stage) = start(
            first,
            20,
            "test14b",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        tokio::time::sleep(ms(120)).await;
        stage.hold();
        *lock(&seen.next) = Some(Ask::AtOnce);
        tokio::time::sleep(ms(100)).await;
        let last = seen.asks.load(Ordering::SeqCst) as u64;
        let opened = Instant::now();
        stage.pace(None);
        assert!(
            matches!(capture.next_frame().await, Ok(None)),
            "nothing within the interval: the capture may still have a fresh one"
        );
        let got = ask_until(&mut capture, ms(2000), is_frame).await;
        let Ok(Some(kept)) = got else {
            panic!("the kept frame, a cadence interval on");
        };
        assert!(
            kept.monotonic_us <= last,
            "a frame from before the gate: ask {} of {last}",
            kept.monotonic_us
        );
        let took = stage.took().expect("what it stands for");
        assert!(
            took.captured_at >= opened + interval_of(20),
            "stamped once the interval had passed"
        );
        drop((capture, stage));
    }

    /// #3272 (§6.9) — a capture that falls back inside itself, as the
    /// SYSTEM-context capture falls from DXGI to GDI, is one ladder step and
    /// one rung, with no reopen, and so is its climb back; its backend reads
    /// as it did.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fall_in_place_and_a_climb_back_are_a_ladder_step_each() {
        let seen = Arc::new(Seen::default());
        let arm = Arc::new(Mutex::new("dxgi-direct"));
        let first = Fake::on_arm("system-context", &arm, &[], Ask::Frame, &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test15",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        assert_eq!(stage.take_rungs(), 0);
        *lock(&arm) = "gdi";
        assert!(
            until(ms(2000), || !lock(&seen.ladder).is_empty()).await,
            "a step"
        );
        assert_eq!(
            *lock(&seen.ladder),
            vec![("dxgi-direct".to_string(), "gdi".to_string())]
        );
        assert_eq!(stage.take_rungs(), 1);
        assert_eq!(capture.backend(), "system-context");
        *lock(&arm) = "dxgi-direct";
        assert!(
            until(ms(2000), || lock(&seen.ladder).len() == 2).await,
            "and the climb back"
        );
        assert_eq!(stage.take_rungs(), 1);
        assert!(lock(&seen.live_at_open).is_empty(), "in place: no reopen");
        drop((capture, stage));
    }

    /// And a reopen compares the rung: a SYSTEM-context capture that reopens
    /// on GDI is a step, though its backend reads the same before and after.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_onto_another_arm_of_the_same_backend_is_one_ladder_step() {
        let seen = Arc::new(Seen::default());
        let dxgi = Arc::new(Mutex::new("dxgi-direct"));
        let first = Fake::on_arm("system-context", &dxgi, &[Ask::Fail], Ask::Frame, &seen);
        let (capture, stage) = start(
            first,
            60,
            "test16",
            opener(&seen, |s| {
                let gdi = Arc::new(Mutex::new("gdi"));
                Fake::on_arm("system-context", &gdi, &[], Ask::Frame, s)
            }),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        assert!(
            until(ms(3000), || !lock(&seen.ladder).is_empty()).await,
            "a step"
        );
        assert_eq!(
            *lock(&seen.ladder),
            vec![("dxgi-direct".to_string(), "gdi".to_string())]
        );
        assert_eq!(stage.take_rungs(), 1);
        assert_eq!(*lock(&seen.live_at_open), vec![0], "one reopen");
        assert_eq!(capture.backend(), "system-context");
        drop((capture, stage));
    }

    /// #3918 — from the moment the old capture goes until the new one's facts
    /// are written, a reopen reads no arm: the fail-closed answer, so a pump
    /// that publishes its video info meanwhile never names the old arm after
    /// the pipeline's clear. And once they are written, the pump hears that
    /// the reopen landed, so it sends its video info again with the new arm
    /// (#4782's second review, A3).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_reads_no_arm_until_the_new_capture_s_facts_are_written() {
        let seen = Arc::new(Seen::default());
        let mut first = Fake::new("drm", &[Ask::Frame, Ask::Fail], Ask::Empty, &seen);
        first.arm = Some(CaptureArm::Drm);
        let gate = Arc::new(tokio::sync::Notify::new());
        let held: Opener = {
            let (seen, gate) = (seen.clone(), gate.clone());
            Box::new(move |_fps| {
                let (seen, gate) = (seen.clone(), gate.clone());
                Box::pin(async move {
                    gate.notified().await;
                    let mut fresh = Fake::new("scrap", &[], Ask::Frame, &seen);
                    fresh.arm = Some(CaptureArm::X11);
                    fresh as Box<dyn ScreenCapture>
                }) as Opening
            })
        };
        let (capture, stage) = start(first, 60, "test17", held, ladder(&seen));
        let stage = stage.expect("a stage");
        assert_eq!(capture.arm(), Some(CaptureArm::Drm), "the open's");
        assert!(
            until(ms(3000), || capture.arm().is_none()).await,
            "no arm while the reopen runs"
        );
        tokio::time::sleep(ms(100)).await;
        assert_eq!(capture.arm(), None, "nor later, while the open is held");
        assert_eq!(seen.live.load(Ordering::SeqCst), 0, "the old one is gone");
        assert_eq!(
            stage.take_reopens(),
            0,
            "none landed while the open is held"
        );
        gate.notify_one();
        assert!(
            until(ms(3000), || capture.arm() == Some(CaptureArm::X11)).await,
            "the new capture's"
        );
        assert!(
            until(ms(1000), || stage.shared.reopens.load(Ordering::Acquire)
                > 0)
            .await,
            "the pump hears that the reopen landed"
        );
        assert_eq!(stage.take_reopens(), 1);
        assert_eq!(stage.take_reopens(), 0, "taken once");
        drop((capture, stage));
    }

    /// §3.2's model on the stage's own thread: a capture that holds its thread
    /// 20 ms and an encode that holds the pump's 30 ms run side by side, so the
    /// pump encodes at 1/max(c, e), 33 a second, not 1/(c + e), 20, as on its
    /// own clock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_pump_encodes_at_one_over_the_slower_of_its_capture_and_its_encode() {
        const C: Duration = Duration::from_millis(20);
        const E: Duration = Duration::from_millis(30);
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[], Ask::Blocking(C), &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test18",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Blocking(C), s)),
            ladder(&seen),
        );
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        let (from, mut encoded) = (Instant::now(), 0u32);
        while from.elapsed() < ms(1500) {
            if let Ok(Some(_)) = capture.next_frame().await {
                encoded += 1;
                // The encode, holding the pump's thread.
                std::thread::sleep(E);
            }
        }
        let rate = f64::from(encoded) / from.elapsed().as_secs_f64();
        assert!(
            rate > 27.0,
            "{rate:.1} a second: 1/max(c, e) is 33, 1/(c + e) 20"
        );
        assert!(rate < 36.0, "{rate:.1} a second, faster than the encode");
        drop((capture, stage));
    }

    /// #4782's second review, A2 — a rate the pump asks while a reopen waits
    /// is the rate the reopen opens at: the newest of the two holds. Both wait
    /// here behind an ask that holds the stage's thread, as a transport flip
    /// and the rate the pump's rebuilt encoder asks for can.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rate_asked_while_a_reopen_waits_is_the_rate_it_opens_at() {
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[Ask::Frame], Ask::Blocking(ms(300)), &seen);
        let (mut capture, stage) = start(
            first,
            20,
            "test23",
            opener(&seen, |s| Fake::new("other", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        assert!(
            until(ms(2000), || seen.asks.load(Ordering::SeqCst) >= 2).await,
            "inside the ask that holds the thread"
        );
        stage.reopen_at(30);
        capture.set_target_fps(60);
        assert!(
            until(ms(3000), || capture.backend() == "other").await,
            "reopened"
        );
        let rates = lock(&seen.fps).clone();
        assert_eq!(rates.last(), Some(&60), "the rates set: {rates:?}");
        tokio::time::sleep(ms(150)).await;
        let asked = asks_in(&seen, ms(500)).await;
        assert!(asked >= 20, "{asked} asks in 500 ms at 60");
        drop((capture, stage));
    }

    /// The set-up the two cells below share: a stage at 20 whose capture has
    /// put frames the pump has not taken into the slot, then held by the
    /// pump's gate. A reopen opens "other", which says nothing changed to
    /// every ask.
    async fn held_with_a_frame_waiting(
        label: &str,
        seen: &Arc<Seen>,
    ) -> (Box<dyn ScreenCapture>, Stage) {
        let first = Fake::new("fake", &[], Ask::Frame, seen);
        let (mut capture, stage) = start(
            first,
            20,
            label,
            opener(seen, |s| {
                *lock(&s.next) = None;
                Fake::new("other", &[], Ask::Empty, s)
            }),
            ladder(seen),
        );
        let stage = stage.expect("a stage");
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        tokio::time::sleep(ms(120)).await;
        stage.hold();
        tokio::time::sleep(ms(100)).await;
        (capture, stage)
    }

    /// For 600 ms, no frame the old capture made reaches the pump: each one
    /// is numbered by its ask, and `last` is the old capture's last ask.
    async fn nothing_from_before_the_reopen(capture: &mut Box<dyn ScreenCapture>, last: u64) {
        let deadline = Instant::now() + ms(600);
        while Instant::now() < deadline {
            if let Ok(Some(f)) = capture.next_frame().await {
                assert!(
                    f.monotonic_us > last,
                    "a frame of the old capture, handed over by the new one: ask {} of {last}",
                    f.monotonic_us
                );
            }
        }
    }

    /// #4782's second review, A4 — a frame withheld when the gate opened was
    /// the old capture's, and only that capture's "nothing changed" makes it
    /// the screen now: a reopen lets go of it, so the new capture never hands
    /// it over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopened_capture_never_hands_over_the_frame_withheld_at_the_gate() {
        let seen = Arc::new(Seen::default());
        let (mut capture, stage) = held_with_a_frame_waiting("test19", &seen).await;
        *lock(&seen.next) = Some(Ask::Fail);
        let last = seen.asks.load(Ordering::SeqCst) as u64;
        stage.pace(None);
        assert!(
            until(ms(3000), || capture.backend() == "other").await,
            "the old capture failed once the gate opened, and the stage reopened it"
        );
        nothing_from_before_the_reopen(&mut capture, last).await;
        drop((capture, stage));
    }

    /// The order A4 left (#4782's second review, A4; 35's answer to FIX3's
    /// Q1): a reopen while the gate holds, then the release. Nothing is
    /// withheld at the reopen, but the old capture's frame waits in the slot,
    /// and the release would withhold it for the new capture's "nothing
    /// changed" to hand over. From the moment a reopen clears the arm, nothing
    /// the old capture produced reaches the pump.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reopen_while_the_gate_holds_lets_no_frame_of_the_old_capture_through() {
        let seen = Arc::new(Seen::default());
        let (mut capture, stage) = held_with_a_frame_waiting("test24", &seen).await;
        let last = seen.asks.load(Ordering::SeqCst) as u64;
        stage.reopen_at(20);
        assert!(
            until(ms(3000), || capture.backend() == "other").await,
            "the stage reopened while the gate held"
        );
        stage.pace(None);
        nothing_from_before_the_reopen(&mut capture, last).await;
        drop((capture, stage));
    }

    /// #4782's second review, A7 — a change of pixel format in place, as HDR
    /// or ACM turned on moves `dxgi-direct` to `dxgi-direct-fp16`, and back,
    /// is no rung: no ladder step, no count toward `MAX_LADDER`. Nor is a
    /// reopen that comes back on the other format.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pixel_format_change_is_no_ladder_step() {
        let seen = Arc::new(Seen::default());
        let arm = Arc::new(Mutex::new("dxgi-direct"));
        let first = Fake::on_arm("system-context", &arm, &[], Ask::Frame, &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test20",
            opener(&seen, |s| {
                *lock(&s.next) = None;
                let fp16 = Arc::new(Mutex::new("dxgi-direct-fp16"));
                Fake::on_arm("system-context", &fp16, &[], Ask::Frame, s)
            }),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        *lock(&arm) = "dxgi-direct-fp16";
        assert!(asks_past(&seen, 3).await, "asked on the fp16 format");
        *lock(&arm) = "dxgi-direct";
        assert!(asks_past(&seen, 3).await, "and back");
        *lock(&seen.next) = Some(Ask::Fail);
        assert!(
            until(ms(3000), || !lock(&seen.live_at_open).is_empty()).await,
            "reopened"
        );
        assert!(asks_past(&seen, 3).await, "asked on the reopened capture");
        assert!(
            lock(&seen.ladder).is_empty(),
            "no step: {:?}",
            lock(&seen.ladder)
        );
        assert_eq!(stage.take_rungs(), 0);
        drop((capture, stage));
    }

    /// #4782's second review, A8 — a rate that rises is asked at once: with a
    /// pace of 2 lifted, or raised to 20, the stage asks at the new rate from
    /// then on, and does not wait out the half second its last tick put down.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rate_that_rises_is_asked_at_once() {
        let seen = Arc::new(Seen::default());
        let first = Fake::new("fake", &[], Ask::Frame, &seen);
        let (mut capture, stage) = start(
            first,
            60,
            "test21",
            opener(&seen, |s| Fake::new("fake", &[], Ask::Frame, s)),
            ladder(&seen),
        );
        let stage = stage.expect("a stage");
        let _ = ask_until(&mut capture, ms(2000), is_frame).await;
        for rise in [None, Some(20)] {
            stage.pace(Some(2));
            assert!(asks_past(&seen, 1).await, "an ask at a pace of 2");
            tokio::time::sleep(ms(50)).await;
            let risen = Instant::now();
            stage.pace(rise);
            assert!(asks_past(&seen, 1).await, "an ask after the rise");
            let first = lock(&seen.asked_at)
                .iter()
                .copied()
                .find(|at| *at >= risen)
                .expect("an ask after the rise");
            assert!(
                first - risen < ms(50),
                "{:?} after the rise to {rise:?}; the tick put down was 400 ms or more away",
                first - risen
            );
        }
        drop((capture, stage));
    }

    // ── The switch ──────────────────────────────────────────────────────────

    fn paths(legacy: Option<&str>, canary: Option<&str>) -> MediaPaths {
        resolve(&parse(legacy), &parse(canary))
    }

    /// §7.1 — legacy beats canary beats the default, which is off; and the
    /// stage stands on `capture_wait`, so a legacy `capture_wait` implies a
    /// legacy `capture_stage`, names it, and refuses the canary's.
    #[test]
    fn the_stage_runs_where_a_device_s_canary_asks_and_legacy_wins() {
        let both = Some("capture_wait,capture_stage");
        assert!(
            !dc_capture_stage(&paths(None, None), true),
            "off by default"
        );
        assert!(
            dc_capture_stage(&paths(None, both), true),
            "on from the canary"
        );
        assert!(
            !dc_capture_stage(&paths(Some("capture_stage"), both), true),
            "legacy beats canary"
        );
        let s = paths(Some("capture_wait"), both);
        assert!(
            !dc_capture_stage(&s, true),
            "capture_wait in legacy takes it off"
        );
        assert!(
            s.legacy_wire().contains(&"capture_stage"),
            "implied, and named"
        );
        assert!(
            s.refused_wire()
                .contains(&"capture_stage:legacy".to_string())
        );
    }

    /// §6.2 — R4b's stage runs the CPU form only. A session whose capture
    /// opens on GPU frames (`zero_copy` on) is one R4a holds back, read as a
    /// pump reads it at its open (`dc_capture_wait`, then the GPU form's own
    /// reader), so it keeps its pump's own clock on the keys that put a
    /// session on the CPU form onto the stage. Built where a capture can hand
    /// out GPU frames. FR-135 R17 PR 3 (T2a): so does one whose `cross_adapter`
    /// is on where its frames do not land: outside the route's class, or in a
    /// User worker (`pace::walk_in`, T17). Landed frames are the one GPU form
    /// that enters (T2b).
    #[cfg(all(
        target_os = "windows",
        any(feature = "mf-encoder", feature = "wgc-capture")
    ))]
    #[test]
    fn a_session_on_gpu_frames_never_enters_the_stage() {
        use tunnel_core::env::test_env::{Saved, set};
        let _knobs = crate::encode::DENY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _switch = Saved::cleared("ZERO_COPY");
        let both = paths(None, Some("capture_wait,capture_stage"));
        // SAFETY: serialised by DENY_ENV_LOCK; the guard restores it.
        unsafe { set("ZERO_COPY", "0") };
        let cpu = super::super::pace::dc_capture_wait(&both);
        assert!(cpu, "zero copy off: the CPU form waits in its capture");
        assert!(dc_capture_stage(&both, cpu), "and enters the stage");
        // SAFETY: as above.
        unsafe { set("ZERO_COPY", "1") };
        let gpu = super::super::pace::dc_capture_wait(&both);
        assert!(!gpu, "R4a holds a session on GPU frames back");
        assert!(
            !dc_capture_stage(&both, gpu),
            "so it never enters the stage"
        );
        let route = paths(None, Some("capture_wait,capture_stage,cross_adapter"));
        let outside =
            super::super::pace::with_class(false, || super::super::pace::dc_capture_wait(&route));
        assert!(
            !outside,
            "cross_adapter on, outside the class: its GPU frames are the panel's, held back"
        );
        assert!(!dc_capture_stage(&route, outside));
    }

    /// FR-135 R17 PR 3 (T2b), red first: a session whose GPU frames land on
    /// NVENC's adapter (`zero_copy` on, `cross_adapter` on, the SYSTEM worker
    /// on a host in the route's class) waits in its capture and enters the
    /// stage. Its capture hands out no GPU frame on the panel's device, the
    /// one its wait locks (`pace::lands`).
    #[cfg(all(
        target_os = "windows",
        any(feature = "mf-encoder", feature = "wgc-capture")
    ))]
    #[test]
    fn a_session_on_landed_frames_enters_the_stage() {
        use tunnel_core::env::test_env::{Saved, set};
        let _knobs = crate::encode::DENY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _switch = Saved::cleared("ZERO_COPY");
        // SAFETY: serialised by DENY_ENV_LOCK; the guard restores it.
        unsafe { set("ZERO_COPY", "1") };
        let route = paths(None, Some("capture_wait,capture_stage,cross_adapter"));
        let landed =
            super::super::pace::with_class(true, || super::super::pace::dc_capture_wait(&route));
        assert!(landed, "landed frames: R4a does not hold the session back");
        assert!(dc_capture_stage(&route, landed), "and it enters the stage");
        let legacy = paths(
            Some("cross_adapter"),
            Some("capture_wait,capture_stage,cross_adapter"),
        );
        let held =
            super::super::pace::with_class(true, || super::super::pace::dc_capture_wait(&legacy));
        assert!(!held, "rc_media_legacy=cross_adapter: today's hold");
    }

    #[test]
    fn a_canary_for_the_stage_without_capture_wait_is_refused_and_logged() {
        let s = paths(None, Some("capture_stage"));
        assert!(!s.is_new(MediaPath::CaptureStage));
        assert_eq!(
            s.refused_wire(),
            vec!["capture_stage:requires:capture_wait"]
        );
        assert!(s.any_key(), "the session's media-paths line names it");
        assert!(!dc_capture_stage(&s, true));
    }

    /// FR-135 R17 PR 2 — a staged session opens its capture as the pump does:
    /// on the paths that put it on the stage with `copy_readback` on, the open
    /// the pump's opener hands the stage (`pace::dc_open`) carries the readback
    /// and the session, so a SYSTEM-context capture reopened here keeps both.
    #[test]
    fn a_staged_session_s_open_carries_its_readback_and_its_session() {
        let s = paths(None, Some("capture_wait,capture_stage,copy_readback"));
        let session = bson::oid::ObjectId::new();
        assert!(dc_capture_stage(&s, true), "on the stage");
        assert_eq!(
            crate::capture::pace::dc_open(true, &s, session),
            crate::capture::pace::Open {
                paced: true,
                copy_readback: true,
                cross_adapter: false,
                session: Some(session)
            }
        );
    }

    // ── The pump, read from `peer.rs` as compiled ───────────────────────────

    /// `text` as code, its comments dropped and all white space taken out (so a
    /// match holds however rustfmt wraps a line), and where in that code the
    /// identifier `stage` stands on its own: not a field (`.stage`), not a path
    /// (`stage::`), not a part of a longer name, not inside a string. Read on
    /// the tokens, so `if stage` is a mention and `ifstage` would not be.
    fn code_and_mentions(text: &str) -> (String, Vec<usize>) {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let kept: Vec<char> = text.chars().collect();
        let (mut code, mut mentions) = (String::new(), Vec::new());
        let mut i = 0;
        while i < kept.len() {
            let c = kept[i];
            if c == '/' && kept.get(i + 1) == Some(&'/') {
                while i < kept.len() && kept[i] != '\n' {
                    i += 1;
                }
            } else if c == '"' {
                code.push(c);
                i += 1;
                while i < kept.len() && kept[i] != '"' {
                    if kept[i] == '\\' {
                        code.push('\\');
                        i += 1;
                    }
                    if i < kept.len() && !kept[i].is_whitespace() {
                        code.push(kept[i]);
                    }
                    i += 1;
                }
                code.push('"');
                i += 1;
            } else if c.is_whitespace() {
                i += 1;
            } else if word(c) {
                let start = i;
                while i < kept.len() && word(kept[i]) {
                    i += 1;
                }
                let token: String = kept[start..i].iter().collect();
                let after = kept[i..].iter().find(|c| !c.is_whitespace());
                if token == "stage" && !code.ends_with(['.', ':']) && after != Some(&':') {
                    mentions.push(code.len());
                }
                code.push_str(&token);
            } else {
                code.push(c);
                i += 1;
            }
        }
        (code, mentions)
    }

    fn code_of(text: &str) -> String {
        code_and_mentions(text).0
    }

    fn ffmpeg_pump() -> String {
        let src = include_str!("../peer.rs").replace("\r\n", "\n");
        let head = "async fn media_pump_ffmpeg_dc(";
        let rest = &src[src.find(head).expect("the FFmpeg DC pump")..];
        rest[..rest.find("\n}\n").expect("the pump's end")].to_string()
    }

    /// The heartbeat's field, appended after the last one (§7.1 "Version
    /// skew": FR-70's and `rc-shadow-report.cjs`'s parsers read these lines).
    const HEARTBEAT: &str = "capture_wait = pace_capture, capture_stage = stage.is_some(), \
                             \"FFmpeg DC pump heartbeat (≈2s window)\"";

    #[test]
    fn the_heartbeat_appends_capture_stage_after_capture_wait() {
        let (code, _) = code_and_mentions(&ffmpeg_pump());
        assert_eq!(code.matches(&code_of(HEARTBEAT)).count(), 1, "{HEARTBEAT}");
    }

    /// With the switch off the pump runs what it ran: `stage` is `None`, and
    /// every place that names it is the one place it is set or a branch that
    /// runs only on `Some`, beside the old code, which stays as it was.
    #[test]
    fn with_the_switch_off_the_ffmpeg_pump_runs_its_own_clock_as_before() {
        let (code, mentions) = code_and_mentions(&ffmpeg_pump());
        const FORMS: [&str; 12] = [
            "let mut stage = None;",
            "if capture::stage::dc_capture_stage(&media_paths, pace_capture) \
             && capturer.unavailable().is_none() {",
            "(capturer, stage) = capture::stage::start(",
            "if let Some(s) = stage.as_ref() { s.reopen_at(target_fps); } else {",
            "let opens_epoch = stage.as_ref().map(|_| pipeline.opens_epoch());",
            "if let Some(s) = stage.as_ref() { s.hold(); }",
            "if let Some(s) = stage.as_ref() { s.pace(governor.paced_fps()); }",
            "if let Some(s) = stage.as_ref() { s.due(pace_due); }",
            "if let Some(took) = stage.as_ref().and_then(|s| s.took()) {",
            "if stage.is_some() {",
            "if let Some(s) = stage.as_ref() && let Some(w) = media_window.as_mut() \
             { w.on_capture_rungs(s.take_rungs()); }",
            // #4782's second review, A3: beside the rungs, with no window.
            "if let Some(s) = stage.as_ref() && s.take_reopens() > 0 \
             { video_info_sent = false; }",
        ];
        // Compared as bytes: a form's offset can land inside a character of
        // the code before it (the pump's strings have dashes in them).
        let bytes = code.as_bytes();
        let around = |at: usize| -> String {
            let lo = (at.saturating_sub(40)..=at)
                .find(|&i| code.is_char_boundary(i))
                .unwrap_or(at);
            let hi = ((at + 40).min(code.len())..=code.len())
                .find(|&i| code.is_char_boundary(i))
                .unwrap_or(code.len());
            code[lo..hi].to_string()
        };
        let mut unguarded = Vec::new();
        for &at in &mentions {
            let fits = |form: &str| {
                let (form, at_in_form) = code_and_mentions(form);
                at_in_form
                    .into_iter()
                    .any(|o| at >= o && bytes[at - o..].starts_with(form.as_bytes()))
            };
            if !FORMS.iter().chain([&HEARTBEAT]).any(|f| fits(f)) {
                unguarded.push(around(at));
            }
        }
        assert!(
            unguarded.is_empty(),
            "the stage named outside its forms: {unguarded:#?}"
        );
        for form in FORMS {
            assert_eq!(code.matches(&code_of(form)).count(), 1, "once: {form}");
        }
        // The decision is read once, before the loop, from the switch alone.
        let decided = code.find(&code_of(FORMS[1])).expect("the switch");
        assert!(decided < code.find("loop{").expect("the loop"));
        assert_eq!(code.matches("dc_capture_stage(").count(), 1);
        // Beside each branch, the old code as it was.
        for old in [
            "else { if pace_capture { drop(capturer); } \
             capturer = capture::open_async(target_fps, downscale, \
             capture::pace::dc_open(pace_capture, &media_paths, session_id),",
            "} else if let Some(area_pm) = arc.damage.area_permille(arc.width as u64 * arc.height as u64) \
             { area_judged = true; if idle_refine.area_major(area_pm) {",
            "return; } tracing::warn!(%session_id, codec_label, %e, \
             \"FFmpeg DC pump: capture error — rebuilding capturer\");",
            "let next = capturer.next_frame().await;",
            // #4782's second review, B-1: the count of the capture's opens is
            // read before the payload (and its arm), and with the switch off
            // the publish is the one it was.
            "let opens_epoch = stage.as_ref().map(|_| pipeline.opens_epoch()); \
             let payload = video_info_payload(",
            "if let Some(epoch) = opens_epoch { \
             pipeline.publish_staged_video_info(payload, epoch); \
             } else { pipeline.publish_video_info(payload); }",
        ] {
            assert_eq!(
                code.matches(&code_of(old)).count(),
                1,
                "the old code: {old}"
            );
        }
        // And the stage's own reopen is the pump's paced open, with the hook
        // that clears the pipeline's published capture (#3918), and the
        // session's `copy_readback` (R17 PR 2): a bare `pace_capture` would
        // still compile, through `From<bool>`, with the readback off.
        let reopen = "Box::pin(capture::open_async(fps, downscale, \
                      capture::pace::dc_open(pace_capture, &paths, session_id), \
                      shared_media_waiting_hook(session_id, cdc.clone(), &opens),))";
        assert_eq!(code.matches(&code_of(reopen)).count(), 1, "{reopen}");
    }
}
