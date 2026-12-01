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
//!   replaced, and its damage and its motion pass on to its replacement.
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
//! would save: about 1.4 to 1.7 ms a frame at 2880×1800 on the dev box. There is
//! no pool here: the buffer is allocated inside the backend's readback, which
//! R4b does not change, and `publish` hands back only the frames the pump never
//! took.

#![cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use super::{
    CaptureArm, CaptureUnavailable, CaptureUnavailableCode, Damage, DirtyRect, Frame,
    ReopenBackoff, ScreenCapture, WaitFor,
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

/// How long dropping the pump's end waits for the stage to end. An ask in
/// flight finishes first; a capture's own wait is 16 ms, a paced open's seat
/// wait 200 ms.
const STOP_WAIT: Duration = Duration::from_secs(1);

/// How often the stage writes its window line.
const LINE_EVERY: Duration = Duration::from_secs(30);

/// The most captures one staged frame stands for in its motion: a pump that
/// takes nothing for four seconds at 60 frames a second. `idle_refine` keeps no
/// more than that in its window either.
const MAX_MOTION: usize = 240;

/// The most damage rects a union keeps before it becomes their bounding box,
/// which over-counts: the safe direction for motion.
const MAX_RECTS: usize = 256;

/// FR-135 R4b — does this session's FFmpeg DataChannel pump run its capture on
/// a stage? Read once, where the capture opens, from the session's media paths
/// (legacy beats canary beats the default; the default is off).
///
/// `pace_capture` is R4a's switch for the same session
/// ([`super::pace::dc_capture_wait`]): the stage stands on it (`capture_stage`
/// requires `capture_wait`), and it is false for a session R4a holds back, a
/// Mac or a session on GPU frames, which therefore stays on the pump's clock.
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
}

impl FrameCadence {
    pub fn new(fps: u32) -> Self {
        Self {
            interval: interval_of(fps),
            next: None,
        }
    }

    /// A new rate from the next tick on.
    pub fn set_fps(&mut self, fps: u32) {
        self.interval = interval_of(fps);
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// When the stage may next ask; `None` before the first frame (at once).
    pub fn next_tick(&self) -> Option<Instant> {
        self.next
    }

    /// Whether a frame that came at `now` is admitted: the first frame at or
    /// after the tick is, and moves the grid on by one interval.
    pub fn admit(&mut self, now: Instant) -> bool {
        let Some(tick) = self.next else {
            self.next = Some(now + self.interval);
            return true;
        };
        if now < tick {
            return false;
        }
        let i = self.interval;
        self.next = Some(if now < tick + i * 2 { tick + i } else { now });
        true
    }
}

fn interval_of(fps: u32) -> Duration {
    Duration::from_secs(1) / fps.max(1)
}

/// One value, the newest (§6.2). The writer never waits for the reader: a
/// value the reader has not taken yet is replaced. The mutex is held for the
/// swap only; a thread reader waits on the condvar, an async one on the notify.
pub struct LatestSlot<T> {
    value: Mutex<Option<T>>,
    ready: Condvar,
    wake: tokio::sync::Notify,
    closed: AtomicBool,
}

impl<T> Default for LatestSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestSlot<T> {
    pub fn new() -> Self {
        Self {
            value: Mutex::new(None),
            ready: Condvar::new(),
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
    /// the old one carried. Hands back what `fold` made of the old one.
    pub fn publish_with<R>(&self, mut value: T, fold: impl FnOnce(&mut T, T) -> R) -> Option<R> {
        let replaced = {
            let mut slot = lock(&self.value);
            let replaced = slot.take().map(|old| fold(&mut value, old));
            *slot = Some(value);
            replaced
        };
        self.ready.notify_one();
        self.wake.notify_one();
        replaced
    }

    /// The value, if one is waiting.
    pub fn try_take(&self) -> Option<T> {
        lock(&self.value).take()
    }

    /// The value, waiting for one until `deadline`: the encode side's take.
    pub fn take_until(&self, deadline: Instant) -> Option<T> {
        let mut slot = lock(&self.value);
        loop {
            if let Some(value) = slot.take() {
                return Some(value);
            }
            let now = Instant::now();
            if self.closed.load(Ordering::Acquire) || now >= deadline {
                return None;
            }
            slot = match self.ready.wait_timeout(slot, deadline - now) {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
    }

    /// [`Self::take_until`] for a reader on the runtime.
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

    /// No value will come again: every reader stops waiting.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        // Taken and let go, so a thread reader is either before its check of
        // `closed` or already waiting when it is woken.
        drop(lock(&self.value));
        self.ready.notify_all();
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

    /// Take on what `older`, a frame the pump never took, stood for: its damage
    /// into this frame's, and its motion before this frame's own.
    pub fn absorb(&mut self, older: &mut Staged) {
        self.frame.damage = union_damage(&older.frame, &self.frame);
        let mut motion = std::mem::take(&mut older.motion);
        motion.append(&mut self.motion);
        if motion.len() > MAX_MOTION {
            motion.drain(..motion.len() - MAX_MOTION);
        }
        self.motion = motion;
    }
}

/// What changed since the frame before `older`, as `newer` carries it once
/// `older` is never encoded: both frames' rects. Unknown when either is, or
/// when the two differ in size (an encoder rebuilds at a size change anyway).
pub fn union_damage(older: &Frame, newer: &Frame) -> Damage {
    if (older.width, older.height) != (newer.width, newer.height) {
        return Damage::Unknown;
    }
    match (&older.damage, &newer.damage) {
        (Damage::Tracked(a), Damage::Tracked(b)) => {
            let mut rects = Vec::with_capacity(a.len() + b.len());
            rects.extend_from_slice(a);
            rects.extend_from_slice(b);
            if rects.len() > MAX_RECTS {
                rects = vec![bounding_box(&rects)];
            }
            Damage::Tracked(rects)
        }
        _ => Damage::Unknown,
    }
}

fn bounding_box(rects: &[DirtyRect]) -> DirtyRect {
    let x = rects.iter().map(|r| r.x).min().unwrap_or(0);
    let y = rects.iter().map(|r| r.y).min().unwrap_or(0);
    let right = rects.iter().map(|r| r.x + r.w).max().unwrap_or(0);
    let bottom = rects.iter().map(|r| r.y + r.h).max().unwrap_or(0);
    DirtyRect {
        x,
        y,
        w: right - x,
        h: bottom - y,
    }
}

/// The pump's area leg of `idle_refine` (P8a), over every capture a staged
/// frame stands for, oldest first and each at its own capture instant: the
/// leg the pump runs once per frame it captured itself, run once per capture,
/// so a slow encode reads the motion a fast one does. A capture with no
/// tracked damage is the bytes leg's, after the encode, as before. Returns
/// whether any capture was major motion.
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
            if let Some(flip) = refine.note_real_frame_area(m.at, area_pm) {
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

/// What the pump asks of its capture between frames, newest kept.
#[derive(Default)]
struct Commands {
    fps: Option<u32>,
    cap: Option<Option<(u32, u32)>>,
    reopen: Option<u32>,
}

/// What the pump reads of the capture without asking the stage.
#[derive(Clone, Copy)]
struct Facts {
    backend: &'static str,
    refresh_hz: Option<u16>,
    arm: Option<CaptureArm>,
    waits_for: Option<WaitFor>,
    readback_totals: Option<(u64, u64)>,
    monitor_count: u8,
    frames_unchanged: u64,
}

impl Facts {
    fn of(capture: &dyn ScreenCapture) -> Self {
        Self {
            backend: capture.backend(),
            refresh_hz: capture.refresh_hz(),
            arm: capture.arm(),
            waits_for: capture.waits_for(),
            readback_totals: capture.readback_totals(),
            monitor_count: capture.monitor_count(),
            frames_unchanged: capture.frames_unchanged(),
        }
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
        drop(shared.slot.try_take());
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
    /// dropped first. The transport flip's reopen.
    pub fn reopen_at(&self, fps: u32) {
        self.shared.command(|c| c.reopen = Some(fps));
    }

    /// The capture rungs (§6.9) since the last call.
    pub fn take_rungs(&self) -> u32 {
        self.shared.rungs.swap(0, Ordering::Relaxed)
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

    fn set_target_fps(&mut self, fps: u32) {
        self.shared.command(|c| c.fps = Some(fps));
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
    let shared = Arc::new(Shared {
        slot: LatestSlot::new(),
        stop: CancellationToken::new(),
        commands: Mutex::new(Commands::default()),
        commanded: tokio::sync::Notify::new(),
        facts: Mutex::new(Facts::of(&*capturer)),
        stopped: Mutex::new(None),
        took: Mutex::new(None),
        rungs: AtomicU32::new(0),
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
    label: String,
}

impl Run {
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

            let asked = Instant::now();
            let got = tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                got = capturer.next_frame() => got,
            };
            let took = asked.elapsed();
            *lock(&self.shared.facts) = Facts::of(&*capturer);
            counts.asks += 1;
            counts.ask_us += took.as_micros() as u64;
            let no_frame_for = (!first_frame).then(|| opened_at.elapsed());
            match classify(got, took, capturer.waits_for(), no_frame_for) {
                CaptureEvent::Frame(frame) => {
                    first_frame = true;
                    let now = Instant::now();
                    if self.cadence.admit(now) {
                        counts.frames += 1;
                        let replaced = self.shared.slot.publish_with(
                            Staged::new(frame, now),
                            |new, mut old| {
                                new.absorb(&mut old);
                                old
                            },
                        );
                        // Freed here, on the stage's thread, not the pump's.
                        if let Some(old) = replaced {
                            counts.replaced += 1;
                            drop(old);
                        }
                    } else {
                        counts.early += 1;
                    }
                }
                CaptureEvent::Idle(IdleWhy::Unchanged) => counts.idle += 1,
                CaptureEvent::Waiting(why) => {
                    counts.waiting += 1;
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
        let from = old.backend();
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
            self.shared.rungs.fetch_add(1, Ordering::Relaxed);
            (self.ladder)(from, "none", &reason.detail);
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
        let to = fresh.backend();
        tracing::info!(
            session = self.label.as_str(),
            from,
            to,
            why,
            "FR-135 R4b: the stage reopened the capture"
        );
        if to != from {
            self.shared.rungs.fetch_add(1, Ordering::Relaxed);
            (self.ladder)(from, to, why);
        }
        *lock(&self.shared.facts) = Facts::of(&*fresh);
        Some(fresh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{FrameData, NoopCapture, PixelFormat, StoppedAtScreen};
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

    /// The frames a second a pump encodes over `secs` of a test clock, with a
    /// capture that takes `c` and an encode that takes `e`. Serial: the pump
    /// captures and then encodes, as on its own clock. Staged: a stage asks at
    /// each tick of a `fps` cadence and publishes to a slot, and the pump takes
    /// the newest frame whenever its encoder is free.
    fn encoded_fps(c: Duration, e: Duration, fps: u32, staged: bool, secs: u64) -> f64 {
        let t0 = Instant::now();
        let end = t0 + Duration::from_secs(secs);
        let mut encoded = 0u32;
        if !staged {
            let mut t = t0;
            while t + c + e <= end {
                t += c + e;
                encoded += 1;
            }
            return encoded as f64 / secs as f64;
        }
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

    #[test]
    fn a_staged_capture_runs_beside_the_encode_at_one_over_the_slower() {
        let (c, e) = (Duration::from_micros(8_160), Duration::from_micros(17_230));
        let serial = encoded_fps(c, e, 60, false, 10);
        let staged = encoded_fps(c, e, 60, true, 10);
        let near = |got: f64, want: f64| (got - want).abs() / want < 0.02;
        assert!(near(serial, 1.0 / (c + e).as_secs_f64()), "serial {serial}");
        assert!(near(staged, 1.0 / e.as_secs_f64()), "staged {staged}");

        // A capture slower than the encode: the stage asks again at once, so
        // the pump gets the capture's own rate.
        let (c, e) = (ms(25), ms(10));
        let serial = encoded_fps(c, e, 60, false, 10);
        let staged = encoded_fps(c, e, 60, true, 10);
        assert!(near(serial, 1.0 / (c + e).as_secs_f64()), "serial {serial}");
        assert!(near(staged, 1.0 / c.as_secs_f64()), "staged {staged}");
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

    #[test]
    fn take_until_keeps_its_deadline() {
        let slot = Arc::new(LatestSlot::<u32>::new());
        let asked = Instant::now();
        assert_eq!(slot.take_until(asked + ms(30)), None);
        let waited = asked.elapsed();
        assert!(waited >= ms(30), "came back early: {waited:?}");
        assert!(waited < ms(1000), "came back late: {waited:?}");

        // A value that comes while it waits is taken at once.
        let writer = {
            let slot = slot.clone();
            std::thread::spawn(move || {
                std::thread::sleep(ms(20));
                slot.publish(7);
            })
        };
        let asked = Instant::now();
        assert_eq!(slot.take_until(asked + ms(5000)), Some(7));
        assert!(asked.elapsed() < ms(2000));
        writer.join().unwrap();

        // A closed slot answers at once.
        slot.close();
        let asked = Instant::now();
        assert_eq!(slot.take_until(asked + ms(5000)), None);
        assert!(asked.elapsed() < ms(1000));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_async_take_keeps_its_deadline_and_wakes_on_a_publish() {
        let slot = Arc::new(LatestSlot::<u32>::new());
        let asked = Instant::now();
        assert_eq!(slot.take_until_async(asked + ms(30)).await, None);
        assert!(asked.elapsed() >= ms(30));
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
    }

    #[test]
    fn a_replaced_frame_passes_its_damage_and_its_motion_to_its_replacement() {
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
        slot.publish_with(staged(100, t0 + ms(16)), fold);
        slot.publish_with(staged(200, t0 + ms(33)), fold);
        let taken = slot.try_take().expect("a frame");
        assert_eq!(
            taken.frame.damage.rects(),
            &[rect(0), rect(100), rect(200)],
            "the union of the three"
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

        // Unknown damage, or a size change, leaves nothing to union.
        let mut newer = Staged::new(frame_of(1000, 1000, Damage::Tracked(vec![rect(0)])), t0);
        newer.absorb(&mut Staged::new(frame_of(1000, 1000, Damage::Unknown), t0));
        assert!(matches!(newer.frame.damage, Damage::Unknown));
        let mut newer = Staged::new(frame_of(1000, 1000, Damage::Tracked(vec![rect(0)])), t0);
        newer.absorb(&mut Staged::new(
            frame_of(800, 600, Damage::Tracked(vec![])),
            t0,
        ));
        assert!(matches!(newer.frame.damage, Damage::Unknown));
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

        let mut fast = lifted(t0);
        let mut fast_flips = Vec::new();
        let mut fast_major = 0;
        for (at, area) in &captures {
            let staged = Staged::new(frame_moving(*area), *at);
            if replay_motion(&mut fast, &staged.motion, |flip, _| {
                fast_flips.push((*at, flip))
            }) {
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
                replay_motion(&mut slow, &taken.motion, |flip, _| {
                    slow_flips.push((taken.captured_at, flip));
                });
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
    }

    /// What the fakes saw, shared with the test.
    #[derive(Default)]
    struct Seen {
        live: AtomicUsize,
        asks: AtomicUsize,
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
    }

    impl Fake {
        fn new(name: &'static str, script: &[Ask], then: Ask, seen: &Arc<Seen>) -> Box<Self> {
            seen.live.fetch_add(1, Ordering::SeqCst);
            Box::new(Self {
                name,
                script: script.iter().copied().collect(),
                then,
                seen: seen.clone(),
            })
        }
    }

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
            self.seen.asks.fetch_add(1, Ordering::SeqCst);
            lock(&self.seen.asked_on).push(thread_name());
            tokio::time::sleep(ms(1)).await;
            match self.script.pop_front().unwrap_or(self.then) {
                Ask::Frame => {
                    let mut frame = frame_moving(10);
                    // Which fake made it, for a test that tells two apart.
                    frame.monotonic_us = self.name.len() as u64;
                    Ok(Some(frame))
                }
                Ask::Empty => {
                    tokio::time::sleep(ms(15)).await;
                    Ok(None)
                }
                Ask::Fail => Err(anyhow::anyhow!("the fake's device is gone")),
                Ask::StopAtScreen => Err(StoppedAtScreen.into()),
            }
        }
        fn monitor_count(&self) -> u8 {
            1
        }
        fn refresh_hz(&self) -> Option<u16> {
            Some(60)
        }
        fn backend(&self) -> &'static str {
            self.name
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
        let other = "other".len() as u64;
        let got = ask_until(
            &mut capture,
            ms(2000),
            |g| matches!(g, Ok(Some(f)) if f.monotonic_us == other),
        )
        .await;
        assert!(
            matches!(got, Ok(Some(f)) if f.monotonic_us == other),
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

    /// §6.2 — R4b's stage runs the CPU form only. A session on GPU frames is
    /// one R4a holds back, so it keeps its pump's own clock on the keys that
    /// put a session on the CPU form onto the stage.
    #[test]
    fn a_session_on_gpu_frames_never_enters_the_stage() {
        let both = paths(None, Some("capture_wait,capture_stage"));
        let gpu = super::super::pace::dc_capture_wait_on(&both, Some("gpu_frames"));
        assert!(!gpu, "R4a holds a session on GPU frames back");
        assert!(
            !dc_capture_stage(&both, gpu),
            "so it never enters the stage"
        );
        let cpu = super::super::pace::dc_capture_wait_on(&both, None);
        assert!(
            dc_capture_stage(&both, cpu),
            "the CPU form on the same keys does"
        );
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
        const FORMS: [&str; 7] = [
            "let mut stage = None;",
            "if capture::stage::dc_capture_stage(&media_paths, pace_capture) \
             && capturer.unavailable().is_none() {",
            "(capturer, stage) = capture::stage::start(",
            "if let Some(s) = stage.as_ref() { s.reopen_at(target_fps); } else {",
            "if let Some(took) = stage.as_ref().and_then(|s| s.took()) {",
            "if stage.is_some() {",
            "if let Some(s) = stage.as_ref() && let Some(w) = media_window.as_mut() \
             { w.on_capture_rungs(s.take_rungs()); }",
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
             capturer = capture::open_async(target_fps, downscale, pace_capture,",
            "} else if let Some(area_pm) = arc.damage.area_permille(arc.width as u64 * arc.height as u64) \
             { area_judged = true; if idle_refine.area_major(area_pm) {",
            "return; } tracing::warn!(%session_id, codec_label, %e, \
             \"FFmpeg DC pump: capture error — rebuilding capturer\");",
            "let next = capturer.next_frame().await;",
        ] {
            assert_eq!(
                code.matches(&code_of(old)).count(),
                1,
                "the old code: {old}"
            );
        }
        // And the stage's own reopen is the pump's paced open, with the hook
        // that clears the pipeline's published capture (#3918).
        let reopen = "Box::pin(capture::open_async(fps, downscale, pace_capture, \
                      shared_media_waiting_hook(session_id, cdc.clone(), &opens),))";
        assert_eq!(code.matches(&code_of(reopen)).count(), 1, "{reopen}");
    }
}
